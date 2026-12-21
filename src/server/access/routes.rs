use std::{
    collections::BTreeMap,
    net::SocketAddr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    Form, Json, Router,
    body::Bytes,
    extract::{ConnectInfo, Path, Query, State},
    http::{Extensions, HeaderMap, HeaderValue, StatusCode, header},
    middleware,
    response::{IntoResponse, Redirect, Response},
    routing::{delete, get, post},
};
use oath::token::{
    REVOCATION_SIGNATURE_HEADER, RevocationWebhookPayload, TokenExchangeResponse, unix_now,
    verify_revocation_webhook,
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder, Set, sea_query::OnConflict,
};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use super::{Identity, oidc, sessions};
use crate::server::{
    AppState,
    api::ApiError,
    database::{
        self,
        entities::{ssh_key, token},
    },
    token::{Access, Permission, Permissions},
};

const LOGIN_TOKEN_VALIDITY: Duration = Duration::from_secs(30 * 86400);
const SSH_LOGIN_TOKEN_VALIDITY: Duration = Duration::from_secs(24 * 3600);
const MAX_SSH_KEYS_PER_SUBJECT: u64 = 32;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/auth/me", get(me))
        .route("/auth/login", get(login))
        .route("/auth/callback", get(oidc::callback))
        .route("/auth/logout", post(logout))
        .route("/api/v1/auth/whoami", get(whoami))
        .route("/api/v1/auth/cli-login", get(cli_login))
        .route("/api/v1/auth/cli-exchange", post(cli_exchange))
        .route(
            "/api/v1/auth/ssh-keys",
            get(list_ssh_keys).post(add_ssh_key),
        )
        .route("/api/v1/auth/ssh-keys/{id}", delete(delete_ssh_key))
        .route("/api/v1/auth/ssh/challenge", post(ssh_challenge))
        .route("/api/v1/auth/ssh/verify", post(ssh_verify))
        .route("/api/v1/internal/revocations", post(receive_revocation))
        .layer(middleware::map_response(private_response))
}

async fn private_response(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

async fn me(State(state): State<AppState>, mut identity: Identity) -> Result<Response, ApiError> {
    let cookie =
        if identity.signed_in() && identity.claims.is_none() && identity.session_id.is_none() {
            Some(sessions::create(&state, &mut identity).await?)
        } else {
            None
        };
    let mut response = Json(json!({"subject": identity.sub, "name": identity.name,
        "admin": identity.admin, "csrf": identity.csrf}))
    .into_response();
    if let Some(cookie) = cookie {
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    Ok(response)
}

async fn login(
    State(state): State<AppState>,
    mut identity: Identity,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if identity.claims.is_some() {
        return Err(ApiError::Unauthorized);
    }
    if state.config.auth.oidc.is_some() {
        return oidc::login(&state, identity, &headers).await;
    }
    if state.config.auth.proxy.is_none() {
        return Err(ApiError::NotFound);
    }
    let response = if identity.signed_in() {
        let cookie = sessions::create(&state, &mut identity).await?;
        let mut response = Redirect::to("/").into_response();
        response.headers_mut().insert(header::SET_COOKIE, cookie);
        response
    } else {
        Redirect::to("/oauth2/start?rd=%2Fauth%2Flogin").into_response()
    };
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Logout {
    csrf: String,
}

async fn logout(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Form(input): Form<Logout>,
) -> Result<Response, ApiError> {
    if !identity.signed_in() || identity.claims.is_some() {
        return Err(ApiError::Unauthorized);
    }
    sessions::check_csrf(&identity, &headers, &state, &input.csrf)?;
    let cookie = sessions::remove(&state, &identity).await?;
    let target = if state.config.auth.proxy.is_some() {
        "/oauth2/sign_out"
    } else {
        "/"
    };
    let mut response = Redirect::to(target).into_response();
    response.headers_mut().insert(header::SET_COOKIE, cookie);
    Ok(response)
}

async fn whoami(identity: Identity) -> Result<Json<Value>, ApiError> {
    if !identity.signed_in() {
        return Err(ApiError::Unauthorized);
    }
    Ok(Json(json!({
        "sub": identity.sub,
        "admin": identity.admin,
        "auth_method": identity.auth_method,
        "service": "cast",
        "jti": identity.claims.as_ref().map(|c| c.jti.as_str()),
        "exp": identity.claims.as_ref().map(|c| c.exp),
        "groups": identity.groups,
    })))
}

#[derive(Deserialize)]
struct CliLoginQuery {
    callback: String,
    state: String,
}

fn validate_loopback_callback(raw: &str) -> Result<Url, ApiError> {
    let url = oath::flows::validate_loopback_callback(raw)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    if url.port() == Some(0) || url.query().is_some() || url.fragment().is_some() {
        return Err(ApiError::BadRequest(
            "callback must not use port 0, query parameters, or fragments".into(),
        ));
    }
    Ok(url)
}

fn caller_scope(identity: &Identity) -> (bool, Access) {
    match &identity.claims {
        Some(claims) => (claims.is_server_admin(), claims.access.clone()),
        None => {
            if identity.admin {
                (true, Access::default())
            } else {
                (
                    false,
                    Access {
                        repos: BTreeMap::from([(
                            "*/*".into(),
                            Permissions {
                                read: true,
                                ..Default::default()
                            },
                        )]),
                        exec: false,
                    },
                )
            }
        }
    }
}

async fn cli_login(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Query(query): Query<CliLoginQuery>,
) -> Result<Response, ApiError> {
    if headers.get_all("sec-fetch-site").iter().any(|value| {
        value
            .to_str()
            .is_ok_and(|s| s.eq_ignore_ascii_case("cross-site"))
    }) {
        return Err(ApiError::Forbidden);
    }
    if !identity.signed_in() {
        return Err(ApiError::Unauthorized);
    }
    let mut callback = validate_loopback_callback(&query.callback)?;
    oath::flows::validate_login_state(&query.state)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;

    let (admin, access) = caller_scope(&identity);
    let max_exp = identity.claims.as_ref().map(|claims| claims.exp);
    let parent_jti = identity
        .claims
        .as_ref()
        .filter(|claims| !claims.jti.is_empty())
        .map(|claims| claims.jti.clone());
    let code = state.auth_flows.mint_cli_code(
        identity.sub,
        admin,
        access,
        query.state.clone(),
        max_exp,
        parent_jti,
    )?;
    callback
        .query_pairs_mut()
        .append_pair("code", &code)
        .append_pair("state", &query.state);
    Ok((
        StatusCode::FOUND,
        [
            (header::LOCATION, callback.as_str()),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
    )
        .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CliExchangeRequest {
    code: String,
    state: String,
}

#[allow(clippy::too_many_arguments)]
async fn mint_login_token(
    state: &AppState,
    sub: String,
    admin: bool,
    access: Access,
    issued_by: &str,
    default_ttl: Duration,
    max_exp: Option<u64>,
    parent_jti: Option<String>,
) -> Result<Json<TokenExchangeResponse>, ApiError> {
    let key = state
        .token_key
        .as_ref()
        .ok_or_else(|| ApiError::Internal(anyhow::anyhow!("no token signing key configured")))?;
    let validity = match max_exp {
        Some(cap) => {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|error| ApiError::Internal(error.into()))?
                .as_secs();
            let capped = now
                .saturating_add(default_ttl.as_secs())
                .min(cap)
                .saturating_sub(now);
            if capped == 0 {
                return Err(ApiError::Unauthorized);
            }
            Duration::from_secs(capped)
        }
        None => default_ttl,
    };
    let (encoded, claims, alg) = key
        .issue_with_options(sub.clone(), validity, admin, access, None, None)
        .map_err(ApiError::Internal)?;
    let expiry = i64::try_from(claims.exp)
        .map_err(|error| ApiError::Internal(anyhow::anyhow!("expiry overflow: {error}")))?;
    let scopes =
        serde_json::to_value(&claims.access).map_err(|error| ApiError::Internal(error.into()))?;
    token::ActiveModel {
        id: Set(claims.jti.clone()),
        name: Set(issued_by.to_owned()),
        subject: Set(sub.clone()),
        scopes: Set(scopes),
        expiry: Set(expiry),
        issued_by: Set(issued_by.to_owned()),
        revoked: Set(false),
        parent_jti: Set(parent_jti),
        admin: Set(Some(claims.admin)),
    }
    .insert(&state.db)
    .await?;
    Ok(Json(TokenExchangeResponse {
        token: encoded,
        jti: claims.jti,
        sub,
        alg: alg.as_str().to_owned(),
        expires_at: claims.exp,
    }))
}

async fn cli_exchange(
    State(state): State<AppState>,
    Json(input): Json<CliExchangeRequest>,
) -> Result<Json<TokenExchangeResponse>, ApiError> {
    let entry = state
        .auth_flows
        .consume_cli_code(&input.code, &input.state)?;
    if let Some(ref parent_jti) = entry.scope.parent_jti
        && super::is_jti_revoked_chain(&state.db, parent_jti).await?
    {
        return Err(ApiError::Unauthorized);
    }
    mint_login_token(
        &state,
        entry.sub,
        entry.scope.admin,
        entry.scope.access,
        "cli-login",
        LOGIN_TOKEN_VALIDITY,
        entry.scope.max_exp,
        entry.scope.parent_jti,
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddSshKeyRequest {
    name: String,
    public_key: String,
    #[serde(default)]
    admin: Option<bool>,
    #[serde(default, alias = "claims")]
    permissions: Option<Access>,
    #[serde(default)]
    ttl_secs: Option<u64>,
    #[serde(default)]
    expires_at: Option<i64>,
}

fn permission_subset(requested: &Permissions, granted: &Permissions) -> bool {
    let ok_admin = !requested.admin || granted.admin;
    let ok_control = !requested.control || granted.control || granted.admin;
    let ok_register = !requested.register || granted.register || granted.admin;
    let ok_trigger = !requested.trigger || granted.trigger || granted.control || granted.admin;
    let ok_exec = !requested.exec || granted.exec || granted.admin;
    let ok_read = !requested.read || granted.read || granted.control || granted.admin;
    ok_admin && ok_control && ok_register && ok_trigger && ok_exec && ok_read
}

fn access_within_caller(requested: &Access, caller_admin: bool, caller: &Access) -> bool {
    if caller_admin {
        return true;
    }
    if requested.exec && !caller.exec {
        return false;
    }
    requested.repos.iter().all(|(req_pat, req_perm)| {
        let mut merged = Permissions::default();
        for (pat, granted) in &caller.repos {
            let covers = pat == req_pat
                || (pat == "*/*"
                    && !req_pat.contains("**")
                    && req_pat.split_once('/').is_some_and(|(a, b)| {
                        !a.is_empty()
                            && !b.is_empty()
                            && !b.contains('/')
                            && !a.contains("**")
                            && !b.contains("**")
                            && glob::Pattern::new(a).is_ok()
                            && glob::Pattern::new(b).is_ok()
                    }))
                || oath::claims::pattern_covered_by(pat, req_pat, true);
            if covers {
                merged.merge_or(granted);
            }
        }
        permission_subset(req_perm, &merged)
    })
}

async fn add_ssh_key(
    State(state): State<AppState>,
    identity: Identity,
    Json(input): Json<AddSshKeyRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    if !identity.signed_in() {
        return Err(ApiError::Unauthorized);
    }
    let name = input.name.trim();
    if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
        return Err(ApiError::BadRequest("invalid SSH key name".into()));
    }
    let existing = ssh_key::Entity::find()
        .filter(ssh_key::Column::Subject.eq(&identity.sub))
        .count(&state.db)
        .await?;
    if existing >= MAX_SSH_KEYS_PER_SUBJECT {
        return Err(ApiError::BadRequest(format!(
            "at most {MAX_SSH_KEYS_PER_SUBJECT} SSH keys may be registered per subject"
        )));
    }
    let validated = oath::flows::parse_and_validate_ssh_pubkey(&input.public_key)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let canonical_pk = validated.public_key;
    let fingerprint = validated.fingerprint;

    let (caller_admin, caller_access) = caller_scope(&identity);
    let (key_admin, key_access) = match (input.admin, input.permissions) {
        (None, None) => (caller_admin, caller_access),
        (req_admin, req_access) => {
            let req_admin = req_admin.unwrap_or(false);
            if req_admin && !caller_admin {
                return Err(ApiError::Forbidden);
            }
            let req_access = req_access.unwrap_or_default();
            for pattern in req_access.repos.keys() {
                glob::Pattern::new(pattern)
                    .map_err(|_| ApiError::BadRequest("invalid repository pattern".into()))?;
            }
            if !access_within_caller(&req_access, caller_admin, &caller_access) {
                return Err(ApiError::Forbidden);
            }
            (req_admin, req_access)
        }
    };

    let now_secs = unix_now();
    let requested_exp: Option<i64> = if let Some(ttl) = input.ttl_secs {
        if ttl == 0 {
            return Err(ApiError::BadRequest("ttl_secs must be positive".into()));
        }
        Some(
            i64::try_from(now_secs.saturating_add(ttl))
                .map_err(|_| ApiError::BadRequest("expiry overflow".into()))?,
        )
    } else if let Some(exp) = input.expires_at {
        if exp <= now_secs as i64 {
            return Err(ApiError::BadRequest(
                "expires_at must be in the future".into(),
            ));
        }
        Some(exp)
    } else {
        None
    };

    let (parent_jti, expires_at) = match &identity.claims {
        Some(claims) => {
            let parent = (!claims.jti.is_empty()).then(|| claims.jti.clone());
            let caller_exp = i64::try_from(claims.exp)
                .map_err(|_| ApiError::BadRequest("caller expiry overflow".into()))?;
            let capped = match requested_exp {
                Some(req) => Some(req.min(caller_exp)),
                None => Some(caller_exp),
            };
            (parent, capped)
        }
        None => (None, requested_exp),
    };

    let id = uuid::Uuid::new_v4().to_string();
    let permissions_json =
        serde_json::to_string(&key_access).map_err(|error| ApiError::Internal(error.into()))?;
    ssh_key::ActiveModel {
        id: Set(id.clone()),
        subject: Set(identity.sub.clone()),
        name: Set(name.to_owned()),
        public_key: Set(canonical_pk),
        fingerprint: Set(fingerprint.clone()),
        permissions_json: Set(permissions_json),
        admin: Set(key_admin),
        created_at: Set(database::now()),
        parent_jti: Set(parent_jti.clone()),
        expires_at: Set(expires_at),
    }
    .insert(&state.db)
    .await?;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": id,
            "name": name,
            "fingerprint": fingerprint,
            "subject": identity.sub,
            "admin": key_admin,
            "parent_jti": parent_jti,
            "expires_at": expires_at,
        })),
    ))
}

#[derive(Default, Deserialize)]
struct ListSshKeysQuery {
    subject: Option<String>,
}

async fn list_ssh_keys(
    State(state): State<AppState>,
    identity: Identity,
    Query(query): Query<ListSshKeysQuery>,
) -> Result<Json<Value>, ApiError> {
    if !identity.signed_in() {
        return Err(ApiError::Unauthorized);
    }
    let is_admin = identity.allows(None, Permission::Admin);
    let mut select = ssh_key::Entity::find().order_by_asc(ssh_key::Column::CreatedAt);
    if is_admin {
        if let Some(subject) = query.subject {
            select = select.filter(ssh_key::Column::Subject.eq(subject));
        }
    } else {
        if query
            .subject
            .as_deref()
            .is_some_and(|subject| subject != identity.sub)
        {
            return Err(ApiError::Forbidden);
        }
        select = select.filter(ssh_key::Column::Subject.eq(&identity.sub));
    }
    let rows = select.all(&state.reader).await?;
    let ssh_keys: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            json!({
                "id": row.id,
                "subject": row.subject,
                "name": row.name,
                "public_key": row.public_key,
                "fingerprint": row.fingerprint,
                "admin": row.admin,
                "parent_jti": row.parent_jti,
                "expires_at": row.expires_at,
                "created_at": row.created_at,
            })
        })
        .collect();
    Ok(Json(json!({ "ssh_keys": ssh_keys })))
}

async fn delete_ssh_key(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    if !identity.signed_in() {
        return Err(ApiError::Unauthorized);
    }
    let row = ssh_key::Entity::find_by_id(&id)
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)?;
    if !identity.allows(None, Permission::Admin) {
        if row.subject != identity.sub {
            return Err(ApiError::Forbidden);
        }
        let stored_access: Access = serde_json::from_str(&row.permissions_json)
            .map_err(|error| ApiError::Internal(error.into()))?;
        let (caller_admin, caller_access) = caller_scope(&identity);
        if (row.admin && !caller_admin)
            || !access_within_caller(&stored_access, caller_admin, &caller_access)
        {
            return Err(ApiError::Forbidden);
        }
    }
    ssh_key::Entity::delete_by_id(id).exec(&state.db).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SshChallengeRequest {
    #[serde(default)]
    username: Option<String>,
}

async fn ssh_challenge(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    body: Option<Json<SshChallengeRequest>>,
) -> Result<Json<Value>, ApiError> {
    let peer = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip());
    let client = oidc::resolve_client_ip(
        |ip| {
            state
                .proxy_auth
                .as_ref()
                .is_some_and(|proxy| proxy.trusted_nets.iter().any(|cidr| cidr.contains(&ip)))
                || state.config.auth.oidc.as_ref().is_some_and(|oidc| {
                    oidc.trusted_proxies
                        .iter()
                        .any(|trusted| crate::server::config::normalize_ip(*trusted) == ip)
                })
        },
        peer,
        &headers,
    );
    state.auth_flows.admit_ssh_challenge(client)?;
    let username = body.and_then(|Json(req)| req.username);
    if let Some(ref user) = username
        && (user.is_empty() || user.len() > 256 || user.chars().any(char::is_control))
    {
        return Err(ApiError::BadRequest("invalid username".into()));
    }
    let (challenge_id, challenge, namespace) = state.auth_flows.mint_ssh_challenge(username)?;
    Ok(Json(json!({
        "challenge_id": challenge_id,
        "challenge": challenge,
        "namespace": namespace,
        "expires_in": oath::flows::FLOW_TTL.as_secs(),
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SshVerifyRequest {
    challenge_id: String,
    public_key: String,
    signature: String,
}

async fn ssh_verify(
    State(state): State<AppState>,
    Json(input): Json<SshVerifyRequest>,
) -> Result<Json<TokenExchangeResponse>, ApiError> {
    let entry = state
        .auth_flows
        .consume_ssh_challenge(&input.challenge_id)?;
    let fingerprint = oath::flows::verify_ssh_signature(
        &input.public_key,
        &entry.namespace,
        &entry.challenge,
        &input.signature,
    )
    .map_err(|_| ApiError::Unauthorized)?;
    let row = ssh_key::Entity::find()
        .filter(ssh_key::Column::Fingerprint.eq(&fingerprint))
        .one(&state.db)
        .await?
        .ok_or(ApiError::Unauthorized)?;
    if let Some(expected_user) = entry.username
        && expected_user != row.subject
    {
        return Err(ApiError::Unauthorized);
    }
    let presented = oath::flows::parse_and_validate_ssh_pubkey(&input.public_key)
        .map_err(|_| ApiError::Unauthorized)?;
    let stored = oath::flows::parse_and_validate_ssh_pubkey(&row.public_key)
        .map_err(|_| ApiError::Unauthorized)?;
    if !presented
        .public_key
        .split_whitespace()
        .take(2)
        .eq(stored.public_key.split_whitespace().take(2))
    {
        return Err(ApiError::Unauthorized);
    }
    if let Some(exp) = row.expires_at
        && (exp <= 0 || unix_now() >= exp as u64)
    {
        return Err(ApiError::Unauthorized);
    }
    if let Some(ref parent_jti) = row.parent_jti {
        if super::is_jti_revoked_chain(&state.db, parent_jti).await? {
            return Err(ApiError::Unauthorized);
        }
        if let Some(parent) = token::Entity::find_by_id(parent_jti).one(&state.db).await?
            && parent.expiry > 0
            && unix_now() >= parent.expiry as u64
        {
            return Err(ApiError::Unauthorized);
        }
    }
    let access: Access = serde_json::from_str(&row.permissions_json)
        .map_err(|error| ApiError::Internal(error.into()))?;
    let max_exp = row.expires_at.and_then(|e| u64::try_from(e).ok());
    mint_login_token(
        &state,
        row.subject,
        row.admin,
        access,
        "ssh-login",
        SSH_LOGIN_TOKEN_VALIDITY,
        max_exp,
        row.parent_jti,
    )
    .await
}

/// Inserts or marks a JTI as revoked in `cast`'s token ledger.
pub async fn upsert_revocation_tombstone(
    db: &DatabaseConnection,
    jti: &str,
    subject: Option<&str>,
    expires_at: Option<i64>,
) -> anyhow::Result<()> {
    let jti = jti.trim();
    anyhow::ensure!(
        !jti.is_empty() && jti.len() <= 256 && !jti.chars().any(char::is_control),
        "invalid revocation jti"
    );
    let subject = subject
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control))
        .unwrap_or("external");
    token::Entity::insert(token::ActiveModel {
        id: Set(jti.to_owned()),
        name: Set("revoked-external".into()),
        subject: Set(subject.to_owned()),
        scopes: Set(json!({})),
        expiry: Set(expires_at.unwrap_or(0)),
        issued_by: Set("revocation".into()),
        revoked: Set(true),
        parent_jti: Set(None),
        admin: Set(Some(false)),
    })
    .on_conflict(
        OnConflict::column(token::Column::Id)
            .update_column(token::Column::Revoked)
            .to_owned(),
    )
    .exec(db)
    .await?;
    Ok(())
}

async fn receive_revocation(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let mut authorized = false;
    let effective = state.config.effective_token();
    if let Some(secret_path) = effective.revocation_webhook_secret_file.as_deref()
        && let Some(sig) = super::single(&headers, REVOCATION_SIGNATURE_HEADER)
    {
        let secret = oath::config::load_secret_file(secret_path, "revocation-webhook-secret-file")
            .map_err(ApiError::Internal)?;
        if verify_revocation_webhook(secret.as_bytes(), &body, sig) {
            authorized = true;
        }
    }
    if !authorized {
        let peer = extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(addr)| *addr);
        let identity = super::authenticate(&state, &headers, peer).await?;
        if !identity.signed_in() || identity.auth_method != "jwt" {
            return Err(ApiError::Unauthorized);
        }
        if !identity.allows(None, Permission::Admin) {
            return Err(ApiError::Forbidden);
        }
    }
    let payload: RevocationWebhookPayload = serde_json::from_slice(&body)
        .map_err(|e| ApiError::BadRequest(format!("invalid revocation payload: {e}")))?;
    let jti = payload.jti.trim();
    if jti.is_empty() || jti.len() > 256 || jti.chars().any(char::is_control) {
        return Err(ApiError::BadRequest("invalid revocation jti".into()));
    }
    if payload.revoked {
        upsert_revocation_tombstone(
            &state.db,
            jti,
            payload.subject.as_deref(),
            payload.expires_at,
        )
        .await
        .map_err(ApiError::Internal)?;
    }
    Ok(Json(json!({ "revoked": payload.revoked, "jti": jti })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_access(pat: &str) -> Access {
        Access {
            repos: BTreeMap::from([(
                pat.to_owned(),
                Permissions {
                    read: true,
                    ..Default::default()
                },
            )]),
            exec: false,
        }
    }

    #[test]
    fn access_within_caller_blocks_double_star_bypass() {
        assert!(!access_within_caller(
            &read_access("team/**"),
            false,
            &read_access("team/*"),
        ));
        assert!(!access_within_caller(
            &read_access("**"),
            false,
            &read_access("*"),
        ));
        assert!(!access_within_caller(
            &read_access("*/**"),
            false,
            &read_access("*/*"),
        ));
        assert!(!access_within_caller(
            &read_access("**/secret"),
            false,
            &read_access("*/*"),
        ));
        assert!(!access_within_caller(
            &read_access("team/a/b"),
            false,
            &read_access("*/*"),
        ));
        assert!(!access_within_caller(
            &read_access("*[!/]*"),
            false,
            &read_access("*/*"),
        ));
        assert!(!access_within_caller(
            &read_access("a[!/]b"),
            false,
            &read_access("*/*"),
        ));
        assert!(access_within_caller(
            &read_access("team/app"),
            false,
            &read_access("*/*"),
        ));
        assert!(access_within_caller(
            &read_access("team/*"),
            false,
            &read_access("*/*"),
        ));
        assert!(access_within_caller(
            &read_access("team/app"),
            false,
            &read_access("team/*"),
        ));
    }
}
