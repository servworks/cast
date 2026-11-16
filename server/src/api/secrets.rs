use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, put},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::ApiError;
use crate::{AppState, access, access::Identity, database, database::entities::repo};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/secrets", get(list_global))
        .route(
            "/api/v1/secrets/{secret}",
            put(set_global).delete(delete_global),
        )
        .route("/api/v1/repos/{owner}/{name}/secrets", get(list_repo))
        .route(
            "/api/v1/repos/{owner}/{name}/secrets/{secret}",
            put(set_repo).delete(delete_repo),
        )
        .route(
            "/api/v1/builders/{name}/policy",
            get(get_policy).put(set_policy),
        )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Secret {
    value: String,
    #[serde(default)]
    refs: Vec<String>,
}

fn bad(error: anyhow::Error) -> ApiError {
    ApiError::BadRequest(format!("{error:#}"))
}

async fn global(state: &AppState, identity: &Identity) -> Result<(), ApiError> {
    access::require(identity, state, None, muros_token::Permission::Admin).await?;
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
        muros_token::Permission::Admin,
    )
    .await?;
    database::find_repo(&state.db, owner, name)
        .await?
        .ok_or(ApiError::NotFound)
}

async fn list_global(
    State(state): State<AppState>,
    identity: Identity,
) -> Result<Json<Value>, ApiError> {
    global(&state, &identity).await?;
    Ok(Json(json!(crate::secrets::list(&state, None).await?)))
}

async fn set_global(
    State(state): State<AppState>,
    identity: Identity,
    Path(secret): Path<String>,
    Json(input): Json<Secret>,
) -> Result<StatusCode, ApiError> {
    global(&state, &identity).await?;
    crate::secrets::set(&state, None, &secret, input.value.as_bytes(), input.refs)
        .await
        .map_err(bad)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_global(
    State(state): State<AppState>,
    identity: Identity,
    Path(secret): Path<String>,
) -> Result<StatusCode, ApiError> {
    global(&state, &identity).await?;
    if crate::secrets::delete(&state, None, &secret).await? {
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
    let repo = repository(&state, &identity, &owner, &name).await?;
    Ok(Json(json!(
        crate::secrets::list(&state, Some(&repo)).await?
    )))
}

async fn set_repo(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name, secret)): Path<(String, String, String)>,
    Json(input): Json<Secret>,
) -> Result<StatusCode, ApiError> {
    let repo = repository(&state, &identity, &owner, &name).await?;
    crate::secrets::set(
        &state,
        Some(&repo),
        &secret,
        input.value.as_bytes(),
        input.refs,
    )
    .await
    .map_err(bad)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_repo(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name, secret)): Path<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    let repo = repository(&state, &identity, &owner, &name).await?;
    if crate::secrets::delete(&state, Some(&repo), &secret).await? {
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
}

async fn get_policy(
    State(state): State<AppState>,
    identity: Identity,
    Path(name): Path<String>,
) -> Result<Json<Value>, ApiError> {
    global(&state, &identity).await?;
    let policy = crate::secrets::policy(&state, &name).await?;
    Ok(Json(match policy {
        Some(policy) => json!({"trusted": policy.trusted, "labels": policy.labels}),
        None => json!({"trusted": false, "labels": []}),
    }))
}

async fn set_policy(
    State(state): State<AppState>,
    identity: Identity,
    Path(name): Path<String>,
    Json(input): Json<Policy>,
) -> Result<StatusCode, ApiError> {
    global(&state, &identity).await?;
    if crate::secrets::set_policy(&state, &name, input.trusted, input.labels)
        .await
        .map_err(bad)?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound)
    }
}
