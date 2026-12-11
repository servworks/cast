use axum::http::{HeaderMap, HeaderValue};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use cookie::{Cookie, SameSite, time::Duration};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set, TransactionTrait};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use super::{Identity, single};
use crate::server::{
    AppState,
    api::ApiError,
    database::{self, entities::web_session},
};

const LIFETIME: i64 = 12 * 60 * 60;

pub(super) fn random() -> Result<String, ApiError> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes)
        .map_err(|error| ApiError::Internal(anyhow::anyhow!("session entropy: {error}")))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

pub(super) fn digest(raw: &str) -> String {
    format!("{:x}", Sha256::digest(raw.as_bytes()))
}

fn name(state: &AppState) -> &'static str {
    if state.config.api_endpoint.scheme() == "https" {
        "__Host-cast"
    } else {
        "cast_session"
    }
}

pub(super) fn provider(state: &AppState) -> Result<String, ApiError> {
    let binding = if let Some(proxy) = &state.config.auth.proxy {
        serde_json::json!([
            "proxy",
            state.config.api_endpoint,
            proxy.header,
            proxy.groups_header,
            proxy.trusted_proxies,
            proxy.trusted_unix_socket,
            proxy.proxy_secret_file,
            proxy.admin_group
        ])
    } else if let Some(oidc) = &state.config.auth.oidc {
        serde_json::json!([
            "oidc",
            state.config.api_endpoint,
            oidc.issuer,
            oidc.client_id,
            oidc.admin_claim,
            oidc.admin_value
        ])
    } else {
        return Err(ApiError::Unauthorized);
    };
    Ok(digest(&binding.to_string()))
}

pub(super) fn read_cookie(headers: &HeaderMap, name: &str) -> Result<Option<String>, ApiError> {
    let mut raw = None;
    for header in headers.get_all("cookie") {
        let header = String::from_utf8_lossy(header.as_bytes());
        for cookie in Cookie::split_parse(header.as_ref()).flatten() {
            if cookie.name() == name && raw.replace(cookie.value().to_owned()).is_some() {
                return Err(ApiError::Unauthorized);
            }
        }
    }
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.len() != 43 || URL_SAFE_NO_PAD.decode(&raw).is_err() {
        return Ok(None);
    }
    Ok(Some(raw))
}

pub(super) async fn load(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Option<web_session::Model>, ApiError> {
    let Some(raw) = read_cookie(headers, name(state))? else {
        return Ok(None);
    };
    Ok(web_session::Entity::find_by_id(digest(&raw))
        .filter(web_session::Column::ExpiresAt.gt(database::now()))
        .filter(web_session::Column::Provider.eq(provider(state)?))
        .one(&state.db)
        .await?)
}

pub(super) fn cookie(
    state: &AppState,
    name: &str,
    value: String,
    lifetime: i64,
) -> Result<HeaderValue, ApiError> {
    Cookie::build((name.to_owned(), value))
        .path("/")
        .http_only(true)
        .secure(state.config.api_endpoint.scheme() == "https")
        .same_site(SameSite::Lax)
        .max_age(Duration::seconds(lifetime))
        .build()
        .to_string()
        .parse()
        .map_err(|error| ApiError::Internal(anyhow::anyhow!("session cookie: {error}")))
}

pub(crate) async fn create(
    state: &AppState,
    identity: &mut Identity,
) -> Result<HeaderValue, ApiError> {
    create_until(state, identity, None).await
}

pub(super) async fn create_until(
    state: &AppState,
    identity: &mut Identity,
    expires_at: Option<i64>,
) -> Result<HeaderValue, ApiError> {
    if !identity.signed_in() || identity.claims.is_some() {
        return Err(ApiError::Unauthorized);
    }
    let now = database::now();
    let expires_at = expires_at
        .unwrap_or(now + LIFETIME * 1000)
        .min(now + LIFETIME * 1000);
    if expires_at < now + 1000 {
        return Err(ApiError::Unauthorized);
    }
    let raw = random()?;
    let csrf = random()?;
    let id = digest(&raw);
    let tx = state.db.begin().await?;
    web_session::Entity::delete_many()
        .filter(web_session::Column::ExpiresAt.lte(database::now()))
        .exec(&tx)
        .await?;
    if let Some(id) = &identity.session_id {
        web_session::Entity::delete_by_id(id).exec(&tx).await?;
    }
    web_session::ActiveModel {
        id: Set(id.clone()),
        subject: Set(identity.sub.clone()),
        name: Set(identity.name.clone()),
        admin: Set(identity.admin),
        csrf: Set(csrf.clone()),
        provider: Set(provider(state)?),
        expires_at: Set(expires_at),
    }
    .insert(&tx)
    .await?;
    tx.commit().await?;
    identity.csrf = csrf;
    identity.session_id = Some(id);
    cookie(state, name(state), raw, (expires_at - now) / 1000)
}

pub(super) async fn remove(state: &AppState, identity: &Identity) -> Result<HeaderValue, ApiError> {
    if let Some(id) = &identity.session_id {
        web_session::Entity::delete_by_id(id)
            .exec(&state.db)
            .await?;
    }
    cookie(state, name(state), String::new(), 0)
}

pub(crate) fn check_csrf(
    identity: &Identity,
    headers: &HeaderMap,
    state: &AppState,
    supplied: &str,
) -> Result<(), ApiError> {
    if identity.session_id.is_none()
        || identity.csrf.is_empty()
        || !bool::from(identity.csrf.as_bytes().ct_eq(supplied.as_bytes()))
    {
        return Err(ApiError::Forbidden);
    }
    let expected = state.config.api_endpoint.origin().ascii_serialization();
    let valid = if headers.contains_key("origin") {
        single(headers, "origin") == Some(expected.as_str())
    } else {
        single(headers, "referer")
            .and_then(|value| url::Url::parse(value).ok())
            .is_some_and(|url| url.origin().ascii_serialization() == expected)
    };
    if !valid {
        return Err(ApiError::Forbidden);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreign_and_malformed_cookies_are_ignored_but_duplicates_are_not() {
        let session = "A".repeat(43);
        let mut headers = HeaderMap::new();
        headers.append(
            "cookie",
            axum::http::HeaderValue::from_bytes(
                format!("theme=caf\u{e9}; broken; cast={session}").as_bytes(),
            )
            .unwrap(),
        );
        headers.append("cookie", axum::http::HeaderValue::from_static("=; other=1"));
        assert!(matches!(read_cookie(&headers, "cast"), Ok(Some(found)) if found == session));
        headers.append(
            "cookie",
            axum::http::HeaderValue::from_str(&format!("cast={session}")).unwrap(),
        );
        assert!(read_cookie(&headers, "cast").is_err());
    }
}
