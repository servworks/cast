use std::time::Duration;

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use hmac::{Hmac, Mac};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, Set,
    TransactionTrait,
    sea_query::{Expr, OnConflict},
};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use super::Kind;
use crate::{
    AppState, access,
    api::ApiError,
    database::{
        self,
        entities::{hook_delivery, repo, setting},
    },
    pipeline,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/hooks/github", post(github))
        .route("/api/v1/hooks/gitea", post(gitea))
}

async fn github(State(state): State<AppState>, request: Request) -> Result<Response, ApiError> {
    receive(&state, request, Kind::Github).await
}
async fn gitea(State(state): State<AppState>, request: Request) -> Result<Response, ApiError> {
    receive(&state, request, Kind::Gitea).await
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn signature(raw: &str, kind: Kind) -> Option<[u8; 32]> {
    let raw = match kind {
        Kind::Github => raw.strip_prefix("sha256=")?,
        Kind::Gitea => raw,
    };
    if raw.len() != 64 || !raw.is_ascii() {
        return None;
    }
    let mut bytes = [0; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&raw[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

#[derive(Deserialize)]
struct Repository {
    full_name: String,
    html_url: String,
}
#[derive(Deserialize)]
struct Push {
    repository: Repository,
    #[serde(rename = "ref")]
    reference: String,
    after: String,
    #[serde(default)]
    deleted: bool,
}

async fn receive(state: &AppState, request: Request, kind: Kind) -> Result<Response, ApiError> {
    let body_permit = state
        .hook_bodies
        .try_acquire()
        .map_err(|_| ApiError::TooManyRequests)?;
    let prefix = kind.as_str();
    let event = access::single(request.headers(), &format!("x-{prefix}-event"))
        .filter(|event| !event.is_empty() && event.len() <= 64)
        .ok_or_else(|| ApiError::BadRequest("missing or duplicate event header".into()))?
        .to_owned();
    let delivery = access::single(request.headers(), &format!("x-{prefix}-delivery"))
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 128
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        .ok_or_else(|| ApiError::BadRequest("invalid delivery ID".into()))?
        .to_owned();
    let signature_name = match kind {
        Kind::Github => "x-hub-signature-256",
        Kind::Gitea => "x-gitea-signature",
    };
    let signature = access::single(request.headers(), signature_name)
        .and_then(|raw| signature(raw, kind))
        .ok_or(ApiError::Unauthorized)?;
    if !access::single(request.headers(), "content-type").is_some_and(|value| {
        value
            .split(';')
            .next()
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
    }) {
        return Err(ApiError::BadRequest(
            "webhooks require application/json".into(),
        ));
    }
    let body = tokio::time::timeout(
        Duration::from_secs(3),
        to_bytes(request.into_body(), 1024 * 1024),
    )
    .await
    .map_err(|_| ApiError::BadRequest("webhook body timed out".into()))?
    .map_err(|_| ApiError::BadRequest("webhook body exceeds 1 MiB or could not be read".into()))?;
    drop(body_permit);
    let _permit = state
        .hook_limit
        .try_acquire()
        .map_err(|_| ApiError::TooManyRequests)?;
    let mut authenticated = None;
    for (name, instance) in &state.config.forges {
        if instance.kind != kind {
            continue;
        }
        let Some(path) = &instance.webhook_secret_file else {
            continue;
        };
        let secret = super::secret(path).await?;
        let mut mac = Hmac::<Sha256>::new_from_slice(&secret)
            .map_err(|error| ApiError::Internal(error.into()))?;
        mac.update(&body);
        if mac.verify_slice(&signature).is_ok() {
            if authenticated.is_some() {
                return Err(ApiError::BadRequest(
                    "webhook secret identifies multiple forge instances".into(),
                ));
            }
            authenticated = Some((name, instance));
        }
    }
    let (provider, instance) = authenticated.ok_or(ApiError::Unauthorized)?;
    if event != "push" {
        return Ok((StatusCode::ACCEPTED, Json(json!({"ignored": true}))).into_response());
    }
    let push: Push = serde_json::from_slice(&body)
        .map_err(|_| ApiError::BadRequest("invalid push payload".into()))?;
    let Some((owner, name)) = instance.repository(&push.repository.html_url) else {
        return Ok(ignored());
    };
    if !push
        .repository
        .full_name
        .eq_ignore_ascii_case(&format!("{owner}/{name}"))
    {
        return Err(ApiError::BadRequest(
            "inconsistent repository identity".into(),
        ));
    }
    let branch = if let Some(branch) = push.reference.strip_prefix("refs/heads/") {
        branch
    } else if push.reference.starts_with("refs/tags/") {
        &push.reference
    } else {
        return Ok(ignored());
    };
    if push.deleted || push.after.bytes().all(|byte| byte == b'0') && !push.after.is_empty() {
        return Ok(ignored());
    }
    if branch.is_empty()
        || branch.len() > 512
        || branch.starts_with('-')
        || branch.chars().any(char::is_control)
    {
        return Err(ApiError::BadRequest("invalid branch".into()));
    }
    muros::git::validate_object_id(&push.after)
        .map_err(|_| ApiError::BadRequest("invalid push commit".into()))?;
    let repositories = repo::Entity::find()
        .filter(repo::Column::Forge.eq(prefix))
        .filter(repo::Column::Enabled.eq(true))
        .all(&state.db)
        .await?;
    let mut matches = repositories.into_iter().filter(|repo| {
        instance
            .repository(&repo.url)
            .is_some_and(|(o, n)| o.eq_ignore_ascii_case(&owner) && n.eq_ignore_ascii_case(&name))
    });
    let Some(repository) = matches.next() else {
        return Ok(ignored());
    };
    if matches.next().is_some() {
        return Err(ApiError::Conflict);
    }
    let patterns = pipeline::branch_patterns(state, &repository).await?;
    if !branch.starts_with("refs/tags/")
        && branch != repository.default_branch
        && !patterns.iter().any(|pattern| pattern.matches(branch))
    {
        return Ok(ignored());
    }
    let id = digest(
        &serde_json::to_vec(&(provider, kind.as_str(), delivery))
            .map_err(|error| ApiError::Internal(error.into()))?,
    );
    let hash = digest(&body);
    let now = database::now();
    let tx = state.db.begin().await?;
    setting::Entity::insert(setting::ActiveModel {
        id: Set("forge-hook-admission".into()),
        value: Set("locked".into()),
    })
    .on_conflict(
        OnConflict::column(setting::Column::Id)
            .do_nothing()
            .to_owned(),
    )
    .do_nothing()
    .exec(&tx)
    .await?;
    setting::Entity::update_many()
        .col_expr(setting::Column::Value, Expr::value("locked"))
        .filter(setting::Column::Id.eq("forge-hook-admission"))
        .exec(&tx)
        .await?;
    hook_delivery::Entity::delete_many()
        .filter(hook_delivery::Column::Status.ne("pending"))
        .filter(hook_delivery::Column::ReceivedAt.lt(now - 7 * 86400 * 1000))
        .exec(&tx)
        .await?;
    if let Some(previous) = hook_delivery::Entity::find_by_id(&id).one(&tx).await? {
        if previous.body_hash != hash {
            return Err(ApiError::Conflict);
        }
        return Ok((StatusCode::ACCEPTED, Json(json!({"duplicate": true}))).into_response());
    }
    if hook_delivery::Entity::find()
        .filter(hook_delivery::Column::Status.eq("pending"))
        .count(&tx)
        .await?
        >= 10000
        || hook_delivery::Entity::find().count(&tx).await? >= 100000
    {
        return Err(ApiError::TooManyRequests);
    }
    let inserted = hook_delivery::Entity::insert(hook_delivery::ActiveModel {
        id: Set(id.clone()),
        provider: Set(provider.clone()),
        body_hash: Set(hash.clone()),
        repo_id: Set(repository.id),
        repo_url: Set(repository.url),
        branch: Set(branch.into()),
        commit: Set(push.after),
        status: Set("pending".into()),
        attempts: Set(0),
        next_attempt_at: Set(now),
        received_at: Set(now),
        last_error: Set(None),
    })
    .on_conflict(
        OnConflict::column(hook_delivery::Column::Id)
            .do_nothing()
            .to_owned(),
    )
    .do_nothing()
    .exec(&tx)
    .await?;
    let duplicate = matches!(inserted, sea_orm::TryInsertResult::Conflicted);
    if duplicate
        && hook_delivery::Entity::find_by_id(&id)
            .one(&tx)
            .await?
            .is_none_or(|row| row.body_hash != hash)
    {
        return Err(ApiError::Conflict);
    }
    tx.commit().await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"queued": !duplicate, "duplicate": duplicate})),
    )
        .into_response())
}

fn ignored() -> Response {
    (StatusCode::ACCEPTED, Json(json!({"ignored": true}))).into_response()
}

pub async fn process_one(state: &AppState) -> Result<bool> {
    let Some(delivery) = hook_delivery::Entity::find()
        .filter(hook_delivery::Column::Status.eq("pending"))
        .filter(hook_delivery::Column::NextAttemptAt.lte(database::now()))
        .order_by_asc(hook_delivery::Column::NextAttemptAt)
        .order_by_asc(hook_delivery::Column::Id)
        .one(&state.db)
        .await?
    else {
        return Ok(false);
    };
    let result = dispatch(state, &delivery).await;
    let (status, error, next) = match result {
        Ok(accepted) => (if accepted { "processed" } else { "ignored" }, None, 0),
        Err(error) => {
            tracing::warn!(delivery = %delivery.id, %error, "webhook dispatch failed");
            (
                "pending",
                Some(format!("{error:#}").chars().take(512).collect()),
                database::now() + 1000 * (1_i64 << delivery.attempts.clamp(0, 8)),
            )
        }
    };
    hook_delivery::ActiveModel {
        id: Set(delivery.id),
        status: Set(status.into()),
        attempts: Set(delivery.attempts.saturating_add(1)),
        next_attempt_at: Set(next),
        last_error: Set(error),
        ..Default::default()
    }
    .update(&state.db)
    .await?;
    Ok(true)
}

async fn dispatch(state: &AppState, delivery: &hook_delivery::Model) -> Result<bool> {
    let Some(instance) = state.config.forges.get(&delivery.provider) else {
        return Ok(false);
    };
    let _source = state.source_locks.lock(&delivery.repo_id).await?;
    let Some(repository) = repo::Entity::find_by_id(&delivery.repo_id)
        .one(&state.db)
        .await?
    else {
        return Ok(false);
    };
    if !repository.enabled
        || repository.url != delivery.repo_url
        || repository.forge != instance.kind.as_str()
        || instance.repository(&repository.url).is_none()
    {
        return Ok(false);
    }
    let patterns = pipeline::branch_patterns(state, &repository).await?;
    if !delivery.branch.starts_with("refs/tags/")
        && delivery.branch != repository.default_branch
        && !patterns
            .iter()
            .any(|pattern| pattern.matches(&delivery.branch))
    {
        return Ok(false);
    }
    let refs = pipeline::fetcher(&repository)?
        .references(&repository.url)
        .await
        .context("verifying webhook branch head")?;
    if let Some(tag) = delivery.branch.strip_prefix("refs/tags/") {
        if !refs.tags.contains_key(tag) {
            return Ok(false);
        }
    } else if refs.branches.get(&delivery.branch) != Some(&delivery.commit) {
        return Ok(false);
    }
    crate::rules::poll(state, &repository).await?;
    Ok(true)
}

pub async fn run_loop(state: AppState, mut stopped: watch::Receiver<bool>) {
    loop {
        tokio::select! {
            _ = stopped.changed() => break,
            result = process_one(&state) => { if let Err(error) = result { tracing::error!(%error, "processing forge delivery"); } }
        }
        tokio::select! { _ = stopped.changed() => break, _ = tokio::time::sleep(Duration::from_millis(250)) => {} }
    }
}
