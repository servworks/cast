use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::post,
};
use sea_orm::EntityTrait;
use serde_json::{Value, json};

use super::{ApiError, control};
use crate::{
    AppState,
    access::{self, Identity},
    database::{self, entities::repo},
    pipeline,
};

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/v1/repos/{owner}/{name}/trigger", post(trigger))
}

pub(crate) async fn trigger(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    access::require(
        &identity,
        &state,
        Some(&format!("{owner}/{name}")),
        muros_token::Permission::Control,
    )
    .await?;
    let repository = database::find_repo(&state.db, &owner, &name)
        .await?
        .ok_or(ApiError::NotFound)?;
    let _source = tokio::time::timeout(
        Duration::from_secs(5),
        state.source_locks.lock(&repository.id),
    )
    .await
    .map_err(|_| ApiError::BadRequest("repository is busy; try again".into()))??;
    let repository = repo::Entity::find_by_id(&repository.id)
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)?;
    if !repository.enabled {
        return Err(ApiError::BadRequest(
            "enable the repository before triggering a build".into(),
        ));
    }
    let candidate = tokio::time::timeout(Duration::from_secs(25), crate::rules::manual(&state, &repository))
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
    let parent = crate::rules::existing(&state, &repository, &candidate)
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
