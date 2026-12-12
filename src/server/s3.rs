//! Generic pure-Rust S3-compatible object storage client with SigV4 signing.

use std::{
    fmt,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use hmac::{Hmac, Mac};
use reqwest::{Method, StatusCode};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;
use url::Url;

use crate::server::config::S3Storage;

type HmacSha256 = Hmac<Sha256>;

/// S3 access credentials (static or ephemeral).
#[derive(Clone)]
pub struct S3Credentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
    pub expires_at: Option<u64>,
}

impl fmt::Debug for S3Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Credentials")
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"<redacted>")
            .field("session_token", &self.session_token.is_some())
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Signed SigV4 HTTP headers for an S3 request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigV4Headers {
    pub authorization: String,
    pub amz_date: String,
    pub content_sha256: String,
    pub host: String,
    pub session_token: Option<String>,
}

/// Lightweight S3 SigV4 HTTP client supporting static key files and ephemeral credential exchange.
pub struct S3Client {
    config: S3Storage,
    http: reqwest::Client,
    ephemeral: RwLock<Option<S3Credentials>>,
}

impl S3Client {
    pub fn new(config: S3Storage) -> Result<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(300))
            .build()
            .context("building S3 HTTP client")?;
        Ok(Self {
            config,
            http,
            ephemeral: RwLock::new(None),
        })
    }

    pub fn full_key(&self, key: &str) -> String {
        let prefix = self.config.prefix.trim_matches('/');
        let key = key.trim_start_matches('/');
        if prefix.is_empty() {
            key.to_owned()
        } else {
            format!("{prefix}/{key}")
        }
    }

    pub fn object_url(&self, key: &str) -> Result<Url> {
        let full = self.full_key(key);
        let encoded_key = uri_encode(&full, false);
        let mut url = self.config.endpoint.clone();
        if self.config.force_path_style {
            let base_path = url.path().trim_end_matches('/');
            let encoded_bucket = uri_encode(&self.config.bucket, true);
            url.set_path(&format!("{base_path}/{encoded_bucket}/{encoded_key}"));
        } else {
            let host = url
                .host_str()
                .context("S3 endpoint missing host")?
                .to_owned();
            url.set_host(Some(&format!("{}.{host}", self.config.bucket)))
                .context("setting virtual-host S3 bucket host")?;
            let base_path = url.path().trim_end_matches('/');
            url.set_path(&format!("{base_path}/{encoded_key}"));
        }
        Ok(url)
    }

    async fn credentials(&self) -> Result<S3Credentials> {
        if let (Some(ak_path), Some(sk_path)) = (
            self.config.access_key_file.as_deref(),
            self.config.secret_key_file.as_deref(),
        ) {
            let access_key_id =
                oath::config::load_secret_file(ak_path, "storage.s3.access-key-file")?;
            let secret_access_key =
                oath::config::load_secret_file(sk_path, "storage.s3.secret-key-file")?;
            return Ok(S3Credentials {
                access_key_id: (*access_key_id).clone(),
                secret_access_key: (*secret_access_key).clone(),
                session_token: None,
                expires_at: None,
            });
        }
        let creds_url = self
            .config
            .credentials_url
            .as_ref()
            .context("storage.s3 missing credentials-url")?;
        let token_path = self
            .config
            .token_file
            .as_deref()
            .context("storage.s3 missing token-file")?;
        let now = unix_now();
        if let Some(cached) = self.ephemeral.read().await.as_ref()
            && cached
                .expires_at
                .is_some_and(|exp| now.saturating_add(60) < exp)
        {
            return Ok(cached.clone());
        }
        let bearer = oath::config::load_secret_file(token_path, "storage.s3.token-file")?;
        let resp = self
            .http
            .post(creds_url.clone())
            .bearer_auth(bearer.as_str())
            .json(&serde_json::json!({}))
            .send()
            .await
            .context("requesting ephemeral S3 credentials")?;
        let status = resp.status();
        ensure!(
            status.is_success(),
            "S3 credentials endpoint returned HTTP {}",
            status.as_u16()
        );
        let val: Value = resp
            .json()
            .await
            .context("decoding S3 credentials response")?;
        let access_key_id = val["access_key_id"]
            .as_str()
            .or_else(|| val["accessKeyId"].as_str())
            .context("S3 credentials response missing access_key_id")?
            .to_owned();
        let secret_access_key = val["secret_access_key"]
            .as_str()
            .or_else(|| val["secretAccessKey"].as_str())
            .context("S3 credentials response missing secret_access_key")?
            .to_owned();
        let session_token = val["session_token"]
            .as_str()
            .or_else(|| val["sessionToken"].as_str())
            .map(str::to_owned);
        let expires_at = val["expires_at"]
            .as_u64()
            .or_else(|| val["expires_in"].as_u64().map(|s| now.saturating_add(s)))
            .or_else(|| Some(now.saturating_add(300)));
        let fresh = S3Credentials {
            access_key_id,
            secret_access_key,
            session_token,
            expires_at,
        };
        *self.ephemeral.write().await = Some(fresh.clone());
        Ok(fresh)
    }

    async fn send_signed(
        &self,
        method: Method,
        key: &str,
        body: Vec<u8>,
        content_type: Option<&str>,
    ) -> Result<reqwest::Response> {
        let url = self.object_url(key)?;
        let creds = self.credentials().await?;
        let sig = sign_request(
            method.as_str(),
            &url,
            &self.config.region,
            &creds,
            &body,
            unix_now(),
        )?;
        let mut req = self
            .http
            .request(method, url)
            .header("x-amz-date", &sig.amz_date)
            .header("x-amz-content-sha256", &sig.content_sha256)
            .header(reqwest::header::AUTHORIZATION, &sig.authorization);
        if let Some(ref st) = sig.session_token {
            req = req.header("x-amz-security-token", st);
        }
        if let Some(ct) = content_type {
            req = req.header(reqwest::header::CONTENT_TYPE, ct);
        }
        if !body.is_empty() {
            req = req.body(body);
        }
        req.send().await.context("sending S3 request")
    }

    pub async fn put_object(&self, key: &str, body: Vec<u8>, content_type: &str) -> Result<()> {
        let resp = self
            .send_signed(Method::PUT, key, body, Some(content_type))
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("S3 PUT {key} failed with HTTP {}: {text}", status.as_u16());
        }
        Ok(())
    }

    pub async fn put_file(&self, key: &str, path: &Path, content_type: &str) -> Result<()> {
        let bytes = tokio::fs::read(path)
            .await
            .with_context(|| format!("reading {} for S3 upload", path.display()))?;
        self.put_object(key, bytes, content_type).await
    }

    pub async fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let resp = self.send_signed(Method::GET, key, Vec::new(), None).await?;
        match resp.status() {
            StatusCode::NOT_FOUND => Ok(None),
            status if status.is_success() => Ok(Some(
                resp.bytes().await.context("reading S3 body")?.to_vec(),
            )),
            status => {
                let text = resp.text().await.unwrap_or_default();
                bail!("S3 GET {key} failed with HTTP {}: {text}", status.as_u16())
            }
        }
    }

    pub async fn head_object(&self, key: &str) -> Result<bool> {
        let resp = self
            .send_signed(Method::HEAD, key, Vec::new(), None)
            .await?;
        match resp.status() {
            StatusCode::NOT_FOUND => Ok(false),
            status if status.is_success() => Ok(true),
            status => bail!("S3 HEAD {key} failed with HTTP {}", status.as_u16()),
        }
    }

    pub async fn delete_object(&self, key: &str) -> Result<()> {
        let resp = self
            .send_signed(Method::DELETE, key, Vec::new(), None)
            .await?;
        match resp.status() {
            StatusCode::NOT_FOUND => Ok(()),
            status if status.is_success() => Ok(()),
            status => {
                let text = resp.text().await.unwrap_or_default();
                bail!(
                    "S3 DELETE {key} failed with HTTP {}: {text}",
                    status.as_u16()
                )
            }
        }
    }
}

/// Computes standard S3 SigV4 authorization headers for an HTTP request.
pub fn sign_request(
    method: &str,
    url: &Url,
    region: &str,
    creds: &S3Credentials,
    payload: &[u8],
    now_secs: u64,
) -> Result<SigV4Headers> {
    let (amz_date, date_stamp) = format_amz_timestamps(now_secs);
    let content_sha256 = hex::encode(Sha256::digest(payload));
    let host = format_host_header(url)?;
    let canonical_uri = if url.path().is_empty() {
        "/".to_owned()
    } else {
        url.path().to_owned()
    };
    let canonical_query = canonical_query_string(url);

    let mut headers: Vec<(&str, &str)> = vec![
        ("host", host.as_str()),
        ("x-amz-content-sha256", content_sha256.as_str()),
        ("x-amz-date", amz_date.as_str()),
    ];
    if let Some(ref st) = creds.session_token {
        headers.push(("x-amz-security-token", st.as_str()));
    }
    headers.sort_by_key(|(k, _)| *k);

    let mut canonical_headers = String::new();
    let mut signed_headers = String::new();
    for (idx, (name, value)) in headers.iter().enumerate() {
        canonical_headers.push_str(name);
        canonical_headers.push(':');
        canonical_headers.push_str(value.trim());
        canonical_headers.push('\n');
        if idx > 0 {
            signed_headers.push(';');
        }
        signed_headers.push_str(name);
    }

    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{content_sha256}"
    );
    let scope = format!("{date_stamp}/{region}/s3/aws4_request");
    let canonical_hash = hex::encode(Sha256::digest(canonical_request.as_bytes()));
    let string_to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{canonical_hash}");

    let k_secret = format!("AWS4{}", creds.secret_access_key);
    let k_date = hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes())?;
    let k_region = hmac_sha256(&k_date, region.as_bytes())?;
    let k_service = hmac_sha256(&k_region, b"s3")?;
    let k_signing = hmac_sha256(&k_service, b"aws4_request")?;
    let signature = hex::encode(hmac_sha256(&k_signing, string_to_sign.as_bytes())?);

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        creds.access_key_id
    );
    Ok(SigV4Headers {
        authorization,
        amz_date,
        content_sha256,
        host,
        session_token: creds.session_token.clone(),
    })
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Result<[u8; 32]> {
    let mut mac = HmacSha256::new_from_slice(key)?;
    mac.update(data);
    Ok(mac.finalize().into_bytes().into())
}

fn format_host_header(url: &Url) -> Result<String> {
    let host = url.host_str().context("URL missing host")?;
    Ok(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    })
}

fn canonical_query_string(url: &Url) -> String {
    let mut pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| (uri_encode(&k, true), uri_encode(&v, true)))
        .collect();
    pairs.sort();
    pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// Percent-encodes bytes according to S3 SigV4 rules (RFC 3986 unreserved set).
pub fn uri_encode(input: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b'/' if !encode_slash => out.push('/'),
            other => {
                out.push('%');
                out.push_str(&format!("{other:02X}"));
            }
        }
    }
    out
}

/// Converts Unix seconds into `(YYYYMMDDTHHMMSSZ, YYYYMMDD)` in UTC.
pub fn format_amz_timestamps(unix_secs: u64) -> (String, String) {
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil_from_days algorithm (UTC Gregorian calendar).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    let date_stamp = format!("{year:04}{month:02}{day:02}");
    let amz_date = format!("{date_stamp}T{hour:02}{minute:02}{second:02}Z");
    (amz_date, date_stamp)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_format_utc_dates_accurately() {
        assert_eq!(
            format_amz_timestamps(0),
            ("19700101T000000Z".into(), "19700101".into())
        );
        // 2013-05-24T00:00:00Z (AWS SigV4 specification reference timestamp)
        assert_eq!(
            format_amz_timestamps(1_369_353_600),
            ("20130524T000000Z".into(), "20130524".into())
        );
        // Leap day: 2024-02-29T12:34:56Z
        assert_eq!(
            format_amz_timestamps(1_709_210_096),
            ("20240229T123456Z".into(), "20240229".into())
        );
    }

    #[test]
    fn sigv4_produces_deterministic_spec_compliant_signature() -> Result<()> {
        let creds = S3Credentials {
            access_key_id: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
            expires_at: None,
        };
        let url = Url::parse("https://examplebucket.s3.amazonaws.com/test.txt")?;
        let signed = sign_request("GET", &url, "us-east-1", &creds, b"", 1_369_353_600)?;
        assert_eq!(signed.amz_date, "20130524T000000Z");
        assert_eq!(
            signed.content_sha256,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert!(signed.authorization.starts_with(
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="
        ));
        let sig_hex = signed.authorization.rsplit("Signature=").next().unwrap();
        assert_eq!(sig_hex.len(), 64);
        assert!(sig_hex.bytes().all(|b| b.is_ascii_hexdigit()));
        Ok(())
    }
}
