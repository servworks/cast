use crate::server::core::repo_config::RepoConfig;
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::get,
};
use serde_json::{Value, json};

use super::ApiError;
use crate::server::{
    AppState,
    access::{self, Identity},
    database, rules,
};

pub fn routes() -> Router<AppState> {
    Router::new().route(
        "/api/v1/repos/{owner}/{name}/settings",
        get(read).put(write),
    )
}

pub(crate) async fn read(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    access::require(
        &identity,
        &state,
        Some(&format!("{owner}/{name}")),
        crate::server::token::Permission::Admin,
    )
    .await?;
    if owner == super::exec::ADHOC_REPO_OWNER {
        return Err(ApiError::NotFound);
    }
    let repo = database::find_repo(&state.db, &owner, &name)
        .await?
        .ok_or(ApiError::NotFound)?;
    if repo.id == super::exec::ADHOC_REPO_ID {
        return Err(ApiError::NotFound);
    }
    let record = rules::settings(&state, &repo).await?;
    Ok(Json(
        json!({ "config": record.config, "effective": record.resolved,
        "source": record.source, "commit": record.source_head, "error": record.error,
        "decision": record.decision, "default_branch": repo.default_branch }),
    ))
}

pub(crate) async fn write(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
    Json(input): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    access::require(
        &identity,
        &state,
        Some(&format!("{owner}/{name}")),
        crate::server::token::Permission::Admin,
    )
    .await?;
    let fields = input
        .as_object()
        .ok_or_else(|| ApiError::BadRequest("settings must be an object".into()))?;
    if input.to_string().len() > 64 * 1024
        || fields.keys().any(|key| {
            ![
                "flake_dir",
                "attribute",
                "discovery",
                "lock_file",
                "branches",
                "trigger",
                "cache",
            ]
            .contains(&key.as_str())
        })
    {
        return Err(ApiError::BadRequest(
            "unknown or oversized repository setting".into(),
        ));
    }
    let config = RepoConfig::from_snapshot(input)
        .map_err(|error| ApiError::BadRequest(error.to_string()))?;
    config
        .validate_source()
        .map_err(|error| ApiError::BadRequest(format!("{error:#}")))?;
    if owner == super::exec::ADHOC_REPO_OWNER {
        return Err(ApiError::NotFound);
    }
    let repo = database::find_repo(&state.db, &owner, &name)
        .await?
        .ok_or(ApiError::NotFound)?;
    if repo.id == super::exec::ADHOC_REPO_ID {
        return Err(ApiError::NotFound);
    }
    let _source = tokio::time::timeout(
        crate::server::pipeline::SOURCE_WAIT,
        state.source_locks.lock(&repo.id),
    )
    .await
    .map_err(|_| {
        ApiError::BadRequest(
            "a poll of this repository took longer than two minutes; try again".into(),
        )
    })??;
    let mut record = rules::settings(&state, &repo).await?;
    record.config = config.snapshot()?;
    record.resolved = None;
    record.source_head = None;
    if let Some(observed) = record.observed.as_object_mut() {
        observed.remove("scan");
    }
    record.error = None;
    record.decision = "Saved; effective rules refresh on the next poll or Build now".into();
    rules::save(&state, record).await?;
    read(State(state), identity, Path((owner, name))).await
}
