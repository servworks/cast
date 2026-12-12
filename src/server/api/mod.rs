use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};

pub(crate) mod builders;
pub(crate) mod control;
pub(crate) mod exec;
pub(crate) mod feed;
pub(crate) mod isolation;
mod logs;
pub(crate) mod repo_settings;
pub(crate) mod secrets;
pub(crate) mod trigger;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, IntoActiveModel, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect, Set, Statement,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::server::{
    AppState, access,
    access::Identity,
    database::{
        self,
        entities::{
            build_attempt, build_observation, builder, job, job_eval, job_reuse, publish_queue,
            repo, run, run_manifest,
        },
    },
};

pub enum ApiError {
    TooManyRequests,
    Unavailable,
    Unauthorized,
    Forbidden,
    NotFound,
    BadRequest(String),
    Conflict,
    Gone(String),
    Internal(anyhow::Error),
}

impl From<sea_orm::DbErr> for ApiError {
    fn from(error: sea_orm::DbErr) -> Self {
        if matches!(
            error.sql_err(),
            Some(sea_orm::SqlErr::UniqueConstraintViolation(_))
        ) {
            Self::Conflict
        } else {
            Self::Internal(error.into())
        }
    }
}
impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        if let Some(db_error) = error.downcast_ref::<sea_orm::DbErr>()
            && matches!(
                db_error.sql_err(),
                Some(sea_orm::SqlErr::UniqueConstraintViolation(_))
            )
        {
            return Self::Conflict;
        }
        Self::Internal(error)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code, message) = match self {
            Self::TooManyRequests => (
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_requests",
                "too many requests".into(),
            ),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                "authentication provider unavailable".into(),
            ),
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "authentication required".into(),
            ),
            Self::Forbidden => (
                StatusCode::FORBIDDEN,
                "forbidden",
                "permission denied".into(),
            ),
            Self::NotFound => (StatusCode::NOT_FOUND, "not_found", "not found".into()),
            Self::BadRequest(message) => (StatusCode::BAD_REQUEST, "bad_request", message),
            Self::Conflict => (StatusCode::CONFLICT, "conflict", "already exists".into()),
            Self::Gone(message) => (StatusCode::GONE, "gone", message),
            Self::Internal(error) => {
                tracing::error!(%error, "request failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "internal error".into(),
                )
            }
        };
        (
            status,
            Json(oath::observability::ErrorEnvelope::new(code, message)),
        )
            .into_response()
    }
}

pub fn router(state: AppState) -> Router {
    let upload_limit = state
        .config
        .cas
        .max_upload_bytes()
        .unwrap_or(256 * 1024 * 1024) as usize;
    let standard = Router::new()
        .merge(crate::server::badge::routes())
        .merge(access::routes())
        .merge(builders::routes())
        .merge(control::routes())
        .merge(logs::routes())
        .merge(trigger::routes())
        .merge(repo_settings::routes())
        .merge(isolation::routes())
        .merge(secrets::routes())
        .merge(feed::routes())
        .merge(crate::server::triggers::routes())
        .route("/health", get(health))
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .route("/api/v1/health", get(health))
        .route("/api/v1/repos", get(repos).post(add_repo))
        .route("/api/v1/repos/{owner}/{name}/runs", get(repo_runs))
        .route("/api/v1/runs", get(runs))
        .route("/api/v1/runs/{id}", get(get_run))
        .route("/api/v1/runs/{id}/jobs", get(run_jobs))
        .route("/api/v1/runs/{id}/manifests", get(run_manifests))
        .route("/api/v1/jobs/{id}/attempts", get(job_attempts))
        .route(
            "/api/v1/attempts/{id}/observations",
            get(attempt_observations),
        )
        .route(
            "/api/v1/repos/{owner}/{name}",
            get(get_repo).delete(delete_repo).patch(update_repo),
        )
        .route(
            "/api/v1/repos/{owner}/{name}/{*rest}",
            get(nested_repo_get)
                .post(nested_repo_post)
                .delete(nested_repo_delete)
                .patch(nested_repo_patch),
        )
        .layer(DefaultBodyLimit::max(1024 * 1024));

    standard
        .merge(exec::routes(upload_limit))
        .layer(middleware::from_fn_with_state(state.clone(), allowed_host))
        .with_state(state)
}

async fn allowed_host(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let trace_ctx = oath::observability::TraceContext::from_headers_or_new(request.headers());
    let host = access::single(request.headers(), "host")
        .and_then(|h| h.parse::<axum::http::uri::Authority>().ok());
    if !host.is_some_and(|h| {
        state
            .config
            .allowed_hosts
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(h.host()))
    }) {
        return ApiError::BadRequest("host is not allowed".into()).into_response();
    }
    let mut resp = next.run(request).await;
    if let Ok(tp) = axum::http::HeaderValue::from_str(&trace_ctx.to_header_value()) {
        resp.headers_mut().insert("traceparent", tp);
    }
    resp
}

async fn health() -> Json<Value> {
    Json(json!({
        "status": "ok",
        "service": "cast",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

async fn healthz() -> Json<Value> {
    Json(json!({
        "status": "ok",
        "service": "cast",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

async fn readyz(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
    let ok = state
        .db
        .execute(Statement::from_string(
            state.db.get_database_backend(),
            "SELECT 1",
        ))
        .await
        .is_ok();
    let mut checks = std::collections::BTreeMap::new();
    checks.insert("database".into(), if ok { "ok" } else { "error" }.into());
    let (ready, payload) =
        oath::observability::ReadyzResponse::new("cast", env!("CARGO_PKG_VERSION"), checks);
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        Json(serde_json::to_value(payload).unwrap_or_else(|_| json!({"status": "degraded"}))),
    )
}

async fn metrics(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    identity: Identity,
) -> Result<Response, ApiError> {
    let is_loopback = oath::observability::is_direct_loopback(identity.peer, &headers);
    let is_admin = identity.allows(None, crate::server::token::Permission::Admin);
    if !is_loopback && !is_admin {
        return Err(if identity.signed_in() {
            ApiError::Forbidden
        } else {
            ApiError::Unauthorized
        });
    }

    let repos_total = repo::Entity::find()
        .filter(repo::Column::Id.ne(exec::ADHOC_REPO_ID))
        .count(&state.reader)
        .await?;
    let repos_enabled = repo::Entity::find()
        .filter(repo::Column::Id.ne(exec::ADHOC_REPO_ID))
        .filter(repo::Column::Enabled.eq(true))
        .count(&state.reader)
        .await?;
    let builders_total = builder::Entity::find().count(&state.reader).await?;
    let builders_enabled = builder::Entity::find()
        .filter(builder::Column::Enabled.eq(true))
        .count(&state.reader)
        .await?;
    let publish_pending = publish_queue::Entity::find()
        .filter(publish_queue::Column::Status.is_in(["queued", "uploading", "post-build"]))
        .count(&state.reader)
        .await?;

    let mut out = String::new();
    out.push_str("# HELP cast_build_info Cast server build metadata.\n");
    out.push_str("# TYPE cast_build_info gauge\n");
    out.push_str(&format!(
        "cast_build_info{{version=\"{}\"}} 1\n",
        env!("CARGO_PKG_VERSION")
    ));
    out.push_str("# HELP cast_repos_total Registered repositories.\n");
    out.push_str("# TYPE cast_repos_total gauge\n");
    out.push_str(&format!("cast_repos_total {repos_total}\n"));
    out.push_str("# HELP cast_repos_enabled Enabled repositories.\n");
    out.push_str("# TYPE cast_repos_enabled gauge\n");
    out.push_str(&format!("cast_repos_enabled {repos_enabled}\n"));
    out.push_str("# HELP cast_builders_total Registered builders.\n");
    out.push_str("# TYPE cast_builders_total gauge\n");
    out.push_str(&format!("cast_builders_total {builders_total}\n"));
    out.push_str("# HELP cast_builders_enabled Enabled builders.\n");
    out.push_str("# TYPE cast_builders_enabled gauge\n");
    out.push_str(&format!("cast_builders_enabled {builders_enabled}\n"));
    out.push_str("# HELP cast_publish_queue_pending Pending publication queue entries.\n");
    out.push_str("# TYPE cast_publish_queue_pending gauge\n");
    out.push_str(&format!("cast_publish_queue_pending {publish_pending}\n"));
    out.push_str("# HELP cast_s3_storage_configured Whether external S3 storage is configured.\n");
    out.push_str("# TYPE cast_s3_storage_configured gauge\n");
    out.push_str(&format!(
        "cast_s3_storage_configured {}\n",
        u8::from(state.s3.is_some())
    ));
    out.push_str("# HELP cast_runs_total Runs grouped by status.\n");
    out.push_str("# TYPE cast_runs_total gauge\n");
    for status in [
        "queued",
        "evaluating",
        "building",
        "succeeded",
        "failed",
        "cancelled",
    ] {
        let count = run::Entity::find()
            .filter(run::Column::Status.eq(status))
            .count(&state.reader)
            .await?;
        out.push_str(&format!("cast_runs_total{{status=\"{status}\"}} {count}\n"));
    }
    out.push_str("# HELP cast_jobs_total Jobs grouped by status.\n");
    out.push_str("# TYPE cast_jobs_total gauge\n");
    for status in [
        "queued",
        "building",
        "succeeded",
        "cached",
        "failed",
        "cancelled",
        "skipped",
        "interrupted",
        "unneeded",
    ] {
        let count = job::Entity::find()
            .filter(job::Column::Status.eq(status))
            .count(&state.reader)
            .await?;
        out.push_str(&format!("cast_jobs_total{{status=\"{status}\"}} {count}\n"));
    }

    Ok((
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        out,
    )
        .into_response())
}

fn public_repo(
    state: &AppState,
    identity: &Identity,
    repo: repo::Model,
) -> Result<Value, ApiError> {
    let mut value = serde_json::to_value(repo).map_err(|error| ApiError::Internal(error.into()))?;
    if identity.hides_infrastructure(state)
        && let Some(fields) = value.as_object_mut()
    {
        fields.remove("added_by");
        fields.remove("credentials_ref");
    }
    Ok(value)
}

async fn repos(
    State(state): State<AppState>,
    identity: Identity,
) -> Result<Json<Vec<Value>>, ApiError> {
    repo::Entity::find()
        .filter(repo::Column::Id.ne(exec::ADHOC_REPO_ID))
        .order_by_asc(repo::Column::Owner)
        .order_by_asc(repo::Column::Name)
        .all(&state.reader)
        .await?
        .into_iter()
        .map(|repo| public_repo(&state, &identity, repo))
        .collect::<Result<_, _>>()
        .map(Json)
}

#[derive(Default, Deserialize)]
struct RunQuery {
    branch: Option<String>,
}

async fn runs(
    State(state): State<AppState>,
    Query(query): Query<RunQuery>,
) -> Result<Json<Vec<run::Model>>, ApiError> {
    let mut select = run::Entity::find().filter(run::Column::RepoId.ne(exec::ADHOC_REPO_ID));
    if let Some(branch) = query.branch {
        select = select.filter(run::Column::Branch.eq(branch));
    }
    Ok(Json(
        select
            .order_by_desc(run::Column::CreatedAt)
            .limit(100)
            .all(&state.reader)
            .await?,
    ))
}

async fn repo_runs(
    State(state): State<AppState>,
    Path((owner, name)): Path<(String, String)>,
    Query(query): Query<RunQuery>,
) -> Result<Json<Vec<run::Model>>, ApiError> {
    repo_runs_inner(state, owner, name, query).await
}

async fn repo_runs_inner(
    state: AppState,
    owner: String,
    name: String,
    query: RunQuery,
) -> Result<Json<Vec<run::Model>>, ApiError> {
    if owner == exec::ADHOC_REPO_OWNER {
        return Err(ApiError::NotFound);
    }
    let repo = database::find_repo(&state.reader, &owner, &name)
        .await?
        .ok_or(ApiError::NotFound)?;
    if repo.id == exec::ADHOC_REPO_ID {
        return Err(ApiError::NotFound);
    }
    let mut select = run::Entity::find().filter(run::Column::RepoId.eq(repo.id));
    if let Some(branch) = query.branch {
        select = select.filter(run::Column::Branch.eq(branch));
    }
    Ok(Json(
        select
            .order_by_desc(run::Column::CreatedAt)
            .limit(100)
            .all(&state.reader)
            .await?,
    ))
}

async fn get_run(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    exec::check_adhoc_access(&state, &identity, &id).await?;
    let record = run::Entity::find_by_id(&id)
        .one(&state.reader)
        .await?
        .ok_or(ApiError::NotFound)?;
    let mut value = serde_json::to_value(record).map_err(|e| ApiError::Internal(e.into()))?;
    if let Some(event) = crate::server::rules::event(&state, &id).await? {
        value["trigger"] = json!({"kind":event.kind, "tag":event.tag, "manual":event.manual,
            "source":event.source, "policy_commit":event.policy_commit});
    }
    Ok(Json(value))
}

async fn run_manifests(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    exec::check_adhoc_access(&state, &identity, &id).await?;
    if run::Entity::find_by_id(&id)
        .one(&state.reader)
        .await?
        .is_none()
    {
        return Err(ApiError::NotFound);
    }
    let rows = run_manifest::Entity::find()
        .filter(run_manifest::Column::RunId.eq(id))
        .order_by_desc(run_manifest::Column::CreatedAt)
        .order_by_desc(run_manifest::Column::Id)
        .all(&state.reader)
        .await?;
    Ok(Json(json!(rows)))
}

async fn job_attempts(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let row = job::Entity::find_by_id(&id)
        .one(&state.reader)
        .await?
        .ok_or(ApiError::NotFound)?;
    exec::check_adhoc_access(&state, &identity, &row.run_id).await?;
    let rows = build_attempt::Entity::find()
        .filter(build_attempt::Column::JobId.eq(id))
        .order_by_asc(build_attempt::Column::StartedAt)
        .order_by_asc(build_attempt::Column::Id)
        .all(&state.reader)
        .await?;
    Ok(Json(json!(rows)))
}

#[derive(Deserialize)]
struct ObservationPage {
    #[serde(default)]
    after: i64,
    #[serde(default = "observation_limit")]
    limit: u64,
}
fn observation_limit() -> u64 {
    1000
}

async fn attempt_observations(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    Query(page): Query<ObservationPage>,
) -> Result<Json<Value>, ApiError> {
    if page.after < 0 || !(1..=1000).contains(&page.limit) {
        return Err(ApiError::BadRequest("invalid observation page".into()));
    }
    let attempt = build_attempt::Entity::find_by_id(&id)
        .one(&state.reader)
        .await?
        .ok_or(ApiError::NotFound)?;
    let parent_job = job::Entity::find_by_id(&attempt.job_id)
        .one(&state.reader)
        .await?
        .ok_or(ApiError::NotFound)?;
    exec::check_adhoc_access(&state, &identity, &parent_job.run_id).await?;
    let rows = build_observation::Entity::find()
        .filter(build_observation::Column::AttemptId.eq(id))
        .filter(build_observation::Column::Sequence.gt(page.after))
        .order_by_asc(build_observation::Column::Sequence)
        .limit(page.limit)
        .all(&state.reader)
        .await?;
    Ok(Json(
        json!({"records":rows,"next_after":rows.last().map(|row| row.sequence)}),
    ))
}

async fn run_jobs(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Json<Vec<Value>>, ApiError> {
    exec::check_adhoc_access(&state, &identity, &id).await?;
    if run::Entity::find_by_id(&id)
        .one(&state.reader)
        .await?
        .is_none()
    {
        return Err(ApiError::NotFound);
    }
    let jobs = job::Entity::find()
        .filter(job::Column::RunId.eq(id))
        .order_by_asc(job::Column::Attr)
        .all(&state.reader)
        .await?;
    let metadata = job_eval::Entity::find()
        .filter(job_eval::Column::Id.is_in(jobs.iter().map(|job| job.id.clone())))
        .all(&state.reader)
        .await?
        .into_iter()
        .map(|metadata| (metadata.id.clone(), metadata))
        .collect::<std::collections::HashMap<_, _>>();
    let mut publications = std::collections::HashMap::<String, Vec<publish_queue::Model>>::new();
    let reuse = job_reuse::Entity::find()
        .filter(job_reuse::Column::Id.is_in(jobs.iter().map(|job| job.id.clone())))
        .all(&state.reader)
        .await?
        .into_iter()
        .map(|source| (source.id.clone(), source))
        .collect::<std::collections::HashMap<_, _>>();
    for publication in publish_queue::Entity::find()
        .filter(publish_queue::Column::JobId.is_in(jobs.iter().map(|job| job.id.clone())))
        .order_by_asc(publish_queue::Column::Id)
        .all(&state.reader)
        .await?
    {
        publications
            .entry(publication.job_id.clone())
            .or_default()
            .push(publication);
    }
    let result = jobs
        .into_iter()
        .map(|job| -> Result<Value, ApiError> {
            let metadata = metadata.get(&job.id);
            let warnings = metadata
                .map(|metadata| metadata.warnings.clone())
                .unwrap_or_else(|| json!([]));
            let recipe = metadata
                .and_then(|metadata| metadata.raw.get("recipe"))
                .cloned()
                .unwrap_or(Value::Null);
            let source_attr = metadata
                .and_then(|metadata| metadata.raw.get("attr"))
                .cloned()
                .unwrap_or_else(|| json!(&job.attr));
            let publications = publications.remove(&job.id).unwrap_or_default();
            let source = serde_json::to_value(reuse.get(&job.id))
                .map_err(|e| ApiError::Internal(e.into()))?;
            let mut value = serde_json::to_value(job).map_err(|e| ApiError::Internal(e.into()))?;
            value["warnings"] = warnings;
            value["recipe"] = recipe;
            value["source_attr"] = source_attr;
            value["reused_from"] = source;
            value["publications"] =
                serde_json::to_value(publications).map_err(|e| ApiError::Internal(e.into()))?;
            Ok(value)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Json(result))
}

async fn get_repo(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    get_repo_inner(state, identity, owner, name).await
}

async fn get_repo_inner(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
) -> Result<Json<Value>, ApiError> {
    if owner == exec::ADHOC_REPO_OWNER {
        return Err(ApiError::NotFound);
    }
    let repo = database::find_repo(&state.reader, &owner, &name)
        .await?
        .ok_or(ApiError::NotFound)?;
    if repo.id == exec::ADHOC_REPO_ID {
        return Err(ApiError::NotFound);
    }
    Ok(Json(public_repo(&state, &identity, repo)?))
}

pub(crate) async fn add_repo(
    State(state): State<AppState>,
    identity: Identity,
    Json(input): Json<crate::server::core::api::AddRepo>,
) -> Result<(StatusCode, Json<repo::Model>), ApiError> {
    input
        .validate()
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let scope = format!("{}/{}", input.owner, input.name);
    let claims = access::require(
        &identity,
        &state,
        Some(&scope),
        crate::server::token::Permission::Register,
    )
    .await?;
    if input.credentials_ref.is_some()
        && !identity.allows(None, crate::server::token::Permission::Admin)
    {
        return Err(ApiError::Forbidden);
    }
    Ok((
        StatusCode::CREATED,
        Json(database::add_repo(&state.db, input, &claims.sub).await?),
    ))
}

pub(crate) async fn delete_repo(
    State(state): State<AppState>,
    Path((owner, name)): Path<(String, String)>,
    identity: Identity,
) -> Result<StatusCode, ApiError> {
    delete_repo_inner(state, owner, name, identity).await
}

async fn delete_repo_inner(
    state: AppState,
    owner: String,
    name: String,
    identity: Identity,
) -> Result<StatusCode, ApiError> {
    access::require(
        &identity,
        &state,
        Some(&format!("{owner}/{name}")),
        crate::server::token::Permission::Admin,
    )
    .await?;
    if owner == exec::ADHOC_REPO_OWNER {
        return Err(ApiError::NotFound);
    }
    let repository = database::find_repo(&state.db, &owner, &name).await?;
    let Some(repository) = repository else {
        return Err(ApiError::NotFound);
    };
    if repository.id == exec::ADHOC_REPO_ID {
        return Err(ApiError::NotFound);
    }
    if !crate::server::roots::delete_repo(&state, &repository.id).await? {
        return Err(ApiError::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RepoUpdate {
    pub(crate) enabled: bool,
}

pub(crate) async fn update_repo(
    State(state): State<AppState>,
    Path((owner, name)): Path<(String, String)>,
    identity: Identity,
    Json(update): Json<RepoUpdate>,
) -> Result<Json<repo::Model>, ApiError> {
    update_repo_inner(state, owner, name, identity, update).await
}

async fn update_repo_inner(
    state: AppState,
    owner: String,
    name: String,
    identity: Identity,
    update: RepoUpdate,
) -> Result<Json<repo::Model>, ApiError> {
    access::require(
        &identity,
        &state,
        Some(&format!("{owner}/{name}")),
        crate::server::token::Permission::Admin,
    )
    .await?;
    if owner == exec::ADHOC_REPO_OWNER {
        return Err(ApiError::NotFound);
    }
    let found = database::find_repo(&state.db, &owner, &name)
        .await?
        .ok_or(ApiError::NotFound)?;
    if found.id == exec::ADHOC_REPO_ID {
        return Err(ApiError::NotFound);
    }
    let mut repo = found.into_active_model();
    repo.enabled = Set(update.enabled);
    Ok(Json(repo.update(&state.db).await?))
}

fn split_nested_repo(owner: &str, name: &str, rest: &str) -> Result<(String, String), ApiError> {
    let rest = rest.trim_matches('/');
    let full = if rest.is_empty() {
        format!("{owner}/{name}")
    } else {
        format!("{owner}/{name}/{rest}")
    };
    let (repo_owner, repo_name) = full.rsplit_once('/').ok_or(ApiError::NotFound)?;
    crate::server::core::api::validate_repo_owner(repo_owner).map_err(|_| ApiError::NotFound)?;
    crate::server::core::api::validate_repo_component(repo_name).map_err(|_| ApiError::NotFound)?;
    Ok((repo_owner.to_owned(), repo_name.to_owned()))
}

async fn nested_repo_get(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name, rest)): Path<(String, String, String)>,
    Query(query): Query<RunQuery>,
) -> Result<Response, ApiError> {
    let trimmed = rest.trim_end_matches('/');
    if let Some(prefix) = trimmed.strip_suffix("/runs") {
        let (repo_owner, repo_name) = split_nested_repo(&owner, &name, prefix)?;
        return Ok(repo_runs_inner(state, repo_owner, repo_name, query)
            .await?
            .into_response());
    }
    let (repo_owner, repo_name) = split_nested_repo(&owner, &name, trimmed)?;
    Ok(get_repo_inner(state, identity, repo_owner, repo_name)
        .await?
        .into_response())
}

async fn nested_repo_post(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name, rest)): Path<(String, String, String)>,
    body: axum::body::Body,
) -> Result<Response, ApiError> {
    let trimmed = rest.trim_end_matches('/');
    if let Some(prefix) = trimmed.strip_suffix("/triggers") {
        let (repo_owner, repo_name) = split_nested_repo(&owner, &name, prefix)?;
        return crate::server::triggers::trigger_inner(
            state, identity, repo_owner, repo_name, body,
        )
        .await;
    }
    if let Some(prefix) = trimmed.strip_suffix("/trigger") {
        let (repo_owner, repo_name) = split_nested_repo(&owner, &name, prefix)?;
        return Ok(trigger::start(state, identity, repo_owner, repo_name, None)
            .await?
            .into_response());
    }
    if let Some(prefix) = trimmed.strip_suffix("/dispatch") {
        let (repo_owner, repo_name) = split_nested_repo(&owner, &name, prefix)?;
        let bytes = axum::body::to_bytes(body, 64 * 1024)
            .await
            .map_err(|_| ApiError::BadRequest("invalid dispatch body".into()))?;
        let dispatch: trigger::Dispatch = serde_json::from_slice(&bytes)
            .map_err(|e| ApiError::BadRequest(format!("invalid dispatch body: {e}")))?;
        return Ok(trigger::start(
            state,
            identity,
            repo_owner,
            repo_name,
            Some(dispatch.inputs),
        )
        .await?
        .into_response());
    }
    Err(ApiError::NotFound)
}

async fn nested_repo_delete(
    State(state): State<AppState>,
    Path((owner, name, rest)): Path<(String, String, String)>,
    identity: Identity,
) -> Result<StatusCode, ApiError> {
    let (repo_owner, repo_name) = split_nested_repo(&owner, &name, &rest)?;
    delete_repo_inner(state, repo_owner, repo_name, identity).await
}

async fn nested_repo_patch(
    State(state): State<AppState>,
    Path((owner, name, rest)): Path<(String, String, String)>,
    identity: Identity,
    Json(update): Json<RepoUpdate>,
) -> Result<Json<repo::Model>, ApiError> {
    let (repo_owner, repo_name) = split_nested_repo(&owner, &name, &rest)?;
    update_repo_inner(state, repo_owner, repo_name, identity, update).await
}
