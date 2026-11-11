use super::{Error, render, write};
use crate::{
    AppState,
    access::Identity,
    api::{ApiError, repo_settings},
};
use askama::Template;
use axum::{
    Form, Json, Router,
    extract::{Path, State},
    http::HeaderMap,
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::Deserialize;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/repos/{owner}/{name}/settings", get(page))
        .route("/actions/repos/{owner}/{name}/settings", post(save))
}

#[derive(Template)]
#[template(path = "repo_settings.html")]
struct Settings<'a> {
    owner: &'a str,
    name: &'a str,
    config: String,
    effective: String,
    source: String,
    identity: &'a Identity,
}

async fn page(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
) -> Result<Response, Error> {
    let Json(settings) = repo_settings::read(
        State(state.clone()),
        identity.clone(),
        Path((owner.clone(), name.clone())),
    )
    .await?;
    let config = serde_json::to_string_pretty(&settings["config"])
        .map_err(|e| ApiError::Internal(e.into()))?;
    let effective = serde_json::to_string_pretty(&settings["effective"])
        .map_err(|e| ApiError::Internal(e.into()))?;
    let source = settings["source"].as_str().unwrap_or("defaults").to_owned();
    render(&state, identity, "Repository rules", "repos", |identity| {
        Settings {
            owner: &owner,
            name: &name,
            config,
            effective,
            source,
            identity,
        }
        .render()
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    csrf: String,
    config: String,
}

async fn save(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
    Form(input): Form<Input>,
) -> Result<Response, Error> {
    write(&state, &identity, &headers, &input.csrf)?;
    let config =
        serde_json::from_str(&input.config).map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let _ = repo_settings::write(
        State(state),
        identity,
        Path((owner.clone(), name.clone())),
        Json(config),
    )
    .await?;
    Ok(Redirect::to(&format!("/repos/{owner}/{name}/settings")).into_response())
}
