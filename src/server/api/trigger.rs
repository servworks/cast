use std::{collections::BTreeMap, time::Duration};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    routing::post,
};
use sea_orm::EntityTrait;
use serde::Deserialize;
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

/// Optional parameters accepted by `POST /api/v1/repos/{*repo}/trigger` and `/dispatch`.
#[derive(Default, Deserialize)]
pub(crate) struct TriggerOptions {
    #[serde(rename = "ref", default)]
    pub(crate) reference: Option<String>,
    #[serde(default)]
    pub(crate) branch: Option<String>,
    #[serde(default)]
    pub(crate) tag: Option<String>,
    #[serde(default)]
    pub(crate) commit: Option<String>,
    #[serde(default)]
    pub(crate) attributes: Vec<String>,
    #[serde(default)]
    pub(crate) inputs: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub(crate) priority: Option<i32>,
    #[serde(default)]
    pub(crate) force_rebuild: bool,
}

pub(crate) fn parse_optional_trigger(bytes: &[u8]) -> Result<TriggerOptions, ApiError> {
    let trimmed = bytes
        .iter()
        .copied()
        .skip_while(|b| b.is_ascii_whitespace())
        .collect::<Vec<_>>();
    if trimmed.is_empty() || trimmed == b"null" {
        return Ok(TriggerOptions::default());
    }
    serde_json::from_slice(&trimmed)
        .map_err(|error| ApiError::BadRequest(format!("invalid trigger body: {error}")))
}

pub(crate) async fn trigger(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let options = parse_optional_trigger(&body)?;
    start_with_options(state, identity, owner, name, options, false).await
}

async fn dispatch(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let mut options = parse_optional_trigger(&body)?;
    if options.inputs.is_none() {
        options.inputs = Some(BTreeMap::new());
    }
    start_with_options(state, identity, owner, name, options, true).await
}

pub(crate) async fn start_with_options(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
    options: TriggerOptions,
    is_dispatch: bool,
) -> Result<Json<Value>, ApiError> {
    access::require(
        &identity,
        &state,
        Some(&format!("{owner}/{name}")),
        crate::server::token::Permission::Control,
    )
    .await?;
    if let Some(priority) = options.priority
        && !(-100..=100).contains(&priority)
    {
        return Err(ApiError::BadRequest(
            "priority must be between -100 and 100".into(),
        ));
    }
    if options.attributes.len() > 256
        || options
            .attributes
            .iter()
            .any(|attr| attr.is_empty() || attr.len() > 512 || attr.chars().any(char::is_control))
    {
        return Err(ApiError::BadRequest("invalid attributes list".into()));
    }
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
    let target = crate::server::rules::ManualTarget {
        reference: options.reference,
        branch: options.branch,
        tag: options.tag,
        commit: options.commit,
        attributes: options.attributes,
    };
    let candidate = tokio::time::timeout(
        Duration::from_secs(25),
        crate::server::rules::manual_with_target(&state, &repository, &target),
    )
    .await
    .map_err(|_| ApiError::BadRequest("repository rule check timed out; try again".into()))?
    .map_err(|error| {
        let message = error.to_string();
        tracing::warn!(repo = %repository.id, %error, "manual trigger rejected");
        ApiError::BadRequest(
            if [
                "configured default branch was not found",
                "manual builds are disabled by the repository rules",
                "the configured default branch is excluded by the repository rules",
                "no matching tag is on the configured branch",
                "requested branch was not found",
                "requested tag was not found",
                "invalid git object ID",
            ]
            .contains(&message.as_str())
            {
                message
            } else {
                "could not fetch the configured repository or resolve its rules; check repository settings".into()
            },
        )
    })?;
    let mut candidate = candidate;
    let record = crate::server::rules::settings(&state, &repository).await?;
    if let Some(resolved) = record.resolved {
        let config = crate::server::core::repo_config::RepoConfig::from_snapshot(resolved)
            .map_err(ApiError::Internal)?;
        let provided = options.inputs.clone().unwrap_or_default();
        candidate.event.inputs = crate::server::rules::inputs(&config, &provided)
            .map_err(|error| ApiError::BadRequest(format!("{error:#}")))?;
    } else if options
        .inputs
        .as_ref()
        .is_some_and(|inputs| !inputs.is_empty())
    {
        return Err(ApiError::BadRequest(
            "the repository rules are not resolved yet".into(),
        ));
    }
    let has_inputs = is_dispatch || options.inputs.is_some();
    if (has_inputs && !candidate.event.inputs.is_empty()) || options.force_rebuild {
        use sha2::Digest;
        let digest = sha2::Sha256::digest(
            serde_json::to_vec(&(
                &candidate.event.key,
                &candidate.event.inputs,
                options.force_rebuild,
                crate::server::database::now(),
                uuid::Uuid::new_v4().to_string(),
            ))
            .map_err(|error| ApiError::Internal(error.into()))?,
        );
        candidate.event.key = hex::encode(digest);
    }
    if let Some(id) = pipeline::enqueue_event_with_options(
        &state,
        &repository.id,
        &candidate,
        options.priority,
        options.force_rebuild,
    )
    .await?
    {
        return Ok(Json(json!({
            "run_id": id,
            "branch": candidate.branch,
            "commit": candidate.commit,
            "status": "queued",
            "action": "queued",
        })));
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
        return Ok(Json(json!({
            "run_id": parent.id,
            "branch": parent.branch,
            "commit": parent.commit,
            "status": parent.status,
            "action": "active",
        })));
    }
    let restarted =
        control::restart_enabled(&state, &identity, &parent.id, &candidate.event).await?;
    let new_run_id = restarted
        .0
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or(&parent.id)
        .to_owned();
    Ok(Json(json!({
        "run_id": new_run_id,
        "parent_run_id": parent.id,
        "branch": candidate.branch,
        "commit": candidate.commit,
        "status": "queued",
        "action": "restarted",
    })))
}
