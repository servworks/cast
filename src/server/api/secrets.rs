use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, put},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::ApiError;
use crate::server::{AppState, access, access::Identity, database, database::entities::repo};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/secrets", get(list_global))
        .route(
            "/api/v1/secrets/rotate-key",
            axum::routing::post(rotate_key),
        )
        .route(
            "/api/v1/secrets/{secret}",
            put(set_global).patch(patch_global).delete(delete_global),
        )
        .route("/api/v1/repos/{owner}/{name}/secrets", get(list_repo))
        .route(
            "/api/v1/repos/{owner}/{name}/secrets/{secret}",
            put(set_repo).patch(patch_repo).delete(delete_repo),
        )
        .route("/api/v1/daemon/credentials", get(list_daemon_credentials))
        .route(
            "/api/v1/daemon/credentials/{name}",
            get(get_daemon_credential)
                .put(set_daemon_credential)
                .delete(delete_daemon_credential),
        )
        .route(
            "/api/v1/builders/{name}/policy",
            get(get_policy).put(set_policy),
        )
        .route(
            "/api/v1/builders/{name}/job-probe",
            axum::routing::post(probe_jobs),
        )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Secret {
    value: String,
    #[serde(default)]
    refs: Vec<String>,
    #[serde(default)]
    environment: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

fn double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SecretPatch {
    #[serde(default)]
    refs: Option<Vec<String>>,
    #[serde(default, deserialize_with = "double_option")]
    environment: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    description: Option<Option<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DaemonCredentialInput {
    value: String,
}

fn bad(error: anyhow::Error) -> ApiError {
    ApiError::BadRequest(format!("{error:#}"))
}

async fn global(state: &AppState, identity: &Identity) -> Result<(), ApiError> {
    access::require(
        identity,
        state,
        None,
        crate::server::token::Permission::Admin,
    )
    .await?;
    Ok(())
}

async fn repository(
    state: &AppState,
    identity: &Identity,
    owner: &str,
    name: &str,
) -> Result<repo::Model, ApiError> {
    access::require(
        identity,
        state,
        Some(&format!("{owner}/{name}")),
        crate::server::token::Permission::Admin,
    )
    .await?;
    if owner == super::exec::ADHOC_REPO_OWNER {
        return Err(ApiError::NotFound);
    }
    let repo = database::find_repo(&state.db, owner, name)
        .await?
        .ok_or(ApiError::NotFound)?;
    if repo.id == super::exec::ADHOC_REPO_ID {
        return Err(ApiError::NotFound);
    }
    Ok(repo)
}

async fn list_global(
    State(state): State<AppState>,
    identity: Identity,
) -> Result<Json<Value>, ApiError> {
    global(&state, &identity).await?;
    Ok(Json(json!(
        crate::server::secrets::list(&state, None).await?
    )))
}

async fn rotate_key(
    State(state): State<AppState>,
    identity: Identity,
) -> Result<Json<Value>, ApiError> {
    global(&state, &identity).await?;
    let rotated = crate::server::secrets::rotate_all_secrets(&state)
        .await
        .map_err(bad)?;
    Ok(Json(json!({ "rotated": rotated })))
}

async fn set_global(
    State(state): State<AppState>,
    identity: Identity,
    Path(secret): Path<String>,
    Json(input): Json<Secret>,
) -> Result<StatusCode, ApiError> {
    global(&state, &identity).await?;
    crate::server::secrets::set_with_metadata(
        &state,
        None,
        &secret,
        input.value.as_bytes(),
        input.refs,
        input.environment,
        input.description,
    )
    .await
    .map_err(bad)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn patch_global(
    State(state): State<AppState>,
    identity: Identity,
    Path(secret): Path<String>,
    Json(input): Json<SecretPatch>,
) -> Result<Json<Value>, ApiError> {
    global(&state, &identity).await?;
    let updated = crate::server::secrets::patch(
        &state,
        None,
        &secret,
        input.refs,
        input.environment,
        input.description,
    )
    .await
    .map_err(bad)?
    .ok_or(ApiError::NotFound)?;
    Ok(Json(json!(updated)))
}

async fn delete_global(
    State(state): State<AppState>,
    identity: Identity,
    Path(secret): Path<String>,
) -> Result<StatusCode, ApiError> {
    global(&state, &identity).await?;
    if crate::server::secrets::delete(&state, None, &secret).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound)
    }
}

async fn list_repo(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    list_repo_inner(state, identity, owner, name).await
}

pub(crate) async fn list_repo_inner(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
) -> Result<Json<Value>, ApiError> {
    let repo = repository(&state, &identity, &owner, &name).await?;
    Ok(Json(json!(
        crate::server::secrets::list(&state, Some(&repo)).await?
    )))
}

async fn set_repo(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name, secret)): Path<(String, String, String)>,
    Json(input): Json<Secret>,
) -> Result<StatusCode, ApiError> {
    set_repo_inner(state, identity, owner, name, secret, input).await
}

pub(crate) async fn set_repo_inner(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
    secret: String,
    input: Secret,
) -> Result<StatusCode, ApiError> {
    let repo = repository(&state, &identity, &owner, &name).await?;
    crate::server::secrets::set_with_metadata(
        &state,
        Some(&repo),
        &secret,
        input.value.as_bytes(),
        input.refs,
        input.environment,
        input.description,
    )
    .await
    .map_err(bad)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn patch_repo(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name, secret)): Path<(String, String, String)>,
    Json(input): Json<SecretPatch>,
) -> Result<Json<Value>, ApiError> {
    patch_repo_inner(state, identity, owner, name, secret, input).await
}

pub(crate) async fn patch_repo_inner(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
    secret: String,
    input: SecretPatch,
) -> Result<Json<Value>, ApiError> {
    let repo = repository(&state, &identity, &owner, &name).await?;
    let updated = crate::server::secrets::patch(
        &state,
        Some(&repo),
        &secret,
        input.refs,
        input.environment,
        input.description,
    )
    .await
    .map_err(bad)?
    .ok_or(ApiError::NotFound)?;
    Ok(Json(json!(updated)))
}

async fn delete_repo(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name, secret)): Path<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    delete_repo_inner(state, identity, owner, name, secret).await
}

pub(crate) async fn delete_repo_inner(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
    secret: String,
) -> Result<StatusCode, ApiError> {
    let repo = repository(&state, &identity, &owner, &name).await?;
    if crate::server::secrets::delete(&state, Some(&repo), &secret).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound)
    }
}

async fn list_daemon_credentials(
    State(state): State<AppState>,
    identity: Identity,
) -> Result<Json<Value>, ApiError> {
    global(&state, &identity).await?;
    Ok(Json(json!(
        crate::server::secrets::list_daemon_credentials(&state).await?
    )))
}

async fn get_daemon_credential(
    State(state): State<AppState>,
    identity: Identity,
    Path(name): Path<String>,
) -> Result<Json<Value>, ApiError> {
    global(&state, &identity).await?;
    let meta = crate::server::secrets::get_daemon_credential_meta(&state, &name)
        .await
        .map_err(bad)?
        .ok_or(ApiError::NotFound)?;
    Ok(Json(json!(meta)))
}

async fn set_daemon_credential(
    State(state): State<AppState>,
    identity: Identity,
    Path(name): Path<String>,
    Json(input): Json<DaemonCredentialInput>,
) -> Result<Json<Value>, ApiError> {
    global(&state, &identity).await?;
    let meta = crate::server::secrets::set_daemon_credential(&state, &name, &input.value)
        .await
        .map_err(bad)?;
    Ok(Json(json!(meta)))
}

async fn delete_daemon_credential(
    State(state): State<AppState>,
    identity: Identity,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    global(&state, &identity).await?;
    if crate::server::secrets::delete_daemon_credential(&state, &name)
        .await
        .map_err(bad)?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    trusted: bool,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    slots: Option<i32>,
}

async fn get_policy(
    State(state): State<AppState>,
    identity: Identity,
    Path(name): Path<String>,
) -> Result<Json<Value>, ApiError> {
    global(&state, &identity).await?;
    let policy = crate::server::secrets::policy(&state, &name).await?;
    let mut value = match policy {
        Some(policy) => json!({"trusted": policy.trusted, "labels": policy.labels}),
        None => json!({"trusted": false, "labels": []}),
    };
    if let Some((slots, probe)) = crate::server::ci::job_settings(&state, &name).await? {
        value["slots"] = json!(slots);
        value["job_probe"] = json!(probe);
    }
    Ok(Json(value))
}

async fn probe_jobs(
    State(state): State<AppState>,
    identity: Identity,
    Path(name): Path<String>,
) -> Result<Json<Value>, ApiError> {
    global(&state, &identity).await?;
    crate::server::ci::probe_by_name(&state, &name)
        .await?
        .map(Json)
        .ok_or(ApiError::NotFound)
}

async fn set_policy(
    State(state): State<AppState>,
    identity: Identity,
    Path(name): Path<String>,
    Json(input): Json<Policy>,
) -> Result<StatusCode, ApiError> {
    global(&state, &identity).await?;
    if !crate::server::secrets::set_policy(&state, &name, input.trusted, input.labels)
        .await
        .map_err(bad)?
    {
        return Err(ApiError::NotFound);
    }
    if let Some(slots) = input.slots {
        crate::server::ci::set_slots(&state, &name, slots)
            .await
            .map_err(bad)?;
    }
    Ok(StatusCode::NO_CONTENT)
}
