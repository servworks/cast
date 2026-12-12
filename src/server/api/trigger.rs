use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::post,
};
use sea_orm::EntityTrait;
use serde_json::{Value, json};

use super::{ApiError, control};
use crate::server::{
    AppState,
    access::{self, Identity},
    database::{self, entities::repo},
    pipeline,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/repos/{owner}/{name}/trigger", post(trigger))
        .route("/api/v1/repos/{owner}/{name}/dispatch", post(dispatch))
}

pub(crate) async fn trigger(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    start(state, identity, owner, name, None).await
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Dispatch {
    #[serde(default)]
    pub(crate) inputs: std::collections::BTreeMap<String, String>,
}

async fn dispatch(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
    Json(input): Json<Dispatch>,
) -> Result<Json<Value>, ApiError> {
    start(state, identity, owner, name, Some(input.inputs)).await
}

pub(crate) async fn start(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
    inputs: Option<std::collections::BTreeMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    access::require(
        &identity,
        &state,
        Some(&format!("{owner}/{name}")),
        crate::server::token::Permission::Control,
    )
    .await?;
    if owner == super::exec::ADHOC_REPO_OWNER {
        return Err(ApiError::NotFound);
    }
    let repository = database::find_repo(&state.db, &owner, &name)
        .await?
        .ok_or(ApiError::NotFound)?;
    if repository.id == super::exec::ADHOC_REPO_ID {
        return Err(ApiError::NotFound);
    }
    let _source = tokio::time::timeout(
        crate::server::pipeline::SOURCE_WAIT,
        state.source_locks.lock(&repository.id),
    )
    .await
    .map_err(|_| {
        ApiError::BadRequest(
            "a poll of this repository took longer than two minutes; try again".into(),
        )
    })??;
    let repository = repo::Entity::find_by_id(&repository.id)
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)?;
    if !repository.enabled {
        return Err(ApiError::BadRequest(
            "enable the repository before triggering a build".into(),
        ));
    }
    let candidate = tokio::time::timeout(Duration::from_secs(25), crate::server::rules::manual(&state, &repository))
        .await.map_err(|_| ApiError::BadRequest("repository rule check timed out; try again".into()))?
        .map_err(|error| {
            let message = error.to_string();
            tracing::warn!(repo = %repository.id, %error, "manual trigger rejected");
            ApiError::BadRequest(if ["configured default branch was not found",
                "manual builds are disabled by the repository rules",
                "the configured default branch is excluded by the repository rules",
                "no matching tag is on the configured branch"].contains(&message.as_str()) {
                message
            } else { "could not fetch the configured repository or resolve its rules; check repository settings".into() })
        })?;
    let mut candidate = candidate;
    let record = crate::server::rules::settings(&state, &repository).await?;
    if let Some(resolved) = record.resolved {
        let config = crate::server::core::repo_config::RepoConfig::from_snapshot(resolved)
            .map_err(ApiError::Internal)?;
        let provided = inputs.clone().unwrap_or_default();
        candidate.event.inputs = crate::server::rules::inputs(&config, &provided)
            .map_err(|error| ApiError::BadRequest(format!("{error:#}")))?;
    } else if inputs.as_ref().is_some_and(|inputs| !inputs.is_empty()) {
        return Err(ApiError::BadRequest(
            "the repository rules are not resolved yet".into(),
        ));
    }
    if inputs.is_some() && !candidate.event.inputs.is_empty() {
        use sha2::Digest;
        let digest = sha2::Sha256::digest(
            serde_json::to_vec(&(
                &candidate.event.key,
                &candidate.event.inputs,
                crate::server::database::now(),
            ))
            .map_err(|error| ApiError::Internal(error.into()))?,
        );
        candidate.event.key = format!("{digest:x}");
    }
    if let Some(id) = pipeline::enqueue_event(&state, &repository.id, &candidate).await? {
        return Ok(Json(
            json!({"run_id": id, "status": "queued", "action": "queued"}),
        ));
    }
    let current = repo::Entity::find_by_id(&repository.id)
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)?;
    if !current.enabled {
        return Err(ApiError::BadRequest(
            "enable the repository before triggering a build".into(),
        ));
    }
    let parent = crate::server::rules::existing(&state, &repository, &candidate)
        .await?
        .ok_or(ApiError::Conflict)?;
    if matches!(parent.status.as_str(), "queued" | "evaluating" | "building") {
        return Ok(Json(
            json!({"run_id": parent.id, "status": parent.status, "action": "active"}),
        ));
    }
    let _ = control::restart_enabled(&state, &identity, &parent.id, &candidate.event).await?;
    Ok(Json(
        json!({"run_id": parent.id, "status": "queued", "action": "restarted"}),
    ))
}
