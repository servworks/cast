use axum::{
    Form, Json, Router,
    extract::{Path, State},
    http::HeaderMap,
    response::{IntoResponse, Redirect, Response},
    routing::post,
};
use serde::Deserialize;

use super::{Error, message, write};
use crate::{
    AppState,
    access::Identity,
    api::{self, ApiError},
    database::entities::job,
};
use sea_orm::EntityTrait;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/actions/repos/add", post(add_repo))
        .route("/actions/repos/{owner}/{name}/toggle", post(toggle_repo))
        .route("/actions/repos/{owner}/{name}/remove", post(remove_repo))
        .route("/actions/repos/{owner}/{name}/trigger", post(trigger_repo))
        .route(
            "/actions/repos/{owner}/{name}/dispatch",
            post(dispatch_repo),
        )
        .route("/actions/runs/{id}/{action}", post(run_action))
        .route("/actions/jobs/{id}/restart", post(restart_job))
        .route("/actions/publications/{id}/retry", post(retry_publication))
        .route("/actions/builders/save", post(save_builder))
        .route("/actions/builders/{name}/{action}", post(builder_action))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddRepo {
    csrf: String,
    url: String,
    owner: String,
    name: String,
    branch: String,
    interval: u64,
    #[serde(default)]
    forge: muros::api::Forge,
}

async fn add_repo(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Form(form): Form<AddRepo>,
) -> Result<Response, Error> {
    write(&state, &identity, &headers, &form.csrf)?;
    let (_, Json(repo)) = api::add_repo(
        State(state),
        identity,
        Json(muros::api::AddRepo {
            url: form.url,
            owner: form.owner,
            name: form.name,
            default_branch: form.branch,
            poll_interval: form.interval,
            forge: form.forge,
            credentials_ref: None,
        }),
    )
    .await?;
    Ok(Redirect::to(&format!("/repos/{}/{}", repo.owner, repo.name)).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Toggle {
    csrf: String,
    enabled: bool,
}
async fn toggle_repo(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
    Form(form): Form<Toggle>,
) -> Result<Response, Error> {
    write(&state, &identity, &headers, &form.csrf)?;
    let Json(repo) = api::update_repo(
        State(state),
        Path((owner, name)),
        identity,
        Json(api::RepoUpdate {
            enabled: form.enabled,
        }),
    )
    .await?;
    Ok(Redirect::to(&format!("/repos/{}/{}", repo.owner, repo.name)).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Confirm {
    csrf: String,
    confirm: String,
}
async fn remove_repo(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
    Form(form): Form<Confirm>,
) -> Result<Response, Error> {
    write(&state, &identity, &headers, &form.csrf)?;
    if form.confirm != format!("{owner}/{name}") {
        return Err(ApiError::BadRequest("confirmation does not match".into()).into());
    }
    api::delete_repo(State(state), Path((owner, name)), identity).await?;
    Ok(Redirect::to("/").into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Csrf {
    csrf: String,
}

async fn trigger_repo(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
    Form(form): Form<Csrf>,
) -> Result<Response, Error> {
    write(&state, &identity, &headers, &form.csrf)?;
    let Json(result) = api::trigger::trigger(State(state), identity, Path((owner, name))).await?;
    let id = result["run_id"]
        .as_str()
        .ok_or_else(|| ApiError::Internal(anyhow::anyhow!("trigger returned no run")))?;
    Ok(Redirect::to(&format!("/runs/{id}")).into_response())
}
async fn dispatch_repo(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
    Form(form): Form<std::collections::BTreeMap<String, String>>,
) -> Result<Response, Error> {
    let csrf = form.get("csrf").cloned().unwrap_or_default();
    write(&state, &identity, &headers, &csrf)?;
    let mut inputs = std::collections::BTreeMap::new();
    for (key, value) in form {
        if key == "csrf" {
            continue;
        }
        let name = key
            .strip_prefix("input.")
            .ok_or_else(|| ApiError::BadRequest(format!("unexpected form field {key}")))?;
        inputs.insert(name.to_owned(), value);
    }
    let Json(result) = api::trigger::start(state, identity, owner, name, Some(inputs)).await?;
    let id = result["run_id"]
        .as_str()
        .ok_or_else(|| ApiError::Internal(anyhow::anyhow!("dispatch returned no run")))?;
    Ok(Redirect::to(&format!("/runs/{id}")).into_response())
}

async fn run_action(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Path((id, action)): Path<(String, String)>,
    Form(form): Form<Csrf>,
) -> Result<Response, Error> {
    write(&state, &identity, &headers, &form.csrf)?;
    let target = format!("/runs/{id}");
    match action.as_str() {
        "cancel" => {
            api::control::cancel(State(state), identity, Path(id)).await?;
        }
        "restart" => {
            let _ = api::control::restart(State(state), identity, Path(id)).await?;
        }
        _ => return Err(ApiError::NotFound.into()),
    }
    Ok(Redirect::to(&target).into_response())
}

async fn restart_job(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<Csrf>,
) -> Result<Response, Error> {
    write(&state, &identity, &headers, &form.csrf)?;
    let job = job::Entity::find_by_id(&id)
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)?;
    let _ = api::control::restart_job(State(state), identity, Path(id)).await?;
    Ok(Redirect::to(&format!("/runs/{}", job.run_id)).into_response())
}

async fn retry_publication(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<Csrf>,
) -> Result<Response, Error> {
    write(&state, &identity, &headers, &form.csrf)?;
    let Json(result) = api::control::retry_publication(State(state), identity, Path(id)).await?;
    let run = result["run_id"].as_str().unwrap_or_default();
    Ok(Redirect::to(&format!("/runs/{run}")).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveBuilder {
    csrf: String,
    name: String,
    address: String,
    user: String,
    jobs: u32,
    speed: u32,
    features: String,
    systems: String,
    host_key: String,
    enabled: bool,
}
async fn save_builder(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Form(form): Form<SaveBuilder>,
) -> Result<Response, Error> {
    write(&state, &identity, &headers, &form.csrf)?;
    api::builders::save(
        State(state),
        identity,
        Json(muros::builder::Builder {
            name: form.name,
            address: form.address,
            user: form.user,
            jobs: form.jobs,
            speed: form.speed,
            features: form.features.split_whitespace().map(String::from).collect(),
            systems: form.systems.split_whitespace().map(String::from).collect(),
            host_key: form.host_key,
            enabled: form.enabled,
        }),
    )
    .await?;
    Ok(Redirect::to("/builders").into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BuilderAction {
    csrf: String,
    #[serde(default)]
    confirm: String,
}
async fn builder_action(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Path((name, action)): Path<(String, String)>,
    Form(form): Form<BuilderAction>,
) -> Result<Response, Error> {
    write(&state, &identity, &headers, &form.csrf)?;
    match action.as_str() {
        "remove" => {
            if form.confirm != name {
                return Err(ApiError::BadRequest("confirmation does not match".into()).into());
            }
            api::builders::remove(State(state), identity, Path(name)).await?;
            Ok(Redirect::to("/builders").into_response())
        }
        "check" => {
            let Json(result) =
                api::builders::check(State(state.clone()), identity.clone(), Path(name)).await?;
            let text = if result["reachable"] == true {
                "Builder is reachable."
            } else {
                result["error"].as_str().unwrap_or("Builder check failed.")
            };
            message(State(state), identity, "Builder check", text).await
        }
        "hostkey" => {
            let Json(result) =
                api::builders::hostkey(State(state.clone()), identity.clone(), Path(name)).await?;
            let text = format!(
                "Candidate only — not saved. Verify this key independently before pasting it into the builder's pinned host key field.\n\n{}",
                result["candidate"].as_str().unwrap_or_default()
            );
            message(State(state), identity, "Candidate host key", &text).await
        }
        _ => Err(ApiError::NotFound.into()),
    }
}
