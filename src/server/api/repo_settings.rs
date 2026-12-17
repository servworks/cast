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
    read_inner(state, identity, owner, name).await
}

pub(crate) async fn read_inner(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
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
    let lua_override = record.source == ".cast.lua";
    let effective_source = if lua_override { "lua" } else { "settings" };
    let active_snapshot = record.resolved.as_ref().unwrap_or(&record.config);
    let schedules = active_snapshot
        .get("schedules")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let recipes = active_snapshot
        .get("recipes")
        .cloned()
        .unwrap_or(Value::Null);
    let inputs_defaults = active_snapshot
        .get("inputs")
        .cloned()
        .unwrap_or_else(|| json!([]));
    Ok(Json(json!({
        "config": record.config,
        "effective": record.resolved,
        "source": record.source,
        "lua_override": lua_override,
        "effective_source": effective_source,
        "schedules": schedules,
        "recipes": recipes,
        "inputs_defaults": inputs_defaults,
        "commit": record.source_head,
        "error": record.error,
        "decision": record.decision,
        "default_branch": repo.default_branch,
    })))
}

pub(crate) async fn write(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
    Json(input): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    write_inner(state, identity, owner, name, input).await
}

pub(crate) async fn write_inner(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
    mut input: Value,
) -> Result<Json<Value>, ApiError> {
    access::require(
        &identity,
        &state,
        Some(&format!("{owner}/{name}")),
        crate::server::token::Permission::Admin,
    )
    .await?;
    let fields = input
        .as_object_mut()
        .ok_or_else(|| ApiError::BadRequest("settings must be an object".into()))?;
    if let Some(defaults) = fields.remove("inputs_defaults")
        && !fields.contains_key("inputs")
    {
        fields.insert("inputs".into(), defaults);
    }
    if input.to_string().len() > 64 * 1024
        || input.as_object().is_none_or(|fields| {
            fields.keys().any(|key| {
                ![
                    "flake_dir",
                    "attribute",
                    "discovery",
                    "lock_file",
                    "branches",
                    "trigger",
                    "cache",
                    "schedules",
                    "recipes",
                    "inputs",
                ]
                .contains(&key.as_str())
            })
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
    read_inner(state, identity, owner, name).await
}
