use crate::server::core::builder::Builder;
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post, put},
};
use sea_orm::{EntityTrait, QueryOrder};
use serde::Deserialize;
use serde_json::{Value, json};

use super::ApiError;
use crate::server::{
    AppState, access,
    access::Identity,
    builders,
    database::entities::{builder, system_map},
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/builders", get(list).post(save))
        .route("/api/v1/builders/{name}", axum::routing::delete(remove))
        .route("/api/v1/builders/{name}/check", post(check))
        .route("/api/v1/builders/{name}/inspect", post(inspect))
        .route("/api/v1/builders/{name}/capabilities", get(capabilities))
        .route("/api/v1/builders/{name}/probe", post(probe))
        .route(
            "/api/v1/builders/{name}/probe/{system}/cancel",
            post(cancel_probe),
        )
        .route("/api/v1/builders/{name}/hostkey", post(hostkey))
        .route("/api/v1/systems", get(systems))
        .route("/api/v1/systems/{system}", put(set_system))
}

async fn admin(identity: &Identity, state: &AppState) -> Result<(), ApiError> {
    access::require(
        identity,
        state,
        None,
        crate::server::token::Permission::Admin,
    )
    .await?;
    Ok(())
}

async fn capabilities(
    State(state): State<AppState>,
    identity: Identity,
    Path(name): Path<String>,
) -> Result<Json<Vec<Value>>, ApiError> {
    admin(&identity, &state).await?;
    if builders::get(&state, &name).await?.is_none() {
        return Err(ApiError::NotFound);
    }
    Ok(Json(
        crate::server::workers::capabilities(&state, &name).await?,
    ))
}

async fn inspect(
    State(state): State<AppState>,
    identity: Identity,
    Path(name): Path<String>,
) -> Result<Json<Value>, ApiError> {
    admin(&identity, &state).await?;
    let machine = builders::get(&state, &name)
        .await?
        .ok_or(ApiError::NotFound)?;
    let inspection = crate::server::workers::inspect(&state, &machine).await;
    Ok(Json(match inspection {
        Ok(report) => json!({
            "inspection_status": "available", "observed_at": crate::server::database::now(),
            "profile": report.profile, "inventory": report.inventory, "caches": report.caches,
            "reported_system": report.inventory.reported_system(),
            "resource_scope": "host-visible snapshot, not a build allocation",
        }),
        Err(error) => json!({
            "inspection_status": "unavailable", "observed_at": crate::server::database::now(),
            "error": format!("{error:#}").chars().take(8192).collect::<String>(),
        }),
    }))
}

async fn probe(
    State(state): State<AppState>,
    identity: Identity,
    Path(name): Path<String>,
    Json(request): Json<crate::server::core::worker::ProbeRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    admin(&identity, &state).await?;
    if builders::get(&state, &name).await?.is_none() {
        return Err(ApiError::NotFound);
    }
    let row = crate::server::workers::enqueue(&state, &name, request)
        .await
        .map_err(|error| ApiError::BadRequest(error.to_string()))?;
    Ok((StatusCode::ACCEPTED, Json(json!(row))))
}

async fn cancel_probe(
    State(state): State<AppState>,
    identity: Identity,
    Path((name, system)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    admin(&identity, &state).await?;
    if !crate::server::workers::cancel(&state, &name, &system).await? {
        return Err(ApiError::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn list(
    State(state): State<AppState>,
    identity: Identity,
) -> Result<Json<Vec<Value>>, ApiError> {
    let hidden = identity.hides_infrastructure(&state);
    let rows = builder::Entity::find()
        .order_by_asc(builder::Column::Name)
        .all(&state.db)
        .await?;
    let machines = builders::list(&state).await?;
    let values = rows
        .into_iter()
        .map(|row| {
            let systems = machines
                .iter()
                .find(|machine| machine.name == row.name)
                .map(|machine| &machine.systems);
            let mut value =
                serde_json::to_value(&row).map_err(|error| ApiError::Internal(error.into()))?;
            value["systems"] =
                serde_json::to_value(systems).map_err(|error| ApiError::Internal(error.into()))?;
            if hidden && let Some(fields) = value.as_object_mut() {
                for field in ["address", "user", "host_key", "last_error"] {
                    fields.remove(field);
                }
            }
            Ok(value)
        })
        .collect::<Result<_, ApiError>>()?;
    Ok(Json(values))
}

pub(crate) async fn save(
    State(state): State<AppState>,
    identity: Identity,
    Json(input): Json<Builder>,
) -> Result<StatusCode, ApiError> {
    admin(&identity, &state).await?;
    builders::validate(&state, &input).map_err(|error| ApiError::BadRequest(error.to_string()))?;
    builders::save(&state, input).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn remove(
    State(state): State<AppState>,
    identity: Identity,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    admin(&identity, &state).await?;
    if !builders::remove(&state, &name).await? {
        return Err(ApiError::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn systems(State(state): State<AppState>) -> Result<Json<Vec<system_map::Model>>, ApiError> {
    Ok(Json(
        system_map::Entity::find()
            .order_by_asc(system_map::Column::System)
            .all(&state.db)
            .await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SystemInput {
    builder: String,
}

async fn set_system(
    State(state): State<AppState>,
    identity: Identity,
    Path(system): Path<String>,
    Json(input): Json<SystemInput>,
) -> Result<StatusCode, ApiError> {
    admin(&identity, &state).await?;
    crate::server::core::builder::validate_word(&system)
        .map_err(|error| ApiError::BadRequest(error.to_string()))?;
    if !builders::set_system(&state, &system, &input.builder).await? {
        return Err(ApiError::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn check(
    State(state): State<AppState>,
    identity: Identity,
    Path(name): Path<String>,
) -> Result<Json<Value>, ApiError> {
    admin(&identity, &state).await?;
    let input = builders::get(&state, &name)
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(Json(match builders::check(&state, &input).await {
        Ok(()) => json!({"reachable": true}),
        Err(error) => json!({"reachable": false, "error": format!("{error:#}")}),
    }))
}

pub(crate) async fn hostkey(
    State(state): State<AppState>,
    identity: Identity,
    Path(name): Path<String>,
) -> Result<Json<Value>, ApiError> {
    admin(&identity, &state).await?;
    let input = builders::get(&state, &name)
        .await?
        .ok_or(ApiError::NotFound)?;
    let candidate = builders::fetch_host_key(&input).await?;
    Ok(Json(json!({"candidate": candidate, "saved": false})))
}
