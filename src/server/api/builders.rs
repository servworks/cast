use crate::server::core::builder::Builder;
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post, put},
};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use serde::Deserialize;
use serde_json::{Value, json};

use super::ApiError;
use crate::server::{
    AppState, access,
    access::Identity,
    builders,
    database::entities::{builder, system_map},
    routing::{self, Choice},
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/builders", get(list).post(save))
        .route(
            "/api/v1/builders/{name}",
            get(get_one).patch(patch).delete(remove),
        )
        .route("/api/v1/builders/{name}/drain", post(drain))
        .route("/api/v1/builders/{name}/undrain", post(undrain))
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
        .route(
            "/api/v1/systems/{system}",
            put(set_system).delete(delete_system),
        )
        .route(
            "/api/v1/systems/{system}/builders/{name}",
            axum::routing::delete(delete_system_builder),
        )
}

#[derive(Default, Deserialize)]
struct IncludeQuery {
    #[serde(default)]
    include: Option<String>,
}

impl IncludeQuery {
    fn has(&self, item: &str) -> bool {
        self.include.as_deref().is_some_and(|raw| {
            raw.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case(item))
        })
    }

    fn any(&self) -> bool {
        self.include
            .as_deref()
            .is_some_and(|raw| !raw.trim().is_empty())
    }
}

async fn served(state: &AppState, name: &str) -> Result<Vec<String>, ApiError> {
    let routes = routing::load(&state.db).await?;
    Ok(builders::served(&routes, name).into_iter().collect())
}

async fn builder_json(
    state: &AppState,
    row: builder::Model,
    systems: Vec<String>,
    hidden: bool,
    include_caps: bool,
    include_policy: bool,
) -> Result<Value, ApiError> {
    let name = row.name.clone();
    let mut value = serde_json::to_value(&row).map_err(|error| ApiError::Internal(error.into()))?;
    value["systems"] =
        serde_json::to_value(systems).map_err(|error| ApiError::Internal(error.into()))?;
    if include_caps {
        value["capabilities"] = json!(crate::server::workers::capabilities(state, &name).await?);
    }
    if include_policy {
        let policy = crate::server::secrets::policy(state, &name).await?;
        let mut p = match policy {
            Some(policy) => json!({"trusted": policy.trusted, "labels": policy.labels}),
            None => json!({"trusted": false, "labels": []}),
        };
        if let Some((slots, probe)) = crate::server::ci::job_settings(state, &name).await? {
            p["slots"] = json!(slots);
            p["job_probe"] = json!(probe);
        }
        value["policy"] = p;
    }
    if hidden && let Some(fields) = value.as_object_mut() {
        for field in ["address", "user", "host_key", "last_error"] {
            fields.remove(field);
        }
    }
    Ok(value)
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
    Query(query): Query<IncludeQuery>,
) -> Result<Json<Vec<Value>>, ApiError> {
    let include_caps = query.has("capabilities");
    let include_policy = query.has("policy");
    if query.any() && (include_caps || include_policy) {
        admin(&identity, &state).await?;
    }
    let hidden = identity.hides_infrastructure(&state);
    let rows = builder::Entity::find()
        .order_by_asc(builder::Column::Name)
        .all(&state.db)
        .await?;
    let machines = builders::list(&state).await?;
    let mut values = Vec::with_capacity(rows.len());
    for row in rows {
        let systems = machines
            .iter()
            .find(|machine| machine.name == row.name)
            .map(|machine| machine.systems.iter().cloned().collect())
            .unwrap_or_default();
        values
            .push(builder_json(&state, row, systems, hidden, include_caps, include_policy).await?);
    }
    Ok(Json(values))
}

async fn get_one(
    State(state): State<AppState>,
    identity: Identity,
    Path(name): Path<String>,
    Query(query): Query<IncludeQuery>,
) -> Result<Json<Value>, ApiError> {
    let include_caps = query.has("capabilities");
    let include_policy = query.has("policy");
    if query.any() && (include_caps || include_policy) {
        admin(&identity, &state).await?;
    }
    let hidden = identity.hides_infrastructure(&state);
    let row = builder::Entity::find()
        .filter(builder::Column::Name.eq(&name))
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)?;
    let systems = served(&state, &name).await?;
    Ok(Json(
        builder_json(&state, row, systems, hidden, include_caps, include_policy).await?,
    ))
}

pub(crate) async fn save(
    State(state): State<AppState>,
    identity: Identity,
    Json(input): Json<Builder>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    admin(&identity, &state).await?;
    builders::validate(&state, &input).map_err(|error| ApiError::BadRequest(error.to_string()))?;
    let systems: Vec<String> = input.systems.iter().cloned().collect();
    let (saved, created) = builders::save_with_status(&state, input).await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let body = builder_json(&state, saved, systems, false, false, false).await?;
    Ok((status, Json(body)))
}

async fn patch(
    State(state): State<AppState>,
    identity: Identity,
    Path(name): Path<String>,
    Json(update): Json<builders::BuilderPatch>,
) -> Result<Json<Value>, ApiError> {
    admin(&identity, &state).await?;
    let saved = builders::patch(&state, &name, update)
        .await
        .map_err(|error| ApiError::BadRequest(format!("{error:#}")))?
        .ok_or(ApiError::NotFound)?;
    let systems = served(&state, &name).await?;
    Ok(Json(
        builder_json(&state, saved, systems, false, false, false).await?,
    ))
}

async fn drain(
    State(state): State<AppState>,
    identity: Identity,
    Path(name): Path<String>,
) -> Result<Json<Value>, ApiError> {
    admin(&identity, &state).await?;
    let saved = builders::set_draining(&state, &name, true)
        .await?
        .ok_or(ApiError::NotFound)?;
    let systems = served(&state, &name).await?;
    Ok(Json(
        builder_json(&state, saved, systems, false, false, false).await?,
    ))
}

async fn undrain(
    State(state): State<AppState>,
    identity: Identity,
    Path(name): Path<String>,
) -> Result<Json<Value>, ApiError> {
    admin(&identity, &state).await?;
    let saved = builders::set_draining(&state, &name, false)
        .await?
        .ok_or(ApiError::NotFound)?;
    let systems = served(&state, &name).await?;
    Ok(Json(
        builder_json(&state, saved, systems, false, false, false).await?,
    ))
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

/// Lists each system once: `builder_name` is the first choice, `builders` the whole order.
async fn systems(State(state): State<AppState>) -> Result<Json<Vec<Value>>, ApiError> {
    let routes = routing::load(&state.db).await?;
    let rows = system_map::Entity::find()
        .order_by_asc(system_map::Column::System)
        .all(&state.db)
        .await?;
    Ok(Json(
        rows.into_iter()
            .map(|row| {
                let builders = routes.get(&row.system);
                json!({
                    "id": row.id,
                    "system": row.system,
                    "builder_name": row.builder_name,
                    "builders": builders,
                })
            })
            .collect(),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SystemInput {
    #[serde(default, alias = "builder_name")]
    builder: Option<String>,
    #[serde(default)]
    builders: Option<Vec<Choice>>,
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
    let known = match (input.builder, input.builders) {
        (Some(name), None) => builders::set_system(&state, &system, &name).await?,
        (None, Some(choices)) => {
            routing::validate(&choices).map_err(|error| ApiError::BadRequest(error.to_string()))?;
            builders::set_route(&state, &system, &choices).await?
        }
        _ => {
            return Err(ApiError::BadRequest(
                "give either `builder` or `builders`".into(),
            ));
        }
    };
    if !known {
        return Err(ApiError::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_system_builder(
    State(state): State<AppState>,
    identity: Identity,
    Path((system, name)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    admin(&identity, &state).await?;
    for word in [&system, &name] {
        crate::server::core::builder::validate_word(word)
            .map_err(|error| ApiError::BadRequest(error.to_string()))?;
    }
    if !builders::remove_system(&state, &system, Some(&name)).await? {
        return Err(ApiError::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_system(
    State(state): State<AppState>,
    identity: Identity,
    Path(system): Path<String>,
) -> Result<StatusCode, ApiError> {
    admin(&identity, &state).await?;
    crate::server::core::builder::validate_word(&system)
        .map_err(|error| ApiError::BadRequest(error.to_string()))?;
    if !builders::remove_system(&state, &system, None).await? {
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
    let checked_at = crate::server::database::now();
    let outcome = builders::check(&state, &input).await;
    if let Err(error) = builders::reconcile(&state).await {
        tracing::warn!(
            error = format!("{error:#}"),
            "updating the machines file failed"
        );
    }
    Ok(Json(match outcome {
        Ok(()) => json!({"name": name, "reachable": true, "checked_at": checked_at}),
        Err(error) => json!({
            "name": name,
            "reachable": false,
            "checked_at": checked_at,
            "error": format!("{error:#}"),
        }),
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
