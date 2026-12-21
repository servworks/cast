//! Outbound webhook formatting, HMAC-SHA256 signing, SSRF protection, and delivery.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hmac::{Hmac, KeyInit, Mac};
use ring::{
    aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use crate::server::{
    AppState,
    database::{
        self,
        entities::{webhook, webhook_delivery},
    },
};

type HmacSha256 = Hmac<Sha256>;

/// Supported outbound webhook event names.
pub const VALID_EVENTS: &[&str] = &[
    "run.started",
    "run.succeeded",
    "run.failed",
    "job.failed",
    "publication.failed",
    "builder.unreachable",
    "*",
];

/// Supported outbound webhook payload formats.
pub const VALID_FORMATS: &[&str] = &["generic", "slack", "matrix", "discord"];

/// Validates a webhook payload format identifier.
pub fn validate_format(format: &str) -> Result<()> {
    ensure!(
        VALID_FORMATS.contains(&format),
        "unsupported webhook format {format:?}; expected one of: {}",
        VALID_FORMATS.join(", ")
    );
    Ok(())
}

/// Validates a non-empty list of subscribed webhook event names.
pub fn validate_events(events: &[String]) -> Result<()> {
    ensure!(
        !events.is_empty() && events.len() <= 32,
        "events must contain between 1 and 32 entries"
    );
    for event in events {
        ensure!(
            VALID_EVENTS.contains(&event.as_str()),
            "unsupported webhook event {event:?}; expected one of: {}",
            VALID_EVENTS.join(", ")
        );
    }
    Ok(())
}

fn is_forbidden_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        || o[0] == 0
        || (o[0] == 100 && (64..=127).contains(&o[1]))
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
}

fn is_forbidden_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_forbidden_v4(v4);
    }
    let segs = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (segs[0] & 0xfe00) == 0xfc00
        || (segs[0] & 0xffc0) == 0xfe80
}

/// Returns whether an IP address is loopback, private, link-local, metadata, or reserved.
pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_v4(v4),
        IpAddr::V6(v6) => is_forbidden_v6(v6),
    }
}

/// Validates a webhook destination URL against scheme, credential, and SSRF rules.
pub fn validate_url(raw: &str, allow_private: bool) -> Result<Url> {
    let url = Url::parse(raw).context("invalid webhook URL")?;
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "webhook URL must use http or https"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "webhook URL must not contain embedded credentials"
    );
    let host = url.host().context("webhook URL must have a host")?;
    if !allow_private {
        match host {
            url::Host::Ipv4(ip) => {
                ensure!(
                    !is_forbidden_v4(ip),
                    "webhook URL targets a private or loopback IP address"
                );
            }
            url::Host::Ipv6(ip) => {
                ensure!(
                    !is_forbidden_v6(ip),
                    "webhook URL targets a private or loopback IP address"
                );
            }
            url::Host::Domain(domain) => {
                let lower = domain.to_ascii_lowercase();
                let blocked = lower == "localhost"
                    || lower.ends_with(".localhost")
                    || lower.ends_with(".local")
                    || lower.ends_with(".internal")
                    || lower == "metadata.google.internal";
                ensure!(
                    !blocked,
                    "webhook URL targets a blocked local or metadata host"
                );
            }
        }
    }
    Ok(url)
}

async fn check_resolved_ssrf(url: &Url, allow_private: bool) -> Result<()> {
    if allow_private {
        return Ok(());
    }
    let host = url.host_str().context("webhook URL missing host")?;
    let port = url.port_or_known_default().unwrap_or(80);
    let addrs: Vec<_> = tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("resolving webhook host {host}"))?
        .collect();
    ensure!(!addrs.is_empty(), "webhook host {host} did not resolve");
    for addr in addrs {
        ensure!(
            !is_forbidden_ip(addr.ip()),
            "webhook host {host} resolved to forbidden address {}",
            addr.ip()
        );
    }
    Ok(())
}

fn fallback_key(state: &AppState) -> Result<LessSafeKey> {
    let material = format!(
        "cast-webhook-secret:{}:{}",
        state.config.database.url, state.config.api_endpoint
    );
    let digest = Sha256::digest(material.as_bytes());
    let key = UnboundKey::new(&CHACHA20_POLY1305, &digest)
        .map_err(|_| anyhow::anyhow!("invalid webhook fallback key"))?;
    Ok(LessSafeKey::new(key))
}

fn seal_with_key(key: &LessSafeKey, aad: &str, plaintext: &[u8]) -> Result<(String, String)> {
    let mut nonce = [0u8; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| anyhow::anyhow!("randomness failure sealing webhook secret"))?;
    let mut buf = plaintext.to_vec();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::from(aad.as_bytes()),
        &mut buf,
    )
    .map_err(|_| anyhow::anyhow!("encrypting webhook secret failed"))?;
    Ok((STANDARD.encode(nonce), STANDARD.encode(buf)))
}

fn open_with_key(key: &LessSafeKey, aad: &str, nonce_b64: &str, ct_b64: &str) -> Result<Vec<u8>> {
    let nonce: [u8; NONCE_LEN] = STANDARD
        .decode(nonce_b64)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("corrupt webhook secret nonce"))?;
    let mut buf = STANDARD.decode(ct_b64)?;
    let plain = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(aad.as_bytes()),
            &mut buf,
        )
        .map_err(|_| anyhow::anyhow!("decrypting webhook secret failed"))?;
    Ok(plain.to_vec())
}

/// Encrypts a webhook signing secret for storage in `webhook.secret_ciphertext`.
pub async fn encrypt_secret(state: &AppState, webhook_id: &str, plaintext: &str) -> Result<String> {
    ensure!(
        !plaintext.is_empty() && plaintext.len() <= 4096,
        "webhook secret must be 1..=4096 bytes"
    );
    let aad = format!("webhook:{webhook_id}");
    if state.config.secrets.key_file.is_some() {
        let sealed = crate::server::secrets::seal_text(state, &aad, plaintext).await?;
        return Ok(format!("v1:{sealed}"));
    }
    let key = fallback_key(state)?;
    let (nonce, ct) = seal_with_key(&key, &aad, plaintext.as_bytes())?;
    Ok(format!("fb:{nonce}:{ct}"))
}

pub(crate) fn decrypt_fallback_secret(
    state: &AppState,
    webhook_id: &str,
    rest: &str,
) -> Result<Vec<u8>> {
    let (nonce, ct) = rest
        .split_once(':')
        .context("malformed encrypted webhook secret")?;
    let aad = format!("webhook:{webhook_id}");
    let key = fallback_key(state)?;
    open_with_key(&key, &aad, nonce, ct)
}

/// Decrypts a stored `webhook.secret_ciphertext` value.
pub async fn decrypt_secret(state: &AppState, webhook_id: &str, stored: &str) -> Result<String> {
    let aad = format!("webhook:{webhook_id}");
    if let Some(rest) = stored.strip_prefix("v1:") {
        return crate::server::secrets::open_text(state, &aad, rest).await;
    }
    if let Some(rest) = stored.strip_prefix("fb:") {
        let bytes = decrypt_fallback_secret(state, webhook_id, rest)?;
        return String::from_utf8(bytes).context("webhook secret is not UTF-8");
    }
    bail!("unsupported webhook secret ciphertext format")
}

/// Computes `sha256=<hex>` HMAC-SHA256 signature for an outbound webhook payload.
pub fn sign_payload(secret: &str, body: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key size");
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

fn summarize(event: &str, data: &Value) -> String {
    let repo = data.get("repo").and_then(Value::as_str);
    let run_id = data.get("run_id").and_then(Value::as_str);
    let attr = data.get("attr").and_then(Value::as_str);
    let builder = data.get("builder").and_then(Value::as_str);
    let error = data.get("error").and_then(Value::as_str);
    let mut parts = vec![format!("[cast] {event}")];
    if let Some(r) = repo {
        parts.push(format!("repo={r}"));
    }
    if let Some(b) = builder {
        parts.push(format!("builder={b}"));
    }
    if let Some(a) = attr {
        parts.push(format!("attr={a}"));
    }
    if let Some(r) = run_id {
        parts.push(format!("run={r}"));
    }
    if let Some(e) = error {
        let short: String = e.chars().take(200).collect();
        parts.push(format!("error={short}"));
    }
    parts.join(" | ")
}

fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn event_color(event: &str) -> u32 {
    match event {
        "run.succeeded" => 0x2ECC71,
        "run.failed" | "job.failed" | "publication.failed" | "builder.unreachable" => 0xE74C3C,
        "run.started" => 0x3498DB,
        _ => 0x95A5A6,
    }
}

/// Formats an event payload according to the webhook's configured output format.
pub fn format_payload(format: &str, event: &str, data: &Value) -> Value {
    let summary = summarize(event, data);
    match format {
        "slack" => json!({
            "text": summary,
            "blocks": [
                {
                    "type": "section",
                    "text": {
                        "type": "mrkdwn",
                        "text": summary,
                    }
                }
            ],
            "event": event,
            "data": data,
        }),
        "matrix" => json!({
            "msgtype": "m.notice",
            "body": summary,
            "format": "org.matrix.custom.html",
            "formatted_body": format!("<p>{}</p>", escape_html(&summary)),
            "event": event,
            "data": data,
        }),
        "discord" => json!({
            "content": summary,
            "embeds": [
                {
                    "title": event,
                    "description": summary,
                    "color": event_color(event),
                }
            ],
            "event": event,
            "data": data,
        }),
        _ => json!({
            "event": event,
            "timestamp": database::now(),
            "data": data,
        }),
    }
}

/// Sends a formatted webhook payload with HMAC signing, SSRF verification, and retry backoff.
pub async fn deliver_payload(
    state: &AppState,
    hook: &webhook::Model,
    event: &str,
    payload: &Value,
) -> Result<webhook_delivery::Model> {
    let delivery_id = uuid::Uuid::new_v4().to_string();
    let created_at = database::now();
    let payload_json = serde_json::to_string(payload)?;
    let allow_private = state.config.webhooks.allow_private_urls;

    let mut status_code: Option<i32> = None;
    let mut response_body: Option<String> = None;
    let mut succeeded = false;
    let mut error_msg: Option<String> = None;
    let mut delivered_at: Option<i64> = None;
    let mut attempts: i32 = 0;

    let max_attempts = state.config.webhooks.max_attempts.clamp(1, 5);
    let timeout = Duration::from_secs(state.config.webhooks.timeout_secs.clamp(1, 60));

    let url_check = match validate_url(&hook.url, allow_private) {
        Ok(parsed) => match check_resolved_ssrf(&parsed, allow_private).await {
            Ok(()) => Ok(parsed),
            Err(err) => Err(err),
        },
        Err(err) => Err(err),
    };

    let secret = match &hook.secret_ciphertext {
        Some(ct) => match decrypt_secret(state, &hook.id, ct).await {
            Ok(s) => Some(s),
            Err(err) => {
                error_msg = Some(format!("decrypting secret: {err:#}"));
                None
            }
        },
        None => None,
    };

    if error_msg.is_none() {
        match url_check {
            Err(err) => {
                attempts = 1;
                error_msg = Some(format!("{err:#}"));
            }
            Ok(parsed_url) => {
                let client = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .connect_timeout(timeout)
                    .timeout(timeout)
                    .build()?;
                let body_bytes = payload_json.as_bytes();
                let sig = secret.as_deref().map(|s| sign_payload(s, body_bytes));

                for attempt in 1..=max_attempts {
                    attempts = attempt as i32;
                    let mut req = client
                        .post(parsed_url.clone())
                        .header(reqwest::header::CONTENT_TYPE, "application/json")
                        .header(
                            reqwest::header::USER_AGENT,
                            format!("cast-webhook/{}", env!("CARGO_PKG_VERSION")),
                        )
                        .header("X-Cast-Event", event)
                        .header("X-Cast-Delivery", &delivery_id)
                        .body(body_bytes.to_vec());
                    if let Some(ref s) = sig {
                        req = req.header("X-Cast-Signature-256", s);
                    }
                    match req.send().await {
                        Ok(resp) => {
                            let code = resp.status().as_u16();
                            status_code = Some(i32::from(code));
                            let text = resp.text().await.unwrap_or_default();
                            let truncated: String = text.chars().take(4096).collect();
                            response_body = Some(truncated);
                            if (200..300).contains(&code) {
                                succeeded = true;
                                error_msg = None;
                                delivered_at = Some(database::now());
                                break;
                            }
                            error_msg = Some(format!("HTTP {code}"));
                        }
                        Err(err) => {
                            error_msg = Some(format!("{err}"));
                        }
                    }
                    if attempt < max_attempts {
                        let delay_ms = (200u64 << (attempt - 1)).min(5000);
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                }
            }
        }
    }

    let model = webhook_delivery::ActiveModel {
        id: Set(delivery_id),
        webhook_id: Set(hook.id.clone()),
        event: Set(event.to_owned()),
        payload_json: Set(payload_json),
        status_code: Set(status_code),
        response_body: Set(response_body),
        attempts: Set(attempts.max(1)),
        succeeded: Set(succeeded),
        error: Set(error_msg),
        created_at: Set(created_at),
        delivered_at: Set(delivered_at),
    }
    .insert(&state.db)
    .await?;
    Ok(model)
}

/// Synchronously delivers an event to all enabled matching webhooks.
pub async fn dispatch_sync(
    state: &AppState,
    event: &str,
    repo: Option<(&str, &str)>,
    data: Value,
) -> Result<Vec<webhook_delivery::Model>> {
    let hooks = webhook::Entity::find()
        .filter(webhook::Column::Enabled.eq(true))
        .all(&state.db)
        .await?;
    let mut deliveries = Vec::new();
    for hook in hooks {
        let scope_match = match (&hook.repo_owner, &hook.repo_name) {
            (None, None) => true,
            (Some(owner), Some(name)) => {
                repo.is_some_and(|(o, n)| o == owner.as_str() && n == name.as_str())
            }
            _ => false,
        };
        if !scope_match {
            continue;
        }
        let subscribed: Vec<String> = serde_json::from_str(&hook.events_json).unwrap_or_default();
        if !subscribed.iter().any(|e| e == "*" || e == event) {
            continue;
        }
        let payload = format_payload(&hook.format, event, &data);
        match deliver_payload(state, &hook, event, &payload).await {
            Ok(delivery) => deliveries.push(delivery),
            Err(err) => {
                tracing::warn!(webhook = %hook.id, event, %err, "recording webhook delivery failed");
            }
        }
    }
    Ok(deliveries)
}

/// Spawns asynchronous outbound webhook delivery for an event.
pub fn dispatch(
    state: &AppState,
    event: &'static str,
    repo: Option<(String, String)>,
    data: Value,
) {
    let state = state.clone();
    tokio::spawn(async move {
        let repo_ref = repo.as_ref().map(|(o, n)| (o.as_str(), n.as_str()));
        if let Err(err) = dispatch_sync(&state, event, repo_ref, data).await {
            tracing::warn!(event, %err, "outbound webhook dispatch failed");
        }
    });
}
