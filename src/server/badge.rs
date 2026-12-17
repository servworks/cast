use axum::{
    Router,
    extract::{Path, Query, State},
    http::header,
    response::{IntoResponse, Response},
    routing::get,
};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use serde::Deserialize;

use crate::server::{
    AppState,
    access::Identity,
    api::ApiError,
    database::{self, entities::run},
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/badge/{owner}/{name}", get(badge))
        .route("/badge/{owner}/{name}/{*rest}", get(nested_badge))
        .route("/api/v1/repos/{owner}/{name}/badge", get(api_badge))
}

#[derive(Default, Deserialize)]
pub(crate) struct Options {
    branch: Option<String>,
}

async fn badge(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
    Query(options): Query<Options>,
) -> Result<Response, ApiError> {
    let name = name.strip_suffix(".svg").ok_or(ApiError::NotFound)?;
    render_badge(state, identity, owner, name.to_owned(), options).await
}

async fn nested_badge(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name, rest)): Path<(String, String, String)>,
    Query(options): Query<Options>,
) -> Result<Response, ApiError> {
    let full = format!("{owner}/{name}/{}", rest.trim_matches('/'));
    let (repo_owner, repo_name) = full.rsplit_once('/').ok_or(ApiError::NotFound)?;
    let repo_name = repo_name.strip_suffix(".svg").ok_or(ApiError::NotFound)?;
    render_badge(
        state,
        identity,
        repo_owner.to_owned(),
        repo_name.to_owned(),
        options,
    )
    .await
}

async fn api_badge(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
    Query(options): Query<Options>,
) -> Result<Response, ApiError> {
    render_badge(state, identity, owner, name, options).await
}

pub(crate) async fn render_badge(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
    options: Options,
) -> Result<Response, ApiError> {
    if owner == crate::server::api::exec::ADHOC_REPO_OWNER
        || owner.starts_with(&format!("{}/", crate::server::api::exec::ADHOC_REPO_OWNER))
    {
        return Err(ApiError::NotFound);
    }
    crate::server::core::api::validate_repo_owner(&owner)
        .map_err(|error| ApiError::BadRequest(error.to_string()))?;
    crate::server::core::api::validate_repo_component(&name)
        .map_err(|error| ApiError::BadRequest(error.to_string()))?;
    let repository = database::find_repo(&state.db, &owner, &name)
        .await?
        .ok_or(ApiError::NotFound)?;
    if repository.id == crate::server::api::exec::ADHOC_REPO_ID {
        return Err(ApiError::NotFound);
    }
    crate::server::api::require_repo_read(&identity, &repository)?;
    let branch = options
        .branch
        .as_deref()
        .unwrap_or(&repository.default_branch);
    if branch.is_empty() || branch.len() > 512 || branch.chars().any(char::is_control) {
        return Err(ApiError::BadRequest("invalid branch".into()));
    }
    let latest = run::Entity::find()
        .filter(run::Column::RepoId.eq(repository.id))
        .filter(run::Column::Branch.eq(branch))
        .order_by_desc(run::Column::CreatedAt)
        .order_by_desc(run::Column::Id)
        .one(&state.db)
        .await?;
    let status = if repository.enabled {
        latest.as_ref().map_or("unknown", |run| run.status.as_str())
    } else {
        "disabled"
    };
    let (text, color) = match status {
        "succeeded" => ("passing", "#238636"),
        "failed" => ("failing", "#cf222e"),
        "queued" => ("queued", "#9a6700"),
        "evaluating" => ("evaluating", "#0969da"),
        "building" => ("building", "#0969da"),
        "cancelled" => ("cancelled", "#6e7781"),
        "disabled" => ("disabled", "#6e7781"),
        _ => ("unknown", "#6e7781"),
    };
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="146" height="22" role="img" aria-label="cast: {text}"><title>cast: {text}</title><rect width="146" height="22" rx="3" fill="{color}"/><path fill="#24292f" d="M3 0h49v22H3a3 3 0 0 1-3-3V3a3 3 0 0 1 3-3"/><g fill="#fff" text-anchor="middle" font-family="Verdana,sans-serif" font-size="11"><text x="26" y="15">cast</text><text x="99" y="15">{text}</text></g></svg>"##
    );
    Ok((
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'; sandbox",
            ),
        ],
        svg,
    )
        .into_response())
}
