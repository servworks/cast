//! HTTP CRUD, delivery log, test, and replay endpoints for outbound webhooks.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, PaginatorTrait, QueryFilter,
    QueryOrder, QuerySelect, Set,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::ApiError;
use crate::server::{
    AppState, access,
    access::Identity,
    database::{
        self,
        entities::{webhook, webhook_delivery},
    },
    token::Permission,
    webhooks,
};

/// Registers outbound webhook management and delivery routes.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/webhooks", get(list_webhooks).post(create_webhook))
        .route(
            "/api/v1/webhooks/{id}",
            get(get_webhook)
                .patch(update_webhook)
                .delete(delete_webhook),
        )
        .route("/api/v1/webhooks/{id}/deliveries", get(list_deliveries))
        .route(
            "/api/v1/webhooks/{id}/deliveries/{delivery_id}/replay",
            post(replay_delivery),
        )
        .route("/api/v1/webhooks/{id}/test", post(test_webhook))
}

fn parse_repo_scope(raw: &str) -> Result<(String, String), ApiError> {
    let (owner, name) = raw
        .rsplit_once('/')
        .ok_or_else(|| ApiError::BadRequest("repo must be OWNER/NAME".into()))?;
    crate::server::core::api::validate_repo_owner(owner)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    crate::server::core::api::validate_repo_component(name)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    Ok((owner.to_owned(), name.to_owned()))
}

async fn authorize_scope(
    state: &AppState,
    identity: &Identity,
    owner: Option<&str>,
    name: Option<&str>,
) -> Result<(), ApiError> {
    match (owner, name) {
        (Some(o), Some(n)) => {
            let scope = format!("{o}/{n}");
            access::require(identity, state, Some(&scope), Permission::Control).await?;
        }
        _ => {
            access::require(identity, state, None, Permission::Admin).await?;
        }
    }
    Ok(())
}

fn webhook_json(row: &webhook::Model) -> Value {
    let events: Vec<String> = serde_json::from_str(&row.events_json).unwrap_or_default();
    let repo = match (&row.repo_owner, &row.repo_name) {
        (Some(o), Some(n)) => Some(format!("{o}/{n}")),
        _ => None,
    };
    json!({
        "id": row.id,
        "repo": repo,
        "repo_owner": row.repo_owner,
        "repo_name": row.repo_name,
        "url": row.url,
        "format": row.format,
        "events": events,
        "has_secret": row.secret_ciphertext.is_some(),
        "enabled": row.enabled,
        "created_at": row.created_at,
        "updated_at": row.updated_at,
    })
}

fn delivery_json(row: &webhook_delivery::Model) -> Value {
    let payload: Value = serde_json::from_str(&row.payload_json).unwrap_or(Value::Null);
    json!({
        "id": row.id,
        "webhook_id": row.webhook_id,
        "event": row.event,
        "payload": payload,
        "status_code": row.status_code,
        "response_body": row.response_body,
        "attempts": row.attempts,
        "succeeded": row.succeeded,
        "error": row.error,
        "created_at": row.created_at,
        "delivered_at": row.delivered_at,
    })
}

#[derive(Default, Deserialize)]
struct ListWebhooksQuery {
    #[serde(default)]
    repo: Option<String>,
}

async fn list_webhooks(
    State(state): State<AppState>,
    identity: Identity,
    Query(query): Query<ListWebhooksQuery>,
) -> Result<Json<Value>, ApiError> {
    let mut select = webhook::Entity::find().order_by_asc(webhook::Column::CreatedAt);
    if let Some(raw_repo) = &query.repo {
        let (owner, name) = parse_repo_scope(raw_repo)?;
        authorize_scope(&state, &identity, Some(&owner), Some(&name)).await?;
        select = select
            .filter(webhook::Column::RepoOwner.eq(owner))
            .filter(webhook::Column::RepoName.eq(name));
    } else {
        authorize_scope(&state, &identity, None, None).await?;
    }
    let rows = select.all(&state.reader).await?;
    let items: Vec<Value> = rows.iter().map(webhook_json).collect();
    Ok(Json(json!({
        "total": items.len(),
        "items": items,
    })))
}

fn default_true() -> bool {
    true
}

fn default_format() -> String {
    "generic".into()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateWebhookRequest {
    #[serde(default)]
    repo: Option<String>,
    url: String,
    #[serde(default = "default_format")]
    format: String,
    events: Vec<String>,
    #[serde(default)]
    secret: Option<String>,
    #[serde(default = "default_true")]
    enabled: bool,
}

async fn create_webhook(
    State(state): State<AppState>,
    identity: Identity,
    Json(req): Json<CreateWebhookRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let (repo_owner, repo_name) = match &req.repo {
        Some(raw) => {
            let (o, n) = parse_repo_scope(raw)?;
            authorize_scope(&state, &identity, Some(&o), Some(&n)).await?;
            if database::find_repo(&state.reader, &o, &n).await?.is_none() {
                return Err(ApiError::NotFound);
            }
            (Some(o), Some(n))
        }
        None => {
            authorize_scope(&state, &identity, None, None).await?;
            (None, None)
        }
    };

    webhooks::validate_url(&req.url, state.config.webhooks.allow_private_urls)
        .map_err(|e| ApiError::BadRequest(format!("{e:#}")))?;
    webhooks::validate_format(&req.format).map_err(|e| ApiError::BadRequest(format!("{e:#}")))?;
    webhooks::validate_events(&req.events).map_err(|e| ApiError::BadRequest(format!("{e:#}")))?;

    let id = uuid::Uuid::new_v4().to_string();
    let secret_ciphertext = match req.secret.as_deref() {
        Some(secret) => Some(
            webhooks::encrypt_secret(&state, &id, secret)
                .await
                .map_err(|e| ApiError::BadRequest(format!("{e:#}")))?,
        ),
        None => None,
    };
    let now = database::now();
    let events_json =
        serde_json::to_string(&req.events).map_err(|e| ApiError::Internal(e.into()))?;
    let saved = webhook::ActiveModel {
        id: Set(id),
        repo_owner: Set(repo_owner),
        repo_name: Set(repo_name),
        url: Set(req.url),
        format: Set(req.format),
        events_json: Set(events_json),
        secret_ciphertext: Set(secret_ciphertext),
        enabled: Set(req.enabled),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&state.db)
    .await?;

    Ok((StatusCode::CREATED, Json(webhook_json(&saved))))
}

async fn load_authorized_webhook(
    state: &AppState,
    identity: &Identity,
    id: &str,
) -> Result<webhook::Model, ApiError> {
    let row = webhook::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)?;
    authorize_scope(
        state,
        identity,
        row.repo_owner.as_deref(),
        row.repo_name.as_deref(),
    )
    .await?;
    Ok(row)
}

async fn get_webhook(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let row = load_authorized_webhook(&state, &identity, &id).await?;
    Ok(Json(webhook_json(&row)))
}

fn double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateWebhookRequest {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    events: Option<Vec<String>>,
    #[serde(default, deserialize_with = "double_option")]
    secret: Option<Option<String>>,
    #[serde(default)]
    enabled: Option<bool>,
}

async fn update_webhook(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    Json(req): Json<UpdateWebhookRequest>,
) -> Result<Json<Value>, ApiError> {
    let existing = load_authorized_webhook(&state, &identity, &id).await?;
    let mut active = existing.into_active_model();
    if let Some(url) = req.url {
        webhooks::validate_url(&url, state.config.webhooks.allow_private_urls)
            .map_err(|e| ApiError::BadRequest(format!("{e:#}")))?;
        active.url = Set(url);
    }
    if let Some(format) = req.format {
        webhooks::validate_format(&format).map_err(|e| ApiError::BadRequest(format!("{e:#}")))?;
        active.format = Set(format);
    }
    if let Some(events) = req.events {
        webhooks::validate_events(&events).map_err(|e| ApiError::BadRequest(format!("{e:#}")))?;
        active.events_json =
            Set(serde_json::to_string(&events).map_err(|e| ApiError::Internal(e.into()))?);
    }
    if let Some(secret_opt) = req.secret {
        let encrypted = match secret_opt {
            Some(plain) => Some(
                webhooks::encrypt_secret(&state, &id, &plain)
                    .await
                    .map_err(|e| ApiError::BadRequest(format!("{e:#}")))?,
            ),
            None => None,
        };
        active.secret_ciphertext = Set(encrypted);
    }
    if let Some(enabled) = req.enabled {
        active.enabled = Set(enabled);
    }
    active.updated_at = Set(database::now());
    let updated = active.update(&state.db).await?;
    Ok(Json(webhook_json(&updated)))
}

async fn delete_webhook(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    load_authorized_webhook(&state, &identity, &id).await?;
    webhook::Entity::delete_by_id(id).exec(&state.db).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Default, Deserialize)]
struct DeliveriesQuery {
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
}

async fn list_deliveries(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    Query(query): Query<DeliveriesQuery>,
) -> Result<Json<Value>, ApiError> {
    load_authorized_webhook(&state, &identity, &id).await?;
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let offset = query.offset.unwrap_or(0);
    let select =
        webhook_delivery::Entity::find().filter(webhook_delivery::Column::WebhookId.eq(&id));
    let total = select.clone().count(&state.reader).await? as usize;
    let rows = select
        .order_by_desc(webhook_delivery::Column::CreatedAt)
        .order_by_desc(webhook_delivery::Column::Id)
        .offset(offset as u64)
        .limit(limit as u64)
        .all(&state.reader)
        .await?;
    let items: Vec<Value> = rows.iter().map(delivery_json).collect();
    let has_more = offset.saturating_add(items.len()) < total;
    Ok(Json(json!({
        "items": items,
        "total": total,
        "limit": limit,
        "offset": offset,
        "has_more": has_more,
    })))
}

async fn replay_delivery(
    State(state): State<AppState>,
    identity: Identity,
    Path((id, delivery_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let hook = load_authorized_webhook(&state, &identity, &id).await?;
    let original = webhook_delivery::Entity::find_by_id(&delivery_id)
        .one(&state.reader)
        .await?
        .ok_or(ApiError::NotFound)?;
    if original.webhook_id != hook.id {
        return Err(ApiError::NotFound);
    }
    let payload: Value = serde_json::from_str(&original.payload_json).unwrap_or_else(|_| json!({}));
    let replayed = webhooks::deliver_payload(&state, &hook, &original.event, &payload).await?;
    Ok(Json(delivery_json(&replayed)))
}

async fn test_webhook(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let hook = load_authorized_webhook(&state, &identity, &id).await?;
    let data = json!({
        "webhook_id": hook.id,
        "message": "test delivery from cast",
        "repo": match (&hook.repo_owner, &hook.repo_name) {
            (Some(o), Some(n)) => Some(format!("{o}/{n}")),
            _ => None,
        },
    });
    let payload = webhooks::format_payload(&hook.format, "webhook.test", &data);
    let delivery = webhooks::deliver_payload(&state, &hook, "webhook.test", &payload).await?;
    Ok(Json(delivery_json(&delivery)))
}
