use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use fips204::{
    ml_dsa_65::{PK_LEN, PrivateKey, PublicKey},
    traits::{SerDes, Signer},
};
use glob::{MatchOptions, Pattern};
use hmac::{Hmac, KeyInit, Mac};
use oath::token::TokenVerifier;
use serde::Deserialize;
use sha2::Sha256;

pub use oath::{
    claims::{Audience, CastAccess as Access, CastRepoPermissions as Permissions, ServworksClaims},
    token::TokenAlg,
};

pub const SERVWORKS_CLAIM_NAMESPACE: &str = oath::claims::SERVWORKS_CLAIMS_KEY;
pub const CLAIM_NAMESPACE: &str = "https://jwt.cast.dev/v1";

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone)]
pub struct Claims {
    pub sub: String,
    pub exp: u64,
    pub iat: u64,
    pub nbf: u64,
    pub iss: String,
    pub aud: Audience,
    pub jti: String,
    pub admin: bool,
    pub groups: Vec<String>,
    pub access: Access,
}

#[derive(Clone, Copy)]
pub enum Permission {
    Read,
    Trigger,
    Control,
    Register,
    Exec,
    Admin,
}

impl Claims {
    pub fn allows(&self, repo: &str, permission: Permission) -> bool {
        if self.admin {
            return true;
        }
        self.access.repos.iter().any(|(pattern, granted)| {
            let matches = Pattern::new(pattern).is_ok_and(|p| {
                p.matches_with(
                    repo,
                    MatchOptions {
                        case_sensitive: true,
                        require_literal_separator: true,
                        require_literal_leading_dot: false,
                    },
                )
            });
            matches
                && match permission {
                    Permission::Read => granted.read || granted.control || granted.admin,
                    Permission::Trigger => granted.trigger || granted.control || granted.admin,
                    Permission::Control => granted.control || granted.admin,
                    Permission::Register => granted.register || granted.admin,
                    Permission::Exec => granted.exec || granted.admin,
                    Permission::Admin => granted.admin,
                }
        })
    }

    pub fn allows_exec(&self, repo_hint: Option<&str>) -> bool {
        if self.admin || self.is_server_admin() || self.access.exec {
            return true;
        }
        repo_hint.is_some_and(|repo| self.allows(repo, Permission::Exec))
    }

    pub fn allows_cas(&self) -> bool {
        self.allows_exec(None) || self.access.repos.values().any(|p| p.exec || p.admin)
    }

    pub fn is_server_admin(&self) -> bool {
        self.admin || self.access.repos.get("*/*").is_some_and(|p| p.admin)
    }
}

#[derive(Deserialize)]
struct RawClaims {
    sub: Option<String>,
    aud: Option<Audience>,
    jti: Option<String>,
    #[serde(default)]
    groups: Vec<String>,
    #[serde(rename = "https://jwt.servworks.dev/v1")]
    servworks: Option<ServworksClaims>,
    #[serde(rename = "https://jwt.cast.dev/v1")]
    legacy_cast: Option<Access>,
}

/// Secret byte buffer scrubbed with volatile zero writes on drop.
pub struct SecretBytes(Vec<u8>);

impl SecretBytes {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

fn zeroize_bytes(bytes: &mut [u8]) {
    for byte in bytes {
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

fn valid_subject(sub: &str) -> bool {
    !sub.is_empty() && sub.len() <= 512 && sub.trim() == sub && !sub.chars().any(char::is_control)
}

struct TokenKeyInner {
    verifier: TokenVerifier,
    has_hs512: bool,
    has_mldsa65_sk: bool,
    hs256_signing: Option<SecretBytes>,
    mint_issuer: String,
    mint_audiences: Vec<String>,
    expected_audiences: Vec<String>,
}

#[derive(Clone)]
pub struct TokenKey(Arc<TokenKeyInner>);

impl TokenKey {
    /// Constructs a legacy HS256 token key bound to a single issuer and audience.
    pub fn new(secret: &[u8], issuer: &str) -> Result<Self> {
        ensure!(!issuer.is_empty(), "token issuer must not be empty");
        let verifier = TokenVerifier::from_materials(
            None,
            None,
            None,
            Some(secret.to_vec()),
            Some(issuer.to_owned()),
            None,
        )?;
        Ok(Self(Arc::new(TokenKeyInner {
            verifier,
            has_hs512: false,
            has_mldsa65_sk: false,
            hs256_signing: Some(SecretBytes::new(secret.to_vec())),
            mint_issuer: issuer.to_owned(),
            mint_audiences: vec![issuer.to_owned()],
            expected_audiences: vec![issuer.to_owned()],
        })))
    }

    pub fn from_hs512(
        secret: &[u8],
        issuer: Option<String>,
        audience: Option<String>,
    ) -> Result<Self> {
        let verifier = TokenVerifier::from_materials(
            Some(secret.to_vec()),
            None,
            None,
            None,
            issuer.clone(),
            None,
        )?;
        let mint_issuer = issuer.unwrap_or_else(|| "cast".into());
        let expected_audiences = audience.iter().cloned().collect();
        let mint_audiences = vec![audience.unwrap_or_else(|| "cast".into())];
        Ok(Self(Arc::new(TokenKeyInner {
            verifier,
            has_hs512: true,
            has_mldsa65_sk: false,
            hs256_signing: None,
            mint_issuer,
            mint_audiences,
            expected_audiences,
        })))
    }

    pub fn from_mldsa65_seed(
        seed: &[u8; 32],
        issuer: Option<String>,
        audience: Option<String>,
    ) -> Result<Self> {
        let sk = oath::token::parse_mldsa65_secret_bytes(seed)?;
        let verifier =
            TokenVerifier::from_materials(None, Some(sk), None, None, issuer.clone(), None)?;
        let mint_issuer = issuer.unwrap_or_else(|| "cast".into());
        let expected_audiences = audience.iter().cloned().collect();
        let mint_audiences = vec![audience.unwrap_or_else(|| "cast".into())];
        Ok(Self(Arc::new(TokenKeyInner {
            verifier,
            has_hs512: false,
            has_mldsa65_sk: true,
            hs256_signing: None,
            mint_issuer,
            mint_audiences,
            expected_audiences,
        })))
    }

    pub fn from_mldsa65_pubkey(
        pk_bytes: &[u8],
        issuer: Option<String>,
        audience: Option<String>,
    ) -> Result<Self> {
        let pk = oath::token::parse_mldsa65_pubkey_bytes(pk_bytes)?;
        let verifier =
            TokenVerifier::from_materials(None, None, Some(pk), None, issuer.clone(), None)?;
        let mint_issuer = issuer.unwrap_or_else(|| "cast".into());
        let expected_audiences = audience.iter().cloned().collect();
        let mint_audiences = vec![audience.unwrap_or_else(|| "cast".into())];
        Ok(Self(Arc::new(TokenKeyInner {
            verifier,
            has_hs512: false,
            has_mldsa65_sk: false,
            hs256_signing: None,
            mint_issuer,
            mint_audiences,
            expected_audiences,
        })))
    }

    pub fn from_config(
        cfg: &crate::server::config::Token,
        api_endpoint: &str,
    ) -> Result<Option<Self>> {
        let hs512 = cfg
            .hs512_secret_file
            .as_deref()
            .map(|path| {
                oath::token::load_hmac_key_file(&oath::config::resolve_credential_path(path), 64)
            })
            .transpose()?;
        let mldsa65_sk = cfg
            .mldsa65_secret_file
            .as_deref()
            .map(|path| {
                oath::token::load_mldsa65_secret_file(&oath::config::resolve_credential_path(path))
            })
            .transpose()?;
        let mldsa65_pk = cfg
            .mldsa65_pubkey_file
            .as_deref()
            .map(|path| {
                oath::token::load_mldsa65_pubkey_file(&oath::config::resolve_credential_path(path))
            })
            .transpose()?;
        if let (Some(sk), Some(pk)) = (&mldsa65_sk, &mldsa65_pk) {
            ensure!(
                sk.get_public_key().into_bytes() == pk.clone().into_bytes(),
                "mldsa65-pubkey-file does not match mldsa65-secret-file"
            );
        }
        let hs256 = cfg
            .hs256_secret_file
            .as_deref()
            .map(|path| {
                oath::token::load_hmac_key_file(&oath::config::resolve_credential_path(path), 32)
            })
            .transpose()?;

        let has_jwks = cfg
            .jwks_url
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty());
        if hs512.is_none()
            && mldsa65_sk.is_none()
            && mldsa65_pk.is_none()
            && hs256.is_none()
            && !has_jwks
        {
            return Ok(None);
        }

        let mint_issuer = cfg
            .issuer
            .clone()
            .unwrap_or_else(|| api_endpoint.to_owned());
        let verify_issuer = if has_jwks && cfg.issuer.is_none() {
            None
        } else {
            Some(mint_issuer.clone())
        };
        let (mint_audiences, expected_audiences) = match &cfg.audience {
            Some(aud) => (
                vec![aud.clone()],
                vec![aud.clone(), api_endpoint.to_owned()],
            ),
            None => (
                vec![api_endpoint.to_owned()],
                vec![api_endpoint.to_owned(), "cast".to_owned()],
            ),
        };
        let has_hs512 = hs512.is_some();
        let has_mldsa65_sk = mldsa65_sk.is_some();
        let hs256_signing = hs256.clone().map(SecretBytes::new);
        let verifier = TokenVerifier::from_materials(
            hs512,
            mldsa65_sk,
            mldsa65_pk,
            hs256,
            verify_issuer,
            None,
        )?;

        Ok(Some(Self(Arc::new(TokenKeyInner {
            verifier,
            has_hs512,
            has_mldsa65_sk,
            hs256_signing,
            mint_issuer,
            mint_audiences,
            expected_audiences,
        }))))
    }

    pub fn verifier(&self) -> &TokenVerifier {
        &self.0.verifier
    }

    pub fn default_alg(&self) -> Option<TokenAlg> {
        if self.0.has_hs512 {
            Some(TokenAlg::Hs512)
        } else if self.0.has_mldsa65_sk {
            Some(TokenAlg::MlDsa65)
        } else if self.0.hs256_signing.is_some() {
            Some(TokenAlg::Hs256)
        } else {
            None
        }
    }

    pub fn issue(
        &self,
        subject: String,
        validity: Duration,
        access: Access,
    ) -> Result<(String, Claims)> {
        let admin = access.repos.get("*/*").is_some_and(|p| p.admin);
        let (encoded, claims, _) =
            self.issue_with_options(subject, validity, admin, access, None, None)?;
        Ok((encoded, claims))
    }

    pub fn issue_with_options(
        &self,
        subject: String,
        validity: Duration,
        admin: bool,
        access: Access,
        alg: Option<TokenAlg>,
        audiences: Option<Vec<String>>,
    ) -> Result<(String, Claims, TokenAlg)> {
        ensure!(valid_subject(&subject), "invalid token subject");
        ensure!(validity.as_secs() > 0, "token validity must be positive");
        for pattern in access.repos.keys() {
            Pattern::new(pattern)?;
        }
        let alg = alg
            .or_else(|| self.default_alg())
            .ok_or_else(|| anyhow!("no token signing key configured"))?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let aud_list = audiences.unwrap_or_else(|| self.0.mint_audiences.clone());
        let aud = if aud_list.len() == 1 {
            Audience::One(aud_list[0].clone())
        } else {
            Audience::Many(aud_list)
        };
        let claims = Claims {
            sub: subject,
            exp: now
                .checked_add(validity.as_secs())
                .ok_or_else(|| anyhow!("token expiry overflow"))?,
            iat: now,
            nbf: now,
            iss: self.0.mint_issuer.clone(),
            aud,
            jti: uuid::Uuid::new_v4().to_string(),
            admin,
            groups: Vec::new(),
            access,
        };
        let encoded = self.sign_claims(&claims, alg)?;
        Ok((encoded, claims, alg))
    }

    fn sign_claims(&self, claims: &Claims, alg: TokenAlg) -> Result<String> {
        let oath_claims = oath::token::Claims {
            sub: claims.sub.clone(),
            iss: Some(claims.iss.clone()),
            aud: Some(claims.aud.clone()),
            iat: claims.iat,
            nbf: claims.nbf,
            exp: claims.exp,
            jti: claims.jti.clone(),
            servworks: ServworksClaims {
                admin: claims.admin,
                cast: Some(claims.access.clone()),
                ..Default::default()
            },
        };
        match alg {
            TokenAlg::Hs512 | TokenAlg::MlDsa65 => self.0.verifier.sign_claims(&oath_claims, alg),
            TokenAlg::Hs256 => {
                let secret = self
                    .0
                    .hs256_signing
                    .as_ref()
                    .map(SecretBytes::as_slice)
                    .ok_or_else(|| anyhow!("HS256 signing key is not configured"))?;
                let header_b64 = URL_SAFE_NO_PAD.encode(r#"{"typ":"JWT","alg":"HS256"}"#);
                let payload_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&oath_claims)?);
                let signing_input = format!("{header_b64}.{payload_b64}");
                let mut mac = HmacSha256::new_from_slice(secret)?;
                mac.update(signing_input.as_bytes());
                let sig_b64 = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
                Ok(format!("{signing_input}.{sig_b64}"))
            }
        }
    }

    pub fn verify(&self, token: &str) -> Result<Claims> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        self.verify_at(token, now)
    }

    pub fn verify_at(&self, token: &str, now: u64) -> Result<Claims> {
        let verified = self.0.verifier.verify_at(token, now)?;
        let payload_b64 = token
            .split('.')
            .nth(1)
            .ok_or_else(|| anyhow!("malformed JWS"))?;
        let payload_bytes = URL_SAFE_NO_PAD
            .decode(payload_b64)
            .context("invalid JWS payload encoding")?;
        let raw: RawClaims =
            serde_json::from_slice(&payload_bytes).context("invalid JWS payload JSON")?;

        let sub = raw
            .sub
            .filter(|s| valid_subject(s))
            .ok_or_else(|| anyhow!("invalid or missing token sub"))?;
        if raw.servworks.is_some() {
            ensure!(
                raw.jti.as_deref().is_some_and(|jti| !jti.is_empty()),
                "Servworks token missing jti"
            );
        }

        let aud = raw.aud.ok_or_else(|| anyhow!("token missing aud"))?;
        if !self.0.expected_audiences.is_empty() {
            ensure!(
                self.0
                    .expected_audiences
                    .iter()
                    .any(|expected| aud.contains(expected)),
                "token audience mismatch"
            );
        }

        let mut groups = raw.groups;
        let (admin, access) = if let Some(sw) = raw.servworks {
            if groups.is_empty()
                && let Some(arr) = sw.extra.get("groups").and_then(serde_json::Value::as_array)
            {
                groups = arr
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect();
            }
            (sw.admin, sw.cast.unwrap_or_default())
        } else if let Some(legacy) = raw.legacy_cast {
            (false, legacy)
        } else {
            bail!("token missing Servworks or Cast claims namespace");
        };

        Ok(Claims {
            sub,
            exp: verified.exp,
            iat: verified.iat,
            nbf: verified.nbf,
            iss: verified.iss.unwrap_or_default(),
            aud,
            jti: verified.jti,
            admin,
            groups,
            access,
        })
    }
}

pub fn keygen_hs512() -> Result<[u8; 64]> {
    URL_SAFE_NO_PAD
        .decode(oath::token::generate_hs512_key_b64())?
        .try_into()
        .map_err(|_| anyhow!("generated HS512 key length mismatch"))
}

pub fn keygen_mldsa65() -> Result<([u8; 32], [u8; PK_LEN])> {
    let (seed_b64, pk_b64) = oath::token::generate_mldsa65_keypair_b64();
    let seed: [u8; 32] = URL_SAFE_NO_PAD
        .decode(seed_b64)?
        .try_into()
        .map_err(|_| anyhow!("generated ML-DSA-65 seed length mismatch"))?;
    let pk: [u8; PK_LEN] = URL_SAFE_NO_PAD
        .decode(pk_b64)?
        .try_into()
        .map_err(|_| anyhow!("generated ML-DSA-65 pubkey length mismatch"))?;
    Ok((seed, pk))
}

pub fn parse_hs512_secret(raw: &[u8]) -> Result<Vec<u8>> {
    oath::token::parse_hmac_key_bytes(raw, 64)
}

pub fn parse_mldsa65_secret(raw: &[u8]) -> Result<(PublicKey, PrivateKey)> {
    let sk = oath::token::parse_mldsa65_secret_bytes(raw)?;
    Ok((sk.get_public_key(), sk))
}

pub fn parse_mldsa65_pubkey(raw: &[u8]) -> Result<PublicKey> {
    oath::token::parse_mldsa65_pubkey_bytes(raw)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use fips204::{ml_dsa_65::KG, traits::KeyGen};
    use oath::golden::{
        GOLDEN_HS512_KEY_HEX, GOLDEN_HS512_TOKEN, GOLDEN_MLDSA65_PK_B64, GOLDEN_MLDSA65_SEED_HEX,
        GOLDEN_MLDSA65_TOKEN,
    };
    use sha2::Sha512;

    use super::*;

    type HmacSha512 = Hmac<Sha512>;

    fn assert_golden_claims(claims: &Claims) {
        assert_eq!(claims.sub, "alice");
        assert_eq!(claims.iss, "https://auth.servworks.dev/");
        assert!(claims.aud.contains("cast"));
        assert_eq!(claims.jti, "0195f3a4-0000-7000-8000-000000000001");
        assert!(!claims.admin);
        assert!(!claims.is_server_admin());
        assert!(claims.allows("servworks/app", Permission::Read));
        assert!(claims.allows("servworks/app", Permission::Trigger));
        assert!(claims.allows("servworks/app", Permission::Control));
        assert!(!claims.allows("servworks/app", Permission::Register));
        assert!(!claims.allows("servworks/app", Permission::Admin));
        assert!(!claims.allows("other/app", Permission::Read));
    }

    #[test]
    fn golden_conformance_vectors_verify() -> Result<()> {
        let hs512_secret = hex::decode(GOLDEN_HS512_KEY_HEX)?;
        assert_eq!(hs512_secret.len(), 64);
        let hs512_key = TokenKey::from_hs512(
            &hs512_secret,
            Some("https://auth.servworks.dev/".into()),
            Some("cast".into()),
        )?;
        let hs512_claims = hs512_key.verify_at(GOLDEN_HS512_TOKEN, 1_800_000_000)?;
        assert_golden_claims(&hs512_claims);

        let seed_vec = hex::decode(GOLDEN_MLDSA65_SEED_HEX)?;
        let seed: [u8; 32] = seed_vec.try_into().unwrap();
        let (derived_pk, _) = KG::keygen_from_seed(&seed);
        assert_eq!(
            URL_SAFE_NO_PAD.encode(derived_pk.into_bytes()),
            GOLDEN_MLDSA65_PK_B64
        );

        let mldsa_pub_key = TokenKey::from_mldsa65_pubkey(
            GOLDEN_MLDSA65_PK_B64.as_bytes(),
            Some("https://auth.servworks.dev/".into()),
            Some("cast".into()),
        )?;
        let mldsa_claims = mldsa_pub_key.verify_at(GOLDEN_MLDSA65_TOKEN, 1_800_000_000)?;
        assert_golden_claims(&mldsa_claims);

        let mldsa_seed_key = TokenKey::from_mldsa65_seed(
            &seed,
            Some("https://auth.servworks.dev/".into()),
            Some("cast".into()),
        )?;
        let (minted, _, alg) = mldsa_seed_key.issue_with_options(
            "bob".into(),
            Duration::from_secs(60),
            true,
            Access::default(),
            Some(TokenAlg::MlDsa65),
            None,
        )?;
        assert_eq!(alg, TokenAlg::MlDsa65);
        let verified = mldsa_pub_key.verify(&minted)?;
        assert_eq!(verified.sub, "bob");
        assert!(verified.is_server_admin());
        assert!(verified.allows("any/repo", Permission::Admin));
        Ok(())
    }

    #[test]
    fn golden_negative_cases_rejected() -> Result<()> {
        let hs512_secret = hex::decode(GOLDEN_HS512_KEY_HEX)?;
        let hs512_key = TokenKey::from_hs512(
            &hs512_secret,
            Some("https://auth.servworks.dev/".into()),
            Some("cast".into()),
        )?;
        let mldsa_key = TokenKey::from_mldsa65_pubkey(
            GOLDEN_MLDSA65_PK_B64.as_bytes(),
            Some("https://auth.servworks.dev/".into()),
            Some("cast".into()),
        )?;

        // 1. alg: "none" rejected
        let none_hdr = URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"none"}"#);
        let payload = GOLDEN_HS512_TOKEN.split('.').nth(1).unwrap();
        assert!(hs512_key.verify(&format!("{none_hdr}.{payload}.")).is_err());
        assert!(
            hs512_key
                .verify(&format!("{none_hdr}.{payload}.AAAA"))
                .is_err()
        );

        // 2. Tampered payload byte rejected
        let mut parts: Vec<String> = GOLDEN_HS512_TOKEN.split('.').map(str::to_owned).collect();
        let mut pbytes = URL_SAFE_NO_PAD.decode(&parts[1])?;
        pbytes[5] ^= 0x01;
        parts[1] = URL_SAFE_NO_PAD.encode(pbytes);
        assert!(
            hs512_key
                .verify_at(&parts.join("."), 1_800_000_000)
                .is_err()
        );

        let mut mparts: Vec<String> = GOLDEN_MLDSA65_TOKEN.split('.').map(str::to_owned).collect();
        let mut mpbytes = URL_SAFE_NO_PAD.decode(&mparts[1])?;
        mpbytes[5] ^= 0x01;
        mparts[1] = URL_SAFE_NO_PAD.encode(mpbytes);
        assert!(
            mldsa_key
                .verify_at(&mparts.join("."), 1_800_000_000)
                .is_err()
        );

        // 3. Expired (exp <= now) and future nbf (nbf > now) rejected
        assert!(
            hs512_key
                .verify_at(GOLDEN_HS512_TOKEN, 4_102_444_800)
                .is_err()
        );
        assert!(
            hs512_key
                .verify_at(GOLDEN_HS512_TOKEN, 1_763_308_799)
                .is_err()
        );
        assert!(
            mldsa_key
                .verify_at(GOLDEN_MLDSA65_TOKEN, 4_102_444_800)
                .is_err()
        );
        assert!(
            mldsa_key
                .verify_at(GOLDEN_MLDSA65_TOKEN, 1_763_308_799)
                .is_err()
        );

        // 4. Mismatched iss or missing/mismatched aud rejected
        let wrong_iss = TokenKey::from_hs512(
            &hs512_secret,
            Some("https://other.servworks.dev/".into()),
            Some("cast".into()),
        )?;
        assert!(
            wrong_iss
                .verify_at(GOLDEN_HS512_TOKEN, 1_800_000_000)
                .is_err()
        );
        let wrong_aud = TokenKey::from_hs512(
            &hs512_secret,
            Some("https://auth.servworks.dev/".into()),
            Some("other-service".into()),
        )?;
        assert!(
            wrong_aud
                .verify_at(GOLDEN_HS512_TOKEN, 1_800_000_000)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn roundtrip_and_scope_isolation() -> Result<()> {
        let key = TokenKey::new(&[42; 32], "https://build.example/")?;
        let access = Access {
            repos: BTreeMap::from([(
                "team/*".into(),
                Permissions {
                    control: true,
                    ..Default::default()
                },
            )]),
            exec: false,
        };
        let (token, _) = key.issue("ci".into(), Duration::from_secs(60), access)?;
        let claims = key.verify(&token)?;
        assert!(claims.allows("team/project", Permission::Control));
        assert!(claims.allows("team/project", Permission::Read));
        assert!(!claims.allows("team/project", Permission::Admin));
        assert!(!claims.allows("team/sub/project", Permission::Read));
        assert!(!claims.allows("other/project", Permission::Control));
        assert!(claims.allows("team/project", Permission::Trigger));
        assert!(!claims.allows("team/project", Permission::Register));
        assert!(!claims.is_server_admin());
        let narrow = Access {
            repos: BTreeMap::from([(
                "team/*".into(),
                Permissions {
                    trigger: true,
                    register: true,
                    ..Default::default()
                },
            )]),
            exec: false,
        };
        let (token, _) = key.issue("forge".into(), Duration::from_secs(60), narrow)?;
        let claims = key.verify(&token)?;
        assert!(claims.allows("team/project", Permission::Trigger));
        assert!(claims.allows("team/project", Permission::Register));
        assert!(!claims.allows("team/project", Permission::Control));
        assert!(!claims.allows("team/project", Permission::Read));
        assert!(!claims.allows("team/project", Permission::Admin));
        assert!(
            TokenKey::new(&[43; 32], "https://build.example/")?
                .verify(&token)
                .is_err()
        );
        assert!(
            TokenKey::new(&[42; 32], "https://other.example/")?
                .verify(&token)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn rejects_expired_and_future_tokens() -> Result<()> {
        let key = TokenKey::new(&[42; 32], "cast")?;
        let (_, mut claims) = key.issue("ci".into(), Duration::from_secs(60), Access::default())?;
        claims.exp = 1;
        let token = key.sign_claims(&claims, TokenAlg::Hs256)?;
        assert!(key.verify(&token).is_err());
        claims.exp = u64::MAX / 2;
        claims.nbf = claims.exp - 1;
        let token = key.sign_claims(&claims, TokenAlg::Hs256)?;
        assert!(key.verify(&token).is_err());
        Ok(())
    }

    #[test]
    fn legacy_cast_namespace_and_keygen_helpers_work() -> Result<()> {
        let hs512 = keygen_hs512()?;
        assert_eq!(hs512.len(), 64);
        let (seed, pk) = keygen_mldsa65()?;
        assert_eq!(seed.len(), 32);
        assert_eq!(pk.len(), PK_LEN);
        let (derived_pk, _) = parse_mldsa65_secret(&seed)?;
        assert_eq!(derived_pk.into_bytes(), pk);

        let key = TokenKey::new(&[42; 32], "https://build.example/")?;
        let header_b64 = URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"HS256"}"#);
        let payload = serde_json::json!({
            "sub": "legacy",
            "iss": "https://build.example/",
            "aud": "https://build.example/",
            "iat": 1_700_000_000u64,
            "nbf": 1_700_000_000u64,
            "exp": 4_102_444_800u64,
            "jti": "legacy-jti",
            "https://jwt.cast.dev/v1": {
                "repos": {
                    "team/*": { "read": true, "control": true }
                }
            }
        });
        let payload_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload)?);
        let input = format!("{header_b64}.{payload_b64}");
        let mut mac = HmacSha256::new_from_slice(&[42; 32])?;
        mac.update(input.as_bytes());
        let sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        let claims = key.verify_at(&format!("{input}.{sig}"), 1_800_000_000)?;
        assert_eq!(claims.sub, "legacy");
        assert!(claims.allows("team/app", Permission::Control));
        assert!(!claims.allows("other/app", Permission::Read));

        // Base64url-encoded HS512 keyfile (87 bytes with trailing newline) decodes to the 64 raw bytes.
        let b64_file = format!("{}\n", URL_SAFE_NO_PAD.encode(hs512));
        assert_eq!(b64_file.len(), 87);
        assert_eq!(parse_hs512_secret(b64_file.as_bytes())?, hs512);
        // Raw 64-byte binary HS512 keyfile also works.
        assert_eq!(parse_hs512_secret(&hs512)?, hs512);
        Ok(())
    }

    #[test]
    fn repo_scoped_exec_token_does_not_grant_global_exec() -> Result<()> {
        let key = TokenKey::new(&[42; 32], "https://build.example/")?;
        let access = Access {
            repos: BTreeMap::from([(
                "alice/sandbox".into(),
                Permissions {
                    exec: true,
                    ..Default::default()
                },
            )]),
            exec: false,
        };
        let (_, claims) = key.issue("alice".into(), Duration::from_secs(60), access)?;
        assert!(claims.allows_exec(Some("alice/sandbox")));
        assert!(!claims.allows_exec(Some("bob/other")));
        assert!(!claims.allows_exec(None));
        assert!(claims.allows_cas());

        let global = Access {
            repos: BTreeMap::new(),
            exec: true,
        };
        let (_, global_claims) = key.issue("alice".into(), Duration::from_secs(60), global)?;
        assert!(global_claims.allows_exec(None));
        assert!(global_claims.allows_exec(Some("any/repo")));
        Ok(())
    }

    #[test]
    fn from_config_defaults_expected_issuer_and_servworks_requires_jti() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let secret_path = dir.path().join("hs512");
        let secret = [9u8; 64];
        std::fs::write(&secret_path, secret)?;
        let cfg = crate::server::config::Token {
            hs512_secret_file: Some(secret_path),
            ..Default::default()
        };
        let key = TokenKey::from_config(&cfg, "https://cast.example/")?.unwrap();
        let (tok, _) = key.issue("alice".into(), Duration::from_secs(60), Access::default())?;
        assert!(key.verify(&tok).is_ok());

        // Token signed with same key but different issuer must be rejected.
        let other = TokenKey::from_hs512(
            &secret,
            Some("https://other.example/".into()),
            Some("https://cast.example/".into()),
        )?;
        let (other_tok, _) =
            other.issue("alice".into(), Duration::from_secs(60), Access::default())?;
        assert!(key.verify(&other_tok).is_err());

        // Servworks token with empty jti must be rejected.
        let header_b64 = URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"HS512"}"#);
        let payload = serde_json::json!({
            "sub": "alice",
            "iss": "https://cast.example/",
            "aud": "https://cast.example/",
            "iat": 1_700_000_000u64,
            "nbf": 1_700_000_000u64,
            "exp": 4_102_444_800u64,
            "jti": "",
            "https://jwt.servworks.dev/v1": { "admin": false }
        });
        let payload_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload)?);
        let input = format!("{header_b64}.{payload_b64}");
        let mut mac = HmacSha512::new_from_slice(&secret)?;
        mac.update(input.as_bytes());
        let sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        assert!(
            key.verify_at(&format!("{input}.{sig}"), 1_800_000_000)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn token_rejects_invalid_subjects_on_issue_and_verify() -> Result<()> {
        let secret = [11u8; 64];
        let key = TokenKey::from_hs512(
            &secret,
            Some("https://cast.example/".into()),
            Some("cast".into()),
        )?;
        let too_long = "a".repeat(513);
        for bad_sub in ["", " alice", "alice ", "ali\nce", "ali\0ce", &too_long] {
            assert!(
                key.issue(
                    bad_sub.to_owned(),
                    Duration::from_secs(60),
                    Access::default()
                )
                .is_err(),
                "issue should reject {bad_sub:?}"
            );
            let header_b64 = URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"HS512"}"#);
            let payload = serde_json::json!({
                "sub": bad_sub,
                "iss": "https://cast.example/",
                "aud": "cast",
                "iat": 1_700_000_000u64,
                "nbf": 1_700_000_000u64,
                "exp": 4_102_444_800u64,
                "jti": "jti-1",
                "https://jwt.servworks.dev/v1": { "admin": false }
            });
            let payload_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload)?);
            let input = format!("{header_b64}.{payload_b64}");
            let mut mac = HmacSha512::new_from_slice(&secret)?;
            mac.update(input.as_bytes());
            let sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
            assert!(
                key.verify_at(&format!("{input}.{sig}"), 1_800_000_000)
                    .is_err(),
                "verify should reject {bad_sub:?}"
            );
        }
        Ok(())
    }
}
