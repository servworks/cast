use std::{
    collections::BTreeMap,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, ensure};
use glob::{MatchOptions, Pattern};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};

pub const CLAIM_NAMESPACE: &str = "https://jwt.muros.dev/v1";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Permissions {
    #[serde(default)]
    pub read: bool,
    #[serde(default)]
    pub control: bool,
    #[serde(default)]
    pub admin: bool,
    /// Send triggers, without the rest of control.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trigger: bool,
    /// Register repositories that match the pattern, without the rest of admin.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub register: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Access {
    pub repos: BTreeMap<String, Permissions>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,
    pub exp: u64,
    pub iat: u64,
    pub nbf: u64,
    pub iss: String,
    pub aud: String,
    pub jti: String,
    #[serde(rename = "https://jwt.muros.dev/v1")]
    pub access: Access,
}

#[derive(Clone, Copy)]
pub enum Permission {
    Read,
    Trigger,
    Control,
    Register,
    Admin,
}

impl Claims {
    pub fn allows(&self, repo: &str, permission: Permission) -> bool {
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
                    Permission::Admin => granted.admin,
                }
        })
    }

    pub fn is_server_admin(&self) -> bool {
        self.access.repos.get("*/*").is_some_and(|p| p.admin)
    }
}

#[derive(Clone)]
pub struct TokenKey {
    encoding: EncodingKey,
    decoding: DecodingKey,
    issuer: String,
}

impl TokenKey {
    pub fn new(secret: &[u8], issuer: &str) -> Result<Self> {
        ensure!(
            secret.len() >= 32,
            "token secret must contain at least 32 bytes"
        );
        ensure!(!issuer.is_empty(), "token issuer must not be empty");
        Ok(Self {
            encoding: EncodingKey::from_secret(secret),
            decoding: DecodingKey::from_secret(secret),
            issuer: issuer.to_owned(),
        })
    }

    pub fn issue(
        &self,
        subject: String,
        validity: Duration,
        access: Access,
    ) -> Result<(String, Claims)> {
        ensure!(!subject.is_empty(), "token subject must not be empty");
        ensure!(validity.as_secs() > 0, "token validity must be positive");
        for pattern in access.repos.keys() {
            Pattern::new(pattern)?;
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let claims = Claims {
            sub: subject,
            exp: now
                .checked_add(validity.as_secs())
                .ok_or_else(|| anyhow::anyhow!("token expiry overflow"))?,
            iat: now,
            nbf: now,
            iss: self.issuer.clone(),
            aud: self.issuer.clone(),
            jti: uuid::Uuid::new_v4().to_string(),
            access,
        };
        let encoded =
            jsonwebtoken::encode(&Header::new(Algorithm::HS256), &claims, &self.encoding)?;
        Ok((encoded, claims))
    }

    pub fn verify(&self, token: &str) -> Result<Claims> {
        let mut validation = Validation::new(Algorithm::HS256);
        validation.set_issuer(&[&self.issuer]);
        validation.set_audience(&[&self.issuer]);
        validation.set_required_spec_claims(&["exp", "sub", "iss", "aud", "nbf"]);
        validation.validate_nbf = true;
        validation.leeway = 0;
        Ok(jsonwebtoken::decode::<Claims>(token, &self.decoding, &validation)?.claims)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let key = TokenKey::new(&[42; 32], "muros")?;
        let (_, mut claims) = key.issue("ci".into(), Duration::from_secs(60), Access::default())?;
        claims.exp = 1;
        let token = jsonwebtoken::encode(&Header::new(Algorithm::HS256), &claims, &key.encoding)?;
        assert!(key.verify(&token).is_err());
        claims.exp = u64::MAX / 2;
        claims.nbf = claims.exp - 1;
        let token = jsonwebtoken::encode(&Header::new(Algorithm::HS256), &claims, &key.encoding)?;
        assert!(key.verify(&token).is_err());
        Ok(())
    }
}
