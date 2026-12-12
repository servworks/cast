use std::{collections::BTreeMap, io, time::Duration};

use axum::{
    extract::{Query, State},
    http::{HeaderMap, header},
    response::{IntoResponse, Redirect, Response},
};
use openidconnect::{
    AccessTokenHash, AuthType, AuthorizationCode, AuthorizationCodeHash, ClientId, ClientSecret,
    CsrfToken, EndpointMaybeSet, EndpointNotSet, EndpointSet, HttpRequest, HttpResponse, IdToken,
    IssuerUrl, Nonce, OAuth2TokenResponse, PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, Scope,
    TokenResponse,
    core::{
        CoreAuthenticationFlow, CoreClient, CoreClientAuthMethod, CoreGenderClaim,
        CoreJweContentEncryptionAlgorithm, CoreJwsSigningAlgorithm, CoreProviderMetadata,
    },
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, Set, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncReadExt;

use super::{Identity, sessions};
use crate::server::{
    AppState,
    api::ApiError,
    config::validate_auth_url,
    database::{self, entities::oidc_login},
};

type Client = CoreClient<
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointMaybeSet,
    EndpointMaybeSet,
>;

const METADATA_SECONDS: u64 = 600;
const LOGINS_PER_CLIENT: usize = 20;
const TRACKED_CLIENTS: usize = 100_000;

pub(crate) struct OidcState {
    metadata: tokio::sync::Mutex<Option<(std::time::Instant, CoreProviderMetadata)>>,
    clients: std::sync::Mutex<std::collections::HashMap<std::net::IpAddr, Vec<i64>>>,
    pub(crate) callbacks: tokio::sync::Semaphore,
}

impl Default for OidcState {
    fn default() -> Self {
        Self {
            metadata: tokio::sync::Mutex::new(None),
            clients: std::sync::Mutex::new(std::collections::HashMap::new()),
            callbacks: tokio::sync::Semaphore::new(8),
        }
    }
}

impl OidcState {
    fn admit(&self, client: Option<std::net::IpAddr>, now: i64) -> bool {
        let Some(client) = client else {
            return true;
        };
        let Ok(mut clients) = self.clients.lock() else {
            return false;
        };
        let horizon = now - LOGIN_SECONDS * 1000;
        if clients.len() >= TRACKED_CLIENTS {
            clients.retain(|_, logins| {
                logins.retain(|started| *started > horizon);
                !logins.is_empty()
            });
            if clients.len() >= TRACKED_CLIENTS {
                return false;
            }
        }
        let logins = clients.entry(client).or_default();
        logins.retain(|started| *started > horizon);
        if logins.len() >= LOGINS_PER_CLIENT {
            return false;
        }
        logins.push(now);
        true
    }

    /// Frees the oldest outstanding login of a client once one of its logins finished.
    fn release(&self, client: Option<std::net::IpAddr>) {
        let (Some(client), Ok(mut clients)) = (client, self.clients.lock()) else {
            return;
        };
        if let Some(logins) = clients.get_mut(&client) {
            if !logins.is_empty() {
                logins.remove(0);
            }
            if logins.is_empty() {
                clients.remove(&client);
            }
        }
    }
}

/// Resolves the client IP from the socket peer, consulting `X-Forwarded-For` from right to left
/// when `peer` is a trusted proxy, normalizing IPv4-mapped IPv6 addresses.
pub(crate) fn resolve_client_ip(
    is_trusted: impl Fn(std::net::IpAddr) -> bool,
    peer: Option<std::net::IpAddr>,
    headers: &HeaderMap,
) -> Option<std::net::IpAddr> {
    use crate::server::config::normalize_ip;
    let peer = normalize_ip(peer?);
    if !is_trusted(peer) {
        return Some(peer);
    }
    let forwarded: Vec<std::net::IpAddr> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|address| address.trim().parse().ok().map(normalize_ip))
        .collect();
    forwarded
        .into_iter()
        .rev()
        .find(|address| !is_trusted(*address))
        .or(Some(peer))
}

/// The browser's address: the socket peer, or behind a trusted proxy the nearest
/// `X-Forwarded-For` address that is not itself a trusted proxy.
pub(crate) fn client_address(
    trusted: &[std::net::IpAddr],
    peer: Option<std::net::IpAddr>,
    headers: &HeaderMap,
) -> Option<std::net::IpAddr> {
    use crate::server::config::normalize_ip;
    resolve_client_ip(
        |ip| trusted.iter().any(|t| normalize_ip(*t) == ip),
        peer,
        headers,
    )
}
type ClaimsToken = IdToken<
    ExtraClaims,
    CoreGenderClaim,
    CoreJweContentEncryptionAlgorithm,
    CoreJwsSigningAlgorithm,
>;
const LOGIN_SECONDS: i64 = 600;
const BODY_LIMIT: usize = 1024 * 1024;

#[derive(Debug, Deserialize, Serialize)]
struct ExtraClaims {
    #[serde(flatten)]
    values: BTreeMap<String, Value>,
}
impl openidconnect::AdditionalClaims for ExtraClaims {}

fn failure() -> ApiError {
    ApiError::BadRequest("OIDC sign-in failed; start again".into())
}

fn cookie_name(state: &AppState) -> &'static str {
    if state.config.api_endpoint.scheme() == "https" {
        "__Host-cast_login"
    } else {
        "cast_login"
    }
}

struct Transport(reqwest::Client);

impl<'a> openidconnect::AsyncHttpClient<'a> for Transport {
    type Error = io::Error;
    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<HttpResponse, io::Error>> + Send + 'a>,
    >;

    fn call(&'a self, request: HttpRequest) -> Self::Future {
        Box::pin(self.send(request))
    }
}

impl Transport {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, io::Error> {
        let denied = || io::Error::other("OIDC HTTP request failed");
        let url = url::Url::parse(&request.uri().to_string()).map_err(|_| denied())?;
        validate_auth_url(&url).map_err(|_| denied())?;
        let request = reqwest::Request::try_from(request).map_err(|_| denied())?;
        let mut response = self.0.execute(request).await.map_err(|_| denied())?;
        if response
            .content_length()
            .is_some_and(|len| len > BODY_LIMIT as u64)
        {
            return Err(denied());
        }
        let mut result = axum::http::Response::builder().status(response.status());
        *result.headers_mut().ok_or_else(denied)? = response.headers().clone();
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| denied())? {
            if body.len() + chunk.len() > BODY_LIMIT {
                return Err(denied());
            }
            body.extend_from_slice(&chunk);
        }
        result.body(body).map_err(|_| denied())
    }
}

async fn client(state: &AppState, refresh: bool) -> Result<(Client, Transport), ApiError> {
    let config = state.config.auth.oidc.as_ref().ok_or(ApiError::NotFound)?;
    let mut secret = String::new();
    let secret_path = oath::config::resolve_credential_path(&config.client_secret_file);
    tokio::fs::File::open(&secret_path)
        .await
        .map_err(|_| ApiError::Unavailable)?
        .take(16385)
        .read_to_string(&mut secret)
        .await
        .map_err(|_| ApiError::Unavailable)?;
    let secret = secret.trim_end_matches(['\r', '\n']);
    if secret.is_empty() || secret.len() > 16384 || secret.chars().any(char::is_control) {
        return Err(ApiError::Unavailable);
    }
    let transport = Transport(
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|_| ApiError::Unavailable)?,
    );
    let metadata = {
        let mut cached = state.oidc.metadata.lock().await;
        match cached.as_ref() {
            Some((fetched, metadata))
                if !refresh && fetched.elapsed() < Duration::from_secs(METADATA_SECONDS) =>
            {
                metadata.clone()
            }
            _ => {
                let issuer =
                    IssuerUrl::new(config.issuer.clone()).map_err(|_| ApiError::Unavailable)?;
                let metadata = CoreProviderMetadata::discover_async(issuer, &transport)
                    .await
                    .map_err(|_| ApiError::Unavailable)?;
                *cached = Some((std::time::Instant::now(), metadata.clone()));
                metadata
            }
        }
    };
    for endpoint in [
        metadata.authorization_endpoint().url(),
        metadata
            .token_endpoint()
            .ok_or(ApiError::Unavailable)?
            .url(),
    ] {
        validate_auth_url(endpoint).map_err(|_| ApiError::Unavailable)?;
    }
    let methods = metadata.token_endpoint_auth_methods_supported();
    let auth = if methods
        .is_none_or(|methods| methods.contains(&CoreClientAuthMethod::ClientSecretBasic))
    {
        AuthType::BasicAuth
    } else if methods
        .is_some_and(|methods| methods.contains(&CoreClientAuthMethod::ClientSecretPost))
    {
        AuthType::RequestBody
    } else {
        return Err(ApiError::Unavailable);
    };
    let redirect = state
        .config
        .api_endpoint
        .join("auth/callback")
        .map_err(|_| ApiError::Unavailable)?;
    let client = CoreClient::from_provider_metadata(
        metadata,
        ClientId::new(config.client_id.clone()),
        Some(ClientSecret::new(secret.into())),
    )
    .set_redirect_uri(RedirectUrl::new(redirect.to_string()).map_err(|_| ApiError::Unavailable)?)
    .set_auth_type(auth);
    Ok((client, transport))
}

pub(super) async fn login(
    state: &AppState,
    identity: Identity,
    headers: &HeaderMap,
) -> Result<Response, ApiError> {
    let _permit = state
        .oidc_limit
        .try_acquire()
        .map_err(|_| ApiError::TooManyRequests)?;
    let trusted = state
        .config
        .auth
        .oidc
        .as_ref()
        .map(|oidc| oidc.trusted_proxies.as_slice())
        .unwrap_or_default();
    if !state.oidc.admit(
        client_address(trusted, identity.peer, headers),
        database::now(),
    ) {
        return Err(ApiError::TooManyRequests);
    }
    let (client, _) = client(state, false).await?;
    let browser = sessions::random()?;
    let csrf = sessions::random()?;
    let nonce = sessions::random()?;
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let (url, csrf, nonce) = client
        .authorize_url(
            CoreAuthenticationFlow::AuthorizationCode,
            || CsrfToken::new(csrf),
            || Nonce::new(nonce),
        )
        .add_scope(Scope::new("profile".into()))
        .set_pkce_challenge(challenge)
        .url();
    let tx = state.db.begin().await?;
    oidc_login::Entity::delete_many()
        .filter(oidc_login::Column::ExpiresAt.lte(database::now()))
        .exec(&tx)
        .await?;
    if let Some(old) = sessions::read_cookie(headers, cookie_name(state))? {
        oidc_login::Entity::delete_many()
            .filter(oidc_login::Column::BrowserHash.eq(sessions::digest(&old)))
            .exec(&tx)
            .await?;
    }
    if oidc_login::Entity::find().count(&tx).await? >= 10000 {
        return Err(ApiError::TooManyRequests);
    }
    oidc_login::ActiveModel {
        id: Set(sessions::digest(csrf.secret())),
        browser_hash: Set(sessions::digest(&browser)),
        nonce: Set(nonce.secret().clone()),
        verifier: Set(verifier.secret().clone()),
        provider: Set(sessions::provider(state)?),
        expires_at: Set(database::now() + LOGIN_SECONDS * 1000),
        previous_session_id: Set(identity.session_id),
    }
    .insert(&tx)
    .await?;
    tx.commit().await?;
    let mut response = Redirect::to(url.as_str()).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        sessions::cookie(state, cookie_name(state), browser, LOGIN_SECONDS)?,
    );
    Ok(response)
}

#[derive(Deserialize)]
pub(super) struct Callback {
    state: String,
    code: Option<String>,
    error: Option<String>,
    iss: Option<String>,
}

pub(super) async fn callback(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Query(query): Query<Callback>,
) -> Result<Response, ApiError> {
    let config = state.config.auth.oidc.as_ref().ok_or(ApiError::NotFound)?;
    let _permit = state
        .oidc
        .callbacks
        .try_acquire()
        .map_err(|_| ApiError::TooManyRequests)?;
    let browser = sessions::read_cookie(&headers, cookie_name(&state))?.ok_or_else(failure)?;
    if query.state.len() != 43 {
        return Err(failure());
    }
    let selector = || {
        oidc_login::Entity::find_by_id(sessions::digest(&query.state))
            .filter(oidc_login::Column::BrowserHash.eq(sessions::digest(&browser)))
            .filter(oidc_login::Column::ExpiresAt.gt(database::now()))
    };
    let pending = selector().one(&state.db).await?.ok_or_else(failure)?;
    if pending.provider != sessions::provider(&state)? {
        return Err(failure());
    }
    let deleted = oidc_login::Entity::delete_many()
        .filter(oidc_login::Column::Id.eq(&pending.id))
        .filter(oidc_login::Column::BrowserHash.eq(&pending.browser_hash))
        .filter(oidc_login::Column::ExpiresAt.gt(database::now()))
        .exec(&state.db)
        .await?;
    if deleted.rows_affected != 1 {
        return Err(failure());
    }
    state.oidc.release(client_address(
        &config.trusted_proxies,
        identity.peer,
        &headers,
    ));
    if query.error.is_some() || query.iss.as_ref().is_some_and(|iss| iss != &config.issuer) {
        return Err(failure());
    }
    let code = AuthorizationCode::new(
        query
            .code
            .filter(|code| !code.is_empty() && code.len() <= 8192)
            .ok_or_else(failure)?,
    );
    let (mut client, transport) = client(&state, false).await?;
    let tokens = client
        .exchange_code(code.clone())
        .map_err(|_| failure())?
        .set_pkce_verifier(PkceCodeVerifier::new(pending.verifier))
        .request_async(&transport)
        .await
        .map_err(|_| failure())?;
    let token: ClaimsToken = tokens
        .id_token()
        .ok_or_else(failure)?
        .to_string()
        .parse()
        .map_err(|_| failure())?;
    if token.signing_key(&client.id_token_verifier()).is_err() {
        client = self::client(&state, true).await?.0;
    }
    let verifier = client
        .id_token_verifier()
        .set_issue_time_verifier_fn(|time| {
            if time.timestamp_millis() > database::now() + 60000 {
                Err("future issue time".into())
            } else {
                Ok(())
            }
        });
    let claims = token
        .claims(&verifier, &Nonce::new(pending.nonce))
        .map_err(|_| failure())?;
    if claims
        .authorized_party()
        .is_some_and(|azp| azp.as_str() != config.client_id)
        || (claims.audiences().len() > 1 && claims.authorized_party().is_none())
    {
        return Err(failure());
    }
    let alg = token.signing_alg().map_err(|_| failure())?;
    let key = token.signing_key(&verifier).map_err(|_| failure())?;
    if let Some(expected) = claims.access_token_hash() {
        let actual =
            AccessTokenHash::from_token(tokens.access_token(), alg, key).map_err(|_| failure())?;
        if actual != *expected {
            return Err(failure());
        }
    }
    if let Some(expected) = claims.code_hash() {
        let actual = AuthorizationCodeHash::from_code(&code, alg, key).map_err(|_| failure())?;
        if actual != *expected {
            return Err(failure());
        }
    }
    let values = serde_json::to_value(claims).map_err(|_| failure())?;
    if let Some(nbf) = values.get("nbf")
        && nbf
            .as_i64()
            .is_none_or(|nbf| nbf > database::now() / 1000 + 60)
    {
        return Err(failure());
    }
    let sub = claims.subject().as_str();
    if sub.is_empty() || sub.len() > 512 || sub.chars().any(char::is_control) {
        return Err(failure());
    }
    let name = claims
        .preferred_username()
        .map(|name| name.as_str())
        .or_else(|| {
            claims
                .name()
                .and_then(|name| name.get(None))
                .map(|name| name.as_str())
        })
        .filter(|name| !name.is_empty() && name.len() <= 256 && !name.chars().any(char::is_control))
        .unwrap_or(sub);
    let admin = values.get(&config.admin_claim).is_some_and(|value| {
        value.as_str() == Some(config.admin_value.as_str())
            || value.as_array().is_some_and(|values| {
                values
                    .iter()
                    .any(|value| value.as_str() == Some(config.admin_value.as_str()))
            })
    });
    let mut identity = Identity {
        sub: sub.into(),
        name: name.into(),
        admin,
        session_id: pending.previous_session_id,
        ..Default::default()
    };
    let cookie = sessions::create_until(
        &state,
        &mut identity,
        Some(claims.expiration().timestamp_millis()),
    )
    .await?;
    let mut response = Redirect::to("/").into_response();
    response.headers_mut().append(header::SET_COOKIE, cookie);
    response.headers_mut().append(
        header::SET_COOKIE,
        sessions::cookie(&state, cookie_name(&state), String::new(), 0)?,
    );
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outstanding_logins_are_capped_per_client_and_expire() {
        let limiter = OidcState::default();
        let client = "192.0.2.1".parse().ok();
        for _ in 0..LOGINS_PER_CLIENT {
            assert!(limiter.admit(client, 1000));
        }
        assert!(!limiter.admit(client, 1000));
        assert!(limiter.admit("192.0.2.2".parse().ok(), 1000));
        assert!(limiter.admit(None, 1000));
        assert!(limiter.admit(client, 1000 + LOGIN_SECONDS * 1000 + 1));
        let busy = "192.0.2.3".parse().ok();
        for _ in 0..LOGINS_PER_CLIENT {
            assert!(limiter.admit(busy, 2000));
        }
        assert!(!limiter.admit(busy, 2000));
        limiter.release(busy);
        assert!(limiter.admit(busy, 2000), "a finished login frees its slot");
    }

    #[test]
    fn forwarded_addresses_count_only_behind_trusted_proxies() {
        let proxy: std::net::IpAddr = "10.0.0.1".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.append(
            "x-forwarded-for",
            "203.0.113.9, 198.51.100.7".parse().unwrap(),
        );
        headers.append("x-forwarded-for", "10.0.0.1".parse().unwrap());
        let browser = "198.51.100.7".parse().ok();
        assert_eq!(client_address(&[proxy], Some(proxy), &headers), browser);
        let direct = "192.0.2.5".parse().ok();
        assert_eq!(client_address(&[proxy], direct, &headers), direct);
        assert_eq!(client_address(&[], Some(proxy), &headers), Some(proxy));
        assert_eq!(
            client_address(&[proxy], Some(proxy), &HeaderMap::new()),
            Some(proxy)
        );
        let mapped_proxy: std::net::IpAddr = "::ffff:10.0.0.1".parse().unwrap();
        assert_eq!(
            client_address(&[proxy], Some(mapped_proxy), &headers),
            browser
        );
        let mapped_direct: std::net::IpAddr = "::ffff:192.0.2.5".parse().unwrap();
        assert_eq!(
            client_address(&[proxy], Some(mapped_direct), &headers),
            direct
        );
    }
}
