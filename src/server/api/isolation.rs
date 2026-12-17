use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
};
use sea_orm::{ActiveModelTrait, EntityTrait, Set, sea_query::OnConflict};
use serde::Deserialize;
use serde_json::{Value, json};

use super::ApiError;
use crate::server::{
    AppState, access,
    access::Identity,
    database::{
        self,
        entities::{pin_owner, repo, repo_cache},
    },
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/pins", get(pins))
        .route("/api/v1/pins/{key}", axum::routing::delete(release))
        .route("/api/v1/pins/{key}/transfer", post(transfer))
        .route(
            "/api/v1/repos/{owner}/{name}/caches",
            get(caches).put(set_caches).delete(unrestrict),
        )
}

async fn admin(state: &AppState, identity: &Identity) -> Result<(), ApiError> {
    access::require(
        identity,
        state,
        None,
        crate::server::token::Permission::Admin,
    )
    .await?;
    Ok(())
}

pub async fn list(state: &AppState) -> Result<Vec<Value>, ApiError> {
    let repos = repo::Entity::find().all(&state.db).await?;
    Ok(pin_owner::Entity::find()
        .all(&state.db)
        .await?
        .into_iter()
        .map(|owner| {
            let holder = repos
                .iter()
                .find(|repo| repo.id == owner.repo_id)
                .map(|repo| format!("{}/{}", repo.owner, repo.name));
            json!({"key": owner.id, "name": owner.name, "endpoint": owner.endpoint,
                "repo": holder, "claimed_at": owner.claimed_at})
        })
        .collect())
}

async fn pins(State(state): State<AppState>, identity: Identity) -> Result<Json<Value>, ApiError> {
    admin(&state, &identity).await?;
    Ok(Json(json!(list(&state).await?)))
}

async fn release(
    State(state): State<AppState>,
    identity: Identity,
    Path(key): Path<String>,
) -> Result<StatusCode, ApiError> {
    admin(&state, &identity).await?;
    let deleted = pin_owner::Entity::delete_by_id(key).exec(&state.db).await?;
    if deleted.rows_affected == 0 {
        return Err(ApiError::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Transfer {
    repo: String,
}

pub async fn transfer_to(state: &AppState, key: &str, target: &str) -> Result<(), ApiError> {
    let (owner, name) = target
        .rsplit_once('/')
        .ok_or_else(|| ApiError::BadRequest("repository must be OWNER/NAME".into()))?;
    if owner == super::exec::ADHOC_REPO_OWNER
        || owner.starts_with(&format!("{}/", super::exec::ADHOC_REPO_OWNER))
    {
        return Err(ApiError::NotFound);
    }
    let target = database::find_repo(&state.db, owner, name)
        .await?
        .ok_or(ApiError::NotFound)?;
    if target.id == super::exec::ADHOC_REPO_ID {
        return Err(ApiError::NotFound);
    }
    let current = pin_owner::Entity::find_by_id(key)
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)?;
    let mut current: pin_owner::ActiveModel = current.into();
    current.repo_id = Set(target.id);
    current.claimed_at = Set(database::now());
    current.update(&state.db).await?;
    Ok(())
}

async fn transfer(
    State(state): State<AppState>,
    identity: Identity,
    Path(key): Path<String>,
    Json(input): Json<Transfer>,
) -> Result<StatusCode, ApiError> {
    admin(&state, &identity).await?;
    transfer_to(&state, &key, &input.repo).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn caches(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    caches_inner(state, identity, owner, name).await
}

pub(crate) async fn caches_inner(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
) -> Result<Json<Value>, ApiError> {
    if owner == super::exec::ADHOC_REPO_OWNER {
        return Err(ApiError::NotFound);
    }
    let repo = database::find_repo(&state.db, &owner, &name)
        .await?
        .ok_or(ApiError::NotFound)?;
    if repo.id == super::exec::ADHOC_REPO_ID {
        return Err(ApiError::NotFound);
    }
    access::require(
        &identity,
        &state,
        Some(&format!("{owner}/{name}")),
        crate::server::token::Permission::Read,
    )
    .await?;
    let explicit = crate::server::publishing::allowed_caches(&state, &repo.id)
        .await?
        .is_some();
    let caches = crate::server::publishing::permitted_caches(&state, &repo.id).await?;
    Ok(Json(json!({"caches": caches, "default": !explicit})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Caches {
    pub caches: Vec<String>,
}

pub async fn store_caches(
    state: &AppState,
    repo_id: &str,
    caches: &[String],
) -> Result<(), ApiError> {
    if caches.is_empty() || caches.len() > 32 {
        return Err(ApiError::BadRequest("list between 1 and 32 caches".into()));
    }
    for cache in caches {
        crate::server::core::publish::validate_cache_name(cache)
            .map_err(|error| ApiError::BadRequest(error.to_string()))?;
    }
    let mut caches = caches.to_vec();
    caches.sort();
    caches.dedup();
    repo_cache::Entity::insert(repo_cache::ActiveModel {
        id: Set(repo_id.into()),
        caches: Set(json!(caches)),
    })
    .on_conflict(
        OnConflict::column(repo_cache::Column::Id)
            .update_column(repo_cache::Column::Caches)
            .to_owned(),
    )
    .exec(&state.db)
    .await?;
    Ok(())
}

/// Removes a repository's cache allowlist, so it may publish to any cache again.
pub async fn clear_caches(state: &AppState, repo_id: &str) -> Result<(), ApiError> {
    repo_cache::Entity::delete_by_id(repo_id)
        .exec(&state.db)
        .await?;
    Ok(())
}

async fn unrestrict(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    unrestrict_inner(state, identity, owner, name).await
}

pub(crate) async fn unrestrict_inner(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
) -> Result<Json<Value>, ApiError> {
    admin(&state, &identity).await?;
    if owner == super::exec::ADHOC_REPO_OWNER {
        return Err(ApiError::NotFound);
    }
    let repo = database::find_repo(&state.db, &owner, &name)
        .await?
        .ok_or(ApiError::NotFound)?;
    if repo.id == super::exec::ADHOC_REPO_ID {
        return Err(ApiError::NotFound);
    }
    clear_caches(&state, &repo.id).await?;
    caches_inner(state, identity, owner, name).await
}

async fn set_caches(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
    Json(input): Json<Caches>,
) -> Result<Json<Value>, ApiError> {
    set_caches_inner(state, identity, owner, name, input).await
}

pub(crate) async fn set_caches_inner(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
    input: Caches,
) -> Result<Json<Value>, ApiError> {
    admin(&state, &identity).await?;
    if owner == super::exec::ADHOC_REPO_OWNER {
        return Err(ApiError::NotFound);
    }
    let repo = database::find_repo(&state.db, &owner, &name)
        .await?
        .ok_or(ApiError::NotFound)?;
    if repo.id == super::exec::ADHOC_REPO_ID {
        return Err(ApiError::NotFound);
    }
    store_caches(&state, &repo.id, &input.caches).await?;
    caches_inner(state, identity, owner, name).await
}
