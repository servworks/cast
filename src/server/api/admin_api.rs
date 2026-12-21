//! Admin-only HTTP endpoints for token management and retention garbage collection.

use std::{collections::BTreeMap, time::Duration};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, QueryOrder, Set,
    TransactionTrait, sea_query::Expr,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::ApiError;
use crate::server::{
    AppState, access,
    access::Identity,
    database::{self, entities::token},
    token::{Access, Permission, Permissions, TokenAlg},
};

const DEFAULT_TOKEN_VALIDITY_SECS: u64 = 30 * 86400;

/// Registers admin HTTP routes for tokens and garbage collection.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/tokens", get(list_tokens).post(create_token))
        .route("/api/v1/tokens/{jti}", get(get_token).delete(revoke_token))
        .route("/api/v1/tokens/{jti}/rotate", post(rotate_token))
        .route("/api/v1/gc", post(run_gc))
}

async fn require_admin(state: &AppState, identity: &Identity) -> Result<(), ApiError> {
    access::require(identity, state, None, Permission::Admin).await?;
    Ok(())
}

async fn list_tokens(
    State(state): State<AppState>,
    identity: Identity,
) -> Result<Json<Value>, ApiError> {
    require_admin(&state, &identity).await?;
    let rows = token::Entity::find()
        .order_by_asc(token::Column::Expiry)
        .order_by_asc(token::Column::Id)
        .all(&state.reader)
        .await?;
    let tokens: Vec<Value> = rows.into_iter().map(token_row_json).collect();
    Ok(Json(json!({
        "total": tokens.len(),
        "tokens": tokens,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateTokenRequest {
    subject: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    validity_secs: Option<u64>,
    #[serde(default)]
    validity: Option<String>,
    #[serde(default)]
    admin: bool,
    #[serde(default)]
    access: Option<Access>,
    #[serde(default)]
    read: Vec<String>,
    #[serde(default)]
    trigger: Vec<String>,
    #[serde(default)]
    control: Vec<String>,
    #[serde(default)]
    register: Vec<String>,
    #[serde(default)]
    exec: Vec<String>,
    #[serde(default)]
    allow_exec: bool,
    #[serde(default)]
    repo_admin: Vec<String>,
    #[serde(default)]
    alg: Option<String>,
    #[serde(default)]
    audiences: Option<Vec<String>>,
}

async fn create_token(
    State(state): State<AppState>,
    identity: Identity,
    Json(req): Json<CreateTokenRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    require_admin(&state, &identity).await?;
    let key = state
        .token_key
        .as_ref()
        .ok_or_else(|| ApiError::BadRequest("no token signing key configured on server".into()))?;

    let validity = if let Some(secs) = req.validity_secs {
        Duration::from_secs(secs)
    } else if let Some(raw) = &req.validity {
        humantime::parse_duration(raw)
            .map_err(|e| ApiError::BadRequest(format!("invalid validity duration: {e}")))?
    } else {
        Duration::from_secs(DEFAULT_TOKEN_VALIDITY_SECS)
    };
    if validity.is_zero() {
        return Err(ApiError::BadRequest("validity must be positive".into()));
    }

    let mut access = req.access.unwrap_or_default();
    if req.allow_exec {
        access.exec = true;
    }
    let mut repos: BTreeMap<String, Permissions> = access.repos;
    for pat in req.read {
        repos.entry(pat).or_default().read = true;
    }
    for pat in req.trigger {
        repos.entry(pat).or_default().trigger = true;
    }
    for pat in req.control {
        repos.entry(pat).or_default().control = true;
    }
    for pat in req.register {
        repos.entry(pat).or_default().register = true;
    }
    for pat in req.exec {
        repos.entry(pat).or_default().exec = true;
    }
    for pat in req.repo_admin {
        repos.entry(pat).or_default().admin = true;
    }
    let is_admin = req.admin || repos.get("*/*").is_some_and(|p| p.admin);
    access.repos = repos;

    let alg = req
        .alg
        .as_deref()
        .map(str::parse::<TokenAlg>)
        .transpose()
        .map_err(|e| ApiError::BadRequest(format!("invalid signing algorithm: {e:#}")))?;

    let token_name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(req.subject.as_str())
        .to_owned();
    let (encoded, claims, used_alg) = key
        .issue_with_options(
            req.subject.clone(),
            validity,
            is_admin,
            access,
            alg,
            req.audiences,
        )
        .map_err(|e| ApiError::BadRequest(format!("{e:#}")))?;

    let scopes = serde_json::to_value(&claims.access).map_err(|e| ApiError::Internal(e.into()))?;
    let expires_at = i64::try_from(claims.exp)
        .map_err(|_| ApiError::BadRequest("token expiry overflow".into()))?;
    let issued_by = format!("api:{}", identity.sub);
    let created_at = database::now();

    token::ActiveModel {
        id: Set(claims.jti.clone()),
        name: Set(token_name.clone()),
        subject: Set(claims.sub.clone()),
        scopes: Set(scopes.clone()),
        expiry: Set(expires_at),
        issued_by: Set(issued_by.clone()),
        revoked: Set(false),
        parent_jti: Set(None),
        admin: Set(Some(claims.admin)),
    }
    .insert(&state.db)
    .await?;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "token": encoded,
            "jti": claims.jti,
            "subject": claims.sub,
            "name": token_name,
            "alg": used_alg.as_str(),
            "admin": claims.admin,
            "scopes": scopes,
            "expires_at": claims.exp,
            "issued_by": issued_by,
            "created_at": created_at,
        })),
    ))
}

fn scopes_has_wildcard_admin(scopes: &Value) -> bool {
    serde_json::from_value::<Access>(scopes.clone())
        .ok()
        .is_some_and(|access| access.repos.get("*/*").is_some_and(|p| p.admin))
}

fn token_row_json(row: token::Model) -> Value {
    let admin = row
        .admin
        .unwrap_or_else(|| scopes_has_wildcard_admin(&row.scopes));
    json!({
        "jti": row.id,
        "subject": row.subject,
        "name": row.name,
        "admin": admin,
        "parent_jti": row.parent_jti,
        "scopes": row.scopes,
        "expires_at": row.expiry,
        "revoked": row.revoked,
        "issued_by": row.issued_by,
        "created_at": Value::Null,
    })
}

async fn get_token(
    State(state): State<AppState>,
    identity: Identity,
    Path(jti): Path<String>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&state, &identity).await?;
    let jti = jti.trim();
    if jti.is_empty() || jti.len() > 256 || jti.chars().any(char::is_control) {
        return Err(ApiError::BadRequest("invalid token jti".into()));
    }
    let row = token::Entity::find_by_id(jti)
        .one(&state.reader)
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(Json(token_row_json(row)))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RotateTokenRequest {
    #[serde(default)]
    validity_secs: Option<u64>,
    #[serde(default)]
    validity: Option<String>,
    #[serde(default)]
    alg: Option<String>,
    #[serde(default)]
    admin: Option<bool>,
}

async fn rotate_token(
    State(state): State<AppState>,
    identity: Identity,
    Path(jti): Path<String>,
    body: Bytes,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    require_admin(&state, &identity).await?;
    let key = state
        .token_key
        .as_ref()
        .ok_or_else(|| ApiError::BadRequest("no token signing key configured on server".into()))?;
    let jti = jti.trim().to_owned();
    if jti.is_empty() || jti.len() > 256 || jti.chars().any(char::is_control) {
        return Err(ApiError::BadRequest("invalid token jti".into()));
    }
    let trimmed: Vec<u8> = body
        .iter()
        .copied()
        .skip_while(|b| b.is_ascii_whitespace())
        .collect();
    let req: RotateTokenRequest = if trimmed.is_empty() || trimmed == b"null" {
        RotateTokenRequest::default()
    } else {
        serde_json::from_slice(&trimmed)
            .map_err(|e| ApiError::BadRequest(format!("invalid rotate body: {e}")))?
    };

    let tx = state.db.begin().await?;
    let existing = token::Entity::find_by_id(&jti)
        .one(&tx)
        .await?
        .ok_or(ApiError::NotFound)?;
    if existing.revoked || access::is_jti_revoked_chain(&tx, &jti).await? {
        return Err(ApiError::Conflict);
    }

    let now_secs = oath::token::unix_now();
    let validity = if let Some(secs) = req.validity_secs {
        Duration::from_secs(secs)
    } else if let Some(raw) = &req.validity {
        humantime::parse_duration(raw)
            .map_err(|e| ApiError::BadRequest(format!("invalid validity duration: {e}")))?
    } else if existing.expiry > now_secs as i64 {
        Duration::from_secs((existing.expiry as u64).saturating_sub(now_secs))
    } else {
        Duration::from_secs(DEFAULT_TOKEN_VALIDITY_SECS)
    };
    if validity.is_zero() {
        return Err(ApiError::BadRequest("validity must be positive".into()));
    }

    let access: Access = serde_json::from_value(existing.scopes.clone()).unwrap_or_default();
    let is_admin = match (req.admin, existing.admin) {
        (Some(explicit), _) => explicit,
        (None, Some(known)) => known || access.repos.get("*/*").is_some_and(|p| p.admin),
        (None, None) => {
            if access.repos.get("*/*").is_some_and(|p| p.admin) {
                true
            } else if access.repos.is_empty() && !access.exec {
                return Err(ApiError::ConflictMessage(
                    "legacy token admin status is unknown; pass explicit admin flag to rotate"
                        .into(),
                ));
            } else {
                false
            }
        }
    };
    let alg = req
        .alg
        .as_deref()
        .map(str::parse::<TokenAlg>)
        .transpose()
        .map_err(|e| ApiError::BadRequest(format!("invalid signing algorithm: {e:#}")))?;

    let subject = existing.subject.clone();
    let token_name = existing.name.clone();
    let parent_jti = existing.parent_jti.clone();
    let (encoded, claims, used_alg) = key
        .issue_with_options(subject.clone(), validity, is_admin, access, alg, None)
        .map_err(|e| ApiError::BadRequest(format!("{e:#}")))?;

    let scopes = serde_json::to_value(&claims.access).map_err(|e| ApiError::Internal(e.into()))?;
    let expires_at = i64::try_from(claims.exp)
        .map_err(|_| ApiError::BadRequest("token expiry overflow".into()))?;
    let issued_by = format!("api:{}", identity.sub);
    let created_at = database::now();

    let updated = token::Entity::update_many()
        .col_expr(token::Column::Revoked, Expr::value(true))
        .filter(token::Column::Id.eq(&jti))
        .filter(token::Column::Revoked.eq(false))
        .exec(&tx)
        .await?;
    if updated.rows_affected != 1 {
        return Err(ApiError::Conflict);
    }

    token::ActiveModel {
        id: Set(claims.jti.clone()),
        name: Set(token_name.clone()),
        subject: Set(claims.sub.clone()),
        scopes: Set(scopes.clone()),
        expiry: Set(expires_at),
        issued_by: Set(issued_by.clone()),
        revoked: Set(false),
        parent_jti: Set(parent_jti.clone()),
        admin: Set(Some(claims.admin)),
    }
    .insert(&tx)
    .await?;
    tx.commit().await?;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "token": encoded,
            "jti": claims.jti,
            "replaced_jti": jti,
            "parent_jti": parent_jti,
            "subject": claims.sub,
            "name": token_name,
            "alg": used_alg.as_str(),
            "admin": claims.admin,
            "scopes": scopes,
            "expires_at": claims.exp,
            "issued_by": issued_by,
            "created_at": created_at,
        })),
    ))
}

async fn revoke_token(
    State(state): State<AppState>,
    identity: Identity,
    Path(jti): Path<String>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&state, &identity).await?;
    let jti = jti.trim().to_owned();
    if jti.is_empty() || jti.len() > 256 || jti.chars().any(char::is_control) {
        return Err(ApiError::BadRequest("invalid token jti".into()));
    }
    if let Some(existing) = token::Entity::find_by_id(&jti).one(&state.db).await? {
        let mut active = existing.into_active_model();
        active.revoked = Set(true);
        active.update(&state.db).await?;
    } else {
        token::ActiveModel {
            id: Set(jti.clone()),
            name: Set("revoked-external".into()),
            subject: Set("external".into()),
            scopes: Set(json!({})),
            expiry: Set(0),
            issued_by: Set(format!("api:{}", identity.sub)),
            revoked: Set(true),
            parent_jti: Set(None),
            admin: Set(Some(false)),
        }
        .insert(&state.db)
        .await?;
    }
    Ok(Json(json!({
        "jti": jti,
        "revoked": true,
    })))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct GcRequest {
    #[serde(default)]
    dry_run: bool,
}

async fn run_gc(
    State(state): State<AppState>,
    identity: Identity,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    require_admin(&state, &identity).await?;
    let trimmed: Vec<u8> = body
        .iter()
        .copied()
        .skip_while(|b| b.is_ascii_whitespace())
        .collect();
    let req: GcRequest = if trimmed.is_empty() || trimmed == b"null" {
        GcRequest::default()
    } else {
        serde_json::from_slice(&trimmed)
            .map_err(|e| ApiError::BadRequest(format!("invalid gc body: {e}")))?
    };
    let report = crate::server::retention::collect(&state, req.dry_run).await?;
    Ok(Json(json!({
        "dry_run": req.dry_run,
        "runs": report.runs,
        "logs": report.logs,
        "directories": report.directories,
        "feed": report.feed,
        "artifacts": report.artifacts,
    })))
}
