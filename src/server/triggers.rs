use std::time::Duration;

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, Set,
    TransactionTrait,
    sea_query::{Expr, OnConflict},
};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use crate::server::{
    AppState, access,
    access::Identity,
    api::ApiError,
    database::{
        self,
        entities::{repo, setting, trigger_delivery},
    },
    pipeline,
};

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/v1/repos/{owner}/{name}/triggers", post(trigger))
}

pub fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub fn ignored() -> Response {
    (StatusCode::ACCEPTED, Json(json!({"ignored": true}))).into_response()
}

pub fn valid_branch(branch: &str) -> bool {
    !branch.is_empty()
        && branch.len() <= 512
        && !branch.starts_with('-')
        && !branch.chars().any(char::is_control)
}

pub async fn wanted(state: &AppState, repository: &repo::Model, branch: &str) -> Result<bool> {
    let patterns = pipeline::branch_patterns(state, repository).await?;
    Ok(branch.starts_with("refs/tags/")
        || branch == repository.default_branch
        || patterns.iter().any(|pattern| pattern.matches(branch)))
}

pub struct Delivery<'a> {
    pub source: &'a str,
    pub id: String,
    pub body_hash: String,
    pub repository: repo::Model,
    pub branch: String,
    pub commit: String,
}

pub async fn admit(state: &AppState, delivery: Delivery<'_>) -> Result<Response, ApiError> {
    let now = database::now();
    let tx = state.db.begin().await?;
    setting::Entity::insert(setting::ActiveModel {
        id: Set("trigger-admission".into()),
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
        .filter(setting::Column::Id.eq("trigger-admission"))
        .exec(&tx)
        .await?;
    trigger_delivery::Entity::delete_many()
        .filter(trigger_delivery::Column::Status.ne("pending"))
        .filter(trigger_delivery::Column::ReceivedAt.lt(now - 7 * 86400 * 1000))
        .exec(&tx)
        .await?;
    let previous = trigger_delivery::Entity::find_by_id(&delivery.id)
        .one(&tx)
        .await?;
    if let Some(previous) = &previous {
        if previous.body_hash != delivery.body_hash {
            return Err(ApiError::Conflict);
        }
        if previous.status == "pending" {
            return Ok((StatusCode::ACCEPTED, Json(json!({"duplicate": true}))).into_response());
        }
    }
    if trigger_delivery::Entity::find()
        .filter(trigger_delivery::Column::Status.eq("pending"))
        .count(&tx)
        .await?
        >= 10000
        || (previous.is_none() && trigger_delivery::Entity::find().count(&tx).await? >= 100000)
    {
        return Err(ApiError::TooManyRequests);
    }
    if previous.is_some() {
        trigger_delivery::Entity::update_many()
            .col_expr(trigger_delivery::Column::Status, Expr::value("pending"))
            .col_expr(trigger_delivery::Column::Attempts, Expr::value(0))
            .col_expr(trigger_delivery::Column::NextAttemptAt, Expr::value(now))
            .col_expr(trigger_delivery::Column::ReceivedAt, Expr::value(now))
            .col_expr(
                trigger_delivery::Column::LastError,
                Expr::value(Option::<String>::None),
            )
            .filter(trigger_delivery::Column::Id.eq(&delivery.id))
            .filter(trigger_delivery::Column::Status.ne("pending"))
            .exec(&tx)
            .await?;
        tx.commit().await?;
        return Ok((
            StatusCode::ACCEPTED,
            Json(json!({"queued": true, "duplicate": false})),
        )
            .into_response());
    }
    let repo_owner = delivery.repository.owner.clone();
    let repo_name = delivery.repository.name.clone();
    let inserted = trigger_delivery::Entity::insert(trigger_delivery::ActiveModel {
        id: Set(delivery.id.clone()),
        provider: Set(delivery.source.into()),
        body_hash: Set(delivery.body_hash.clone()),
        repo_id: Set(delivery.repository.id),
        repo_url: Set(delivery.repository.url),
        branch: Set(delivery.branch),
        commit: Set(delivery.commit),
        status: Set("pending".into()),
        attempts: Set(0),
        next_attempt_at: Set(now),
        received_at: Set(now),
        last_error: Set(None),
    })
    .on_conflict(
        OnConflict::column(trigger_delivery::Column::Id)
            .do_nothing()
            .to_owned(),
    )
    .do_nothing()
    .exec(&tx)
    .await?;
    let duplicate = matches!(inserted, sea_orm::TryInsertResult::Conflicted);
    if duplicate
        && trigger_delivery::Entity::find_by_id(&delivery.id)
            .one(&tx)
            .await?
            .is_none_or(|row| row.body_hash != delivery.body_hash)
    {
        return Err(ApiError::Conflict);
    }
    tx.commit().await?;
    let runs_url = format!(
        "{}/repos/{repo_owner}/{repo_name}/runs",
        state.config.api_endpoint.as_str().trim_end_matches('/'),
    );
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "queued": !duplicate,
            "duplicate": duplicate,
            "delivery_id": delivery.id,
            "runs_url": runs_url,
        })),
    )
        .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Trigger {
    kind: String,
    #[serde(rename = "ref", default)]
    reference: String,
    #[serde(default)]
    commit: String,
    #[serde(default)]
    change: Option<crate::server::changes::Request>,
}

async fn trigger(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
    body: axum::body::Body,
) -> Result<Response, ApiError> {
    trigger_inner(state, identity, owner, name, body).await
}

pub(crate) async fn trigger_inner(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
    body: axum::body::Body,
) -> Result<Response, ApiError> {
    access::require(
        &identity,
        &state,
        Some(&format!("{owner}/{name}")),
        crate::server::token::Permission::Trigger,
    )
    .await?;
    let reading = state
        .trigger_bodies
        .try_acquire()
        .map_err(|_| ApiError::TooManyRequests)?;
    let bytes = tokio::time::timeout(
        Duration::from_secs(3),
        axum::body::to_bytes(body, 64 * 1024),
    )
    .await
    .map_err(|_| ApiError::BadRequest("trigger body timed out".into()))?
    .map_err(|_| ApiError::BadRequest("trigger body exceeds 64 KiB or could not be read".into()))?;
    drop(reading);
    let _permit = state
        .hook_limit
        .try_acquire()
        .map_err(|_| ApiError::TooManyRequests)?;
    let trigger: Trigger = serde_json::from_slice(&bytes)
        .map_err(|error| ApiError::BadRequest(format!("invalid trigger: {error}")))?;
    if owner == crate::server::api::exec::ADHOC_REPO_OWNER {
        return Err(ApiError::NotFound);
    }
    let repository = database::find_repo(&state.db, &owner, &name)
        .await?
        .ok_or(ApiError::NotFound)?;
    if repository.id == crate::server::api::exec::ADHOC_REPO_ID {
        return Err(ApiError::NotFound);
    }
    if trigger.kind.starts_with("change") {
        return change(&state, &repository, trigger).await;
    }
    if trigger.change.is_some() {
        return Err(ApiError::BadRequest(
            "only change triggers carry a change".into(),
        ));
    }
    let branch = match (trigger.kind.as_str(), &trigger.reference) {
        ("push", reference) if reference.starts_with("refs/heads/") => {
            reference.trim_start_matches("refs/heads/").to_owned()
        }
        ("tag", reference) if reference.starts_with("refs/tags/") => reference.clone(),
        ("push" | "tag", _) => {
            return Err(ApiError::BadRequest(
                "push needs refs/heads/NAME and tag needs refs/tags/NAME".into(),
            ));
        }
        (kind, _) => {
            return Err(ApiError::BadRequest(format!(
                "unsupported trigger kind {kind:?}; use push, tag, change or change.closed"
            )));
        }
    };
    if !valid_branch(&branch) {
        return Err(ApiError::BadRequest("invalid ref".into()));
    }
    let commit = if trigger.commit.is_empty() {
        let resolved = match pipeline::fetcher(&repository) {
            Ok(git) => git
                .reference(&repository.url, &trigger.reference)
                .await
                .ok()
                .flatten(),
            Err(_) => None,
        };
        let resolved = match resolved {
            Some(oid) => Some(oid),
            None => {
                let record = crate::server::rules::settings(&state, &repository).await?;
                let refs: crate::server::core::git::References =
                    serde_json::from_value(record.refs).unwrap_or_default();
                if let Some(tag) = trigger.reference.strip_prefix("refs/tags/") {
                    refs.tags.get(tag).cloned()
                } else {
                    refs.branches.get(&branch).cloned()
                }
            }
        };
        resolved.ok_or_else(|| {
            ApiError::BadRequest("commit omitted and ref could not be resolved".into())
        })?
    } else {
        crate::server::core::git::validate_object_id(&trigger.commit)
            .map_err(|_| ApiError::BadRequest("invalid commit".into()))?;
        trigger.commit
    };
    if !repository.enabled || !wanted(&state, &repository, &branch).await? {
        return Ok(ignored());
    }
    let source = format!("trigger:{}", identity.sub);
    let key = serde_json::to_vec(&(&source, &trigger.kind, &trigger.reference, &commit))
        .map_err(|error| ApiError::Internal(error.into()))?;
    let id = digest(&key);
    admit(
        &state,
        Delivery {
            source: &source,
            body_hash: id.clone(),
            id,
            repository,
            branch,
            commit,
        },
    )
    .await
}

async fn change(
    state: &AppState,
    repository: &repo::Model,
    trigger: Trigger,
) -> Result<Response, ApiError> {
    let request = trigger
        .change
        .ok_or_else(|| ApiError::BadRequest("change triggers need a change".into()))?;
    let bad = |error: anyhow::Error| ApiError::BadRequest(format!("{error:#}"));
    match trigger.kind.as_str() {
        "change.closed" => {
            let cancelled = crate::server::changes::close(state, repository, &request.id)
                .await
                .map_err(bad)?;
            Ok(Json(json!({ "cancelled": cancelled })).into_response())
        }
        "change" => {
            request.validate().map_err(bad)?;
            crate::server::core::git::validate_reference(&trigger.reference).map_err(bad)?;
            crate::server::core::git::validate_object_id(&trigger.commit).map_err(bad)?;
            if !repository.enabled {
                return Ok(ignored());
            }
            let opened = tokio::time::timeout(
                Duration::from_secs(60),
                crate::server::changes::open(
                    state,
                    repository,
                    &trigger.reference,
                    &trigger.commit,
                    &request,
                ),
            )
            .await
            .map_err(|_| ApiError::Unavailable)?
            .map_err(|error| {
                tracing::warn!(repo = %repository.id, %error, "change trigger failed");
                ApiError::BadRequest(format!("{error:#}"))
            })?;
            Ok(match opened {
                crate::server::changes::Opened::Queued(id) => {
                    Json(json!({ "run_id": id, "action": "queued" })).into_response()
                }
                crate::server::changes::Opened::Existing(id) => {
                    Json(json!({ "run_id": id, "action": "existing" })).into_response()
                }
                crate::server::changes::Opened::Stale => (
                    StatusCode::ACCEPTED,
                    Json(json!({ "ignored": true, "reason": "the ref no longer points at the commit" })),
                )
                    .into_response(),
            })
        }
        kind => Err(ApiError::BadRequest(format!(
            "unsupported trigger kind {kind:?}; use push, tag, change or change.closed"
        ))),
    }
}

pub async fn process_one(state: &AppState) -> Result<bool> {
    let Some(delivery) = trigger_delivery::Entity::find()
        .filter(trigger_delivery::Column::Status.eq("pending"))
        .filter(trigger_delivery::Column::NextAttemptAt.lte(database::now()))
        .order_by_asc(trigger_delivery::Column::NextAttemptAt)
        .order_by_asc(trigger_delivery::Column::Id)
        .one(&state.db)
        .await?
    else {
        return Ok(false);
    };
    let result = dispatch(state, &delivery).await;
    let (status, error, next) = match result {
        Ok(accepted) => (if accepted { "processed" } else { "ignored" }, None, 0),
        Err(error) => {
            tracing::warn!(delivery = %delivery.id, %error, "trigger dispatch failed");
            (
                "pending",
                Some(format!("{error:#}").chars().take(512).collect()),
                database::now() + 1000 * (1_i64 << delivery.attempts.clamp(0, 8)),
            )
        }
    };
    trigger_delivery::ActiveModel {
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

async fn dispatch(state: &AppState, delivery: &trigger_delivery::Model) -> Result<bool> {
    let _source = state.source_locks.lock(&delivery.repo_id).await?;
    let Some(repository) = repo::Entity::find_by_id(&delivery.repo_id)
        .one(&state.db)
        .await?
    else {
        return Ok(false);
    };
    if !repository.enabled || repository.url != delivery.repo_url {
        return Ok(false);
    }
    if !wanted(state, &repository, &delivery.branch).await? {
        return Ok(false);
    }
    let refs = pipeline::fetcher(&repository)?
        .references(&repository.url)
        .await
        .context("verifying the triggered ref")?;
    if let Some(tag) = delivery.branch.strip_prefix("refs/tags/") {
        if !refs.tags.contains_key(tag) {
            return Ok(false);
        }
    } else if refs.branches.get(&delivery.branch) != Some(&delivery.commit) {
        return Ok(false);
    }
    crate::server::rules::poll(state, &repository).await?;
    Ok(true)
}

pub async fn run_loop(state: AppState, mut stopped: watch::Receiver<bool>) {
    loop {
        tokio::select! {
            _ = stopped.changed() => break,
            result = process_one(&state) => { if let Err(error) = result { tracing::error!(%error, "processing trigger"); } }
        }
        tokio::select! { _ = stopped.changed() => break, _ = tokio::time::sleep(Duration::from_millis(250)) => {} }
    }
}
