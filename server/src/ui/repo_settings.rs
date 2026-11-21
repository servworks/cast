use super::{Error, render, time, write};
use crate::{
    AppState, access,
    access::Identity,
    api::{ApiError, isolation, repo_settings},
    database,
};
use askama::Template;
use axum::{
    Form, Json, Router,
    extract::{Path, State},
    http::HeaderMap,
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use muros_token::Permission;
use serde::Deserialize;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/repos/{owner}/{name}/settings", get(page))
        .route("/actions/repos/{owner}/{name}/settings", post(save))
        .route("/actions/repos/{owner}/{name}/secrets", post(set_secret))
        .route(
            "/actions/repos/{owner}/{name}/secrets/{secret}/delete",
            post(delete_secret),
        )
        .route("/actions/repos/{owner}/{name}/caches", post(set_caches))
        .route(
            "/actions/repos/{owner}/{name}/caches/clear",
            post(clear_caches),
        )
}

pub(super) struct SecretRow {
    pub name: String,
    pub refs: String,
    pub created: String,
}

pub(super) fn secret_rows(listed: Vec<crate::secrets::Listed>) -> Vec<SecretRow> {
    listed
        .into_iter()
        .map(|secret| SecretRow {
            refs: if secret.refs.is_empty() {
                "none (no ref may use it)".into()
            } else {
                secret.refs.join(", ")
            },
            created: time(Some(secret.created_at)),
            name: secret.name,
        })
        .collect()
}

/// Splits a form list on commas and whitespace.
pub(super) fn words(text: &str) -> Vec<String> {
    text.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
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
    repo_admin: bool,
    secrets_enabled: bool,
    secrets: Vec<SecretRow>,
    caches: Option<String>,
    default_cache: String,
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
    let repository = database::find_repo(&state.db, &owner, &name)
        .await?
        .ok_or(ApiError::NotFound)?;
    let repo_admin =
        identity.browser() && identity.allows(Some(&format!("{owner}/{name}")), Permission::Admin);
    let secrets = if repo_admin {
        secret_rows(crate::secrets::list(&state, Some(&repository)).await?)
    } else {
        Vec::new()
    };
    let caches = crate::publishing::allowed_caches(&state, &repository.id)
        .await?
        .map(|caches| caches.join(", "));
    let default_cache = state.config.publish.default_cache.clone();
    render(&state, identity, "Repository rules", "repos", |identity| {
        Settings {
            owner: &owner,
            name: &name,
            config,
            effective,
            source,
            identity,
            repo_admin,
            secrets_enabled: state.config.secrets.key_file.is_some(),
            secrets,
            caches,
            default_cache,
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
    Ok(back(&owner, &name))
}

fn back(owner: &str, name: &str) -> Response {
    Redirect::to(&format!("/repos/{owner}/{name}/settings")).into_response()
}

/// The repository, once the identity administers it, or the whole server when `server`.
async fn repository(
    state: &AppState,
    identity: &Identity,
    owner: &str,
    name: &str,
    server: bool,
) -> Result<crate::database::entities::repo::Model, Error> {
    let scope = (!server).then(|| format!("{owner}/{name}"));
    access::require(identity, state, scope.as_deref(), Permission::Admin).await?;
    Ok(database::find_repo(&state.db, owner, name)
        .await?
        .ok_or(ApiError::NotFound)?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SecretInput {
    pub csrf: String,
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub refs: String,
}

async fn set_secret(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
    Form(input): Form<SecretInput>,
) -> Result<Response, Error> {
    write(&state, &identity, &headers, &input.csrf)?;
    let repo = repository(&state, &identity, &owner, &name, false).await?;
    crate::secrets::set(
        &state,
        Some(&repo),
        input.name.trim(),
        input.value.as_bytes(),
        words(&input.refs),
    )
    .await
    .map_err(|error| ApiError::BadRequest(format!("{error:#}")))?;
    Ok(back(&owner, &name))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Csrf {
    pub csrf: String,
}

async fn delete_secret(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Path((owner, name, secret)): Path<(String, String, String)>,
    Form(input): Form<Csrf>,
) -> Result<Response, Error> {
    write(&state, &identity, &headers, &input.csrf)?;
    let repo = repository(&state, &identity, &owner, &name, false).await?;
    if !crate::secrets::delete(&state, Some(&repo), &secret).await? {
        return Err(ApiError::NotFound.into());
    }
    Ok(back(&owner, &name))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CachesInput {
    csrf: String,
    caches: String,
}

async fn set_caches(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
    Form(input): Form<CachesInput>,
) -> Result<Response, Error> {
    write(&state, &identity, &headers, &input.csrf)?;
    let repo = repository(&state, &identity, &owner, &name, true).await?;
    isolation::store_caches(&state, &repo.id, &words(&input.caches)).await?;
    Ok(back(&owner, &name))
}

async fn clear_caches(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
    Form(input): Form<Csrf>,
) -> Result<Response, Error> {
    write(&state, &identity, &headers, &input.csrf)?;
    let repo = repository(&state, &identity, &owner, &name, true).await?;
    isolation::clear_caches(&state, &repo.id).await?;
    Ok(back(&owner, &name))
}
