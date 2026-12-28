use std::collections::{BTreeMap, HashMap};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderValue, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};

pub(crate) mod admin_api;
pub(crate) mod builders;
pub(crate) mod catalog;
pub(crate) mod control;
pub(crate) mod exec;
pub use exec::InlineExecSpec;
pub(crate) mod feed;
pub(crate) mod isolation;
mod logs;
pub(crate) mod observability;
pub(crate) mod provenance;
pub(crate) mod repo_settings;
pub(crate) mod schema;
pub(crate) mod secrets;
pub(crate) mod trigger;
pub(crate) mod webhooks;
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
            build_attempt, build_observation, builder, job, job_eval, job_reuse,
            provenance as provenance_entity, publish_queue, repo,
            repo_settings as repo_settings_entity, run, run_event, run_manifest,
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
    ConflictMessage(String),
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
            Self::ConflictMessage(message) => (StatusCode::CONFLICT, "conflict", message),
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
        .merge(admin_api::routes())
        .merge(builders::routes())
        .merge(catalog::routes())
        .merge(control::routes())
        .merge(logs::routes())
        .merge(observability::routes())
        .merge(provenance::routes())
        .merge(trigger::routes())
        .merge(repo_settings::routes())
        .merge(isolation::routes())
        .merge(schema::routes())
        .merge(secrets::routes())
        .merge(feed::routes())
        .merge(webhooks::routes())
        .merge(crate::server::triggers::routes())
        .route("/health", get(health))
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .route("/api/v1/health", get(health))
        .route("/api/v1/repos", get(repos).post(add_repo))
        .route("/api/v1/repos/{owner}/{name}/runs", get(repo_runs))
        .route("/api/v1/runs", get(runs))
        .route("/api/v1/runs/compare", get(compare_runs))
        .route("/api/v1/runs/{id}", get(get_run))
        .route("/api/v1/runs/{id}/jobs", get(run_jobs))
        .route("/api/v1/runs/{id}/manifests", get(run_manifests))
        .route("/api/v1/jobs/{id}", get(get_job))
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
                .put(nested_repo_put)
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

    let jobs_cached = job::Entity::find()
        .filter(
            sea_orm::Condition::any()
                .add(job::Column::Status.eq("cached"))
                .add(job::Column::CacheStatus.is_in(["cached", "local"])),
        )
        .count(&state.reader)
        .await?;
    let jobs_reused = job_reuse::Entity::find().count(&state.reader).await?;
    out.push_str("# HELP cast_jobs_cached_total Jobs served from Nix cache.\n");
    out.push_str("# TYPE cast_jobs_cached_total counter\n");
    out.push_str(&format!("cast_jobs_cached_total {jobs_cached}\n"));
    out.push_str("# HELP cast_jobs_reused_total Jobs reusing previous build results.\n");
    out.push_str("# TYPE cast_jobs_reused_total counter\n");
    out.push_str(&format!("cast_jobs_reused_total {jobs_reused}\n"));

    let eval_depth = run::Entity::find()
        .filter(run::Column::Status.is_in(["queued", "evaluating"]))
        .count(&state.reader)
        .await?;
    let build_depth = job::Entity::find()
        .filter(job::Column::Status.is_in(["queued", "building"]))
        .count(&state.reader)
        .await?;
    out.push_str("# HELP cast_queue_depth Current queue depth by pipeline stage.\n");
    out.push_str("# TYPE cast_queue_depth gauge\n");
    out.push_str(&format!(
        "cast_queue_depth{{stage=\"eval\"}} {eval_depth}\n"
    ));
    out.push_str(&format!(
        "cast_queue_depth{{stage=\"build\"}} {build_depth}\n"
    ));
    out.push_str(&format!(
        "cast_queue_depth{{stage=\"publish\"}} {publish_pending}\n"
    ));

    let duration_pairs: Vec<(Option<i64>, Option<i64>)> = job::Entity::find()
        .select_only()
        .columns([job::Column::StartedAt, job::Column::FinishedAt])
        .filter(job::Column::StartedAt.is_not_null())
        .filter(job::Column::FinishedAt.is_not_null())
        .into_tuple()
        .all(&state.reader)
        .await?;
    let mut durations: Vec<i64> = duration_pairs
        .into_iter()
        .filter_map(|(s, f)| match (s, f) {
            (Some(s), Some(f)) if f >= s => Some(f - s),
            _ => None,
        })
        .collect();
    durations.sort_unstable();
    let dur_count = durations.len();
    let dur_sum_secs: f64 = durations.iter().map(|ms| *ms as f64 / 1000.0).sum();
    let p50_secs = observability::percentile(&durations, 50.0).unwrap_or(0) as f64 / 1000.0;
    let p95_secs = observability::percentile(&durations, 95.0).unwrap_or(0) as f64 / 1000.0;
    out.push_str(
        "# HELP cast_job_duration_seconds Finished job build duration summary in seconds.\n",
    );
    out.push_str("# TYPE cast_job_duration_seconds summary\n");
    out.push_str(&format!(
        "cast_job_duration_seconds{{quantile=\"0.5\"}} {p50_secs:.6}\n"
    ));
    out.push_str(&format!(
        "cast_job_duration_seconds{{quantile=\"0.95\"}} {p95_secs:.6}\n"
    ));
    out.push_str(&format!(
        "cast_job_duration_seconds_sum {dur_sum_secs:.6}\n"
    ));
    out.push_str(&format!("cast_job_duration_seconds_count {dur_count}\n"));

    let all_builders = builder::Entity::find()
        .order_by_asc(builder::Column::Name)
        .all(&state.reader)
        .await?;
    let building_jobs: Vec<Option<String>> = job::Entity::find()
        .select_only()
        .column(job::Column::Builder)
        .filter(job::Column::Status.eq("building"))
        .into_tuple()
        .all(&state.reader)
        .await?;
    let mut active_counts: HashMap<String, usize> = HashMap::new();
    for b in building_jobs.into_iter().flatten() {
        *active_counts.entry(b).or_default() += 1;
    }
    out.push_str(
        "# HELP cast_builder_reachable Whether a builder passed its latest health check.\n",
    );
    out.push_str("# TYPE cast_builder_reachable gauge\n");
    for b in &all_builders {
        let escaped = b.name.replace('\\', "\\\\").replace('"', "\\\"");
        let reachable = u8::from(b.last_check.is_some() && b.last_error.is_none());
        out.push_str(&format!(
            "cast_builder_reachable{{builder=\"{escaped}\"}} {reachable}\n"
        ));
    }
    out.push_str(
        "# HELP cast_builder_active_jobs Currently running jobs assigned to each builder.\n",
    );
    out.push_str("# TYPE cast_builder_active_jobs gauge\n");
    for b in &all_builders {
        let escaped = b.name.replace('\\', "\\\\").replace('"', "\\\"");
        let active = active_counts.get(&b.name).copied().unwrap_or(0);
        out.push_str(&format!(
            "cast_builder_active_jobs{{builder=\"{escaped}\"}} {active}\n"
        ));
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

pub(crate) fn can_read_repo(identity: &Identity, repo: &repo::Model) -> bool {
    if !repo.private {
        return true;
    }
    if !identity.signed_in() {
        return false;
    }
    if identity.claims.is_none() {
        return true;
    }
    let scope = format!("{}/{}", repo.owner, repo.name);
    identity.allows(Some(&scope), crate::server::token::Permission::Read)
}

pub(crate) fn require_repo_read(identity: &Identity, repo: &repo::Model) -> Result<(), ApiError> {
    if can_read_repo(identity, repo) {
        return Ok(());
    }
    if identity.signed_in() {
        Err(ApiError::Forbidden)
    } else {
        Err(ApiError::Unauthorized)
    }
}

pub(crate) async fn load_visible_run(
    state: &AppState,
    identity: &Identity,
    id: &str,
) -> Result<run::Model, ApiError> {
    let is_adhoc = exec::check_adhoc_access(state, identity, id).await?;
    let record = run::Entity::find_by_id(id)
        .one(&state.reader)
        .await?
        .ok_or(ApiError::NotFound)?;
    if !is_adhoc && record.repo_id != exec::ADHOC_REPO_ID {
        let repository = repo::Entity::find_by_id(&record.repo_id)
            .one(&state.reader)
            .await?
            .ok_or(ApiError::NotFound)?;
        require_repo_read(identity, &repository)?;
    }
    Ok(record)
}

pub(crate) async fn load_visible_job(
    state: &AppState,
    identity: &Identity,
    id: &str,
) -> Result<job::Model, ApiError> {
    let row = job::Entity::find_by_id(id)
        .one(&state.reader)
        .await?
        .ok_or(ApiError::NotFound)?;
    load_visible_run(state, identity, &row.run_id).await?;
    Ok(row)
}

fn paginated_response<T: serde::Serialize>(
    items: Vec<T>,
    total: usize,
    limit: usize,
    offset: usize,
    envelope: bool,
) -> Result<Response, ApiError> {
    let has_more = offset.saturating_add(items.len()) < total;
    let mut response = if envelope {
        Json(json!({
            "items": items,
            "total": total,
            "limit": limit,
            "offset": offset,
            "has_more": has_more,
        }))
        .into_response()
    } else {
        Json(items).into_response()
    };
    let headers = response.headers_mut();
    for (name, val) in [
        ("x-total-count", total.to_string()),
        ("x-limit", limit.to_string()),
        ("x-offset", offset.to_string()),
        ("x-has-more", has_more.to_string()),
    ] {
        if let Ok(hv) = HeaderValue::from_str(&val) {
            headers.insert(name, hv);
        }
    }
    Ok(response)
}

fn parse_semver_key(raw: &str) -> Option<(u64, u64, u64, bool, String)> {
    let stripped = raw.strip_prefix("refs/tags/").unwrap_or(raw);
    let stripped = stripped
        .strip_prefix('v')
        .or_else(|| stripped.strip_prefix('V'))
        .unwrap_or(stripped);
    let (core, rest) = match stripped.split_once(['-', '+']) {
        Some((c, r)) => (c, Some(r)),
        None => (stripped, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = match parts.next() {
        Some(p) => p.parse::<u64>().ok()?,
        None => 0,
    };
    let patch = match parts.next() {
        Some(p) => p.parse::<u64>().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    let is_stable = rest.is_none() || stripped.contains('+') && !stripped.contains('-');
    let pre = rest.unwrap_or("").to_owned();
    Some((major, minor, patch, is_stable, pre))
}

fn compare_tags_desc(a: &str, b: &str) -> std::cmp::Ordering {
    match (parse_semver_key(a), parse_semver_key(b)) {
        (Some(ka), Some(kb)) => kb.cmp(&ka).then_with(|| b.cmp(a)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => b.cmp(a),
    }
}

async fn load_repo_tags_map(
    state: &AppState,
    repo_ids: &[String],
) -> Result<HashMap<String, BTreeMap<String, String>>, ApiError> {
    if repo_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = repo_settings_entity::Entity::find()
        .filter(repo_settings_entity::Column::Id.is_in(repo_ids.to_vec()))
        .all(&state.reader)
        .await?;
    let mut out = HashMap::new();
    for row in rows {
        if let Ok(refs) = serde_json::from_value::<crate::server::core::git::References>(row.refs)
            && !refs.tags.is_empty()
        {
            out.insert(row.id, refs.tags);
        }
    }
    Ok(out)
}

fn latest_tag_from_map(tags: &BTreeMap<String, String>) -> Option<String> {
    let mut names: Vec<&str> = tags.keys().map(String::as_str).collect();
    names.sort_by(|a, b| compare_tags_desc(a, b));
    names.first().map(|s| (*s).to_owned())
}

async fn enrich_runs(state: &AppState, runs: Vec<run::Model>) -> Result<Vec<Value>, ApiError> {
    if runs.is_empty() {
        return Ok(Vec::new());
    }
    let run_ids: Vec<String> = runs.iter().map(|r| r.id.clone()).collect();
    let mut repo_ids: Vec<String> = runs.iter().map(|r| r.repo_id.clone()).collect();
    repo_ids.sort();
    repo_ids.dedup();

    let events: HashMap<String, crate::server::rules::Event> = run_event::Entity::find()
        .filter(run_event::Column::Id.is_in(run_ids))
        .all(&state.reader)
        .await?
        .into_iter()
        .filter_map(|row| {
            serde_json::from_value::<crate::server::rules::Event>(row.context)
                .ok()
                .map(|ev| (row.id, ev))
        })
        .collect();
    let repo_tags = load_repo_tags_map(state, &repo_ids).await?;

    let mut out = Vec::with_capacity(runs.len());
    for record in runs {
        let ev = events.get(&record.id);
        let mut matched_tags: Vec<String> = repo_tags
            .get(&record.repo_id)
            .map(|tags| {
                tags.iter()
                    .filter(|(_, oid)| oid.as_str() == record.commit.as_str())
                    .map(|(name, _)| name.strip_prefix("refs/tags/").unwrap_or(name).to_owned())
                    .collect()
            })
            .unwrap_or_default();

        let explicit_tag = ev
            .and_then(|e| e.tag.as_deref())
            .map(|t| t.strip_prefix("refs/tags/").unwrap_or(t))
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                record
                    .branch
                    .strip_prefix("refs/tags/")
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned)
            });

        if let Some(ref t) = explicit_tag
            && !matched_tags.iter().any(|x| x == t)
        {
            matched_tags.push(t.clone());
        }
        matched_tags.sort_by(|a, b| compare_tags_desc(a, b));
        matched_tags.dedup();

        let primary_tag = explicit_tag.or_else(|| matched_tags.first().cloned());

        let mut value =
            serde_json::to_value(record).map_err(|error| ApiError::Internal(error.into()))?;
        if let Some(tag) = primary_tag {
            value["tag"] = json!(tag);
        }
        if !matched_tags.is_empty() {
            value["tags"] = json!(matched_tags);
        }
        if let Some(event) = ev {
            value["trigger"] = json!({
                "kind": event.kind,
                "tag": event.tag,
                "manual": event.manual,
                "source": event.source,
                "policy_commit": event.policy_commit,
            });
        }
        out.push(value);
    }
    Ok(out)
}

fn public_repo(
    state: &AppState,
    identity: &Identity,
    repo: repo::Model,
    latest_tag: Option<String>,
) -> Result<Value, ApiError> {
    let mut value = serde_json::to_value(repo).map_err(|error| ApiError::Internal(error.into()))?;
    if let Some(tag) = latest_tag {
        value["latest_tag"] = json!(tag);
    }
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
    let visible: Vec<repo::Model> = repo::Entity::find()
        .filter(repo::Column::Id.ne(exec::ADHOC_REPO_ID))
        .order_by_asc(repo::Column::Owner)
        .order_by_asc(repo::Column::Name)
        .all(&state.reader)
        .await?
        .into_iter()
        .filter(|repo| can_read_repo(&identity, repo))
        .collect();
    let repo_ids: Vec<String> = visible.iter().map(|r| r.id.clone()).collect();
    let tags_map = load_repo_tags_map(&state, &repo_ids).await?;
    visible
        .into_iter()
        .map(|repo| {
            let latest = tags_map.get(&repo.id).and_then(latest_tag_from_map);
            public_repo(&state, &identity, repo, latest)
        })
        .collect::<Result<_, _>>()
        .map(Json)
}

#[derive(Default, Deserialize)]
struct RunQuery {
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    commit: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    since: Option<i64>,
    #[serde(default)]
    until: Option<i64>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    envelope: Option<bool>,
}

async fn query_runs(
    state: &AppState,
    identity: &Identity,
    scoped_repo: Option<repo::Model>,
    query: RunQuery,
) -> Result<Response, ApiError> {
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let offset = query.offset.unwrap_or(0);
    let envelope = query.envelope.unwrap_or(false);

    let mut select = run::Entity::find().filter(run::Column::RepoId.ne(exec::ADHOC_REPO_ID));
    if let Some(repository) = scoped_repo {
        require_repo_read(identity, &repository)?;
        select = select.filter(run::Column::RepoId.eq(repository.id));
    } else if let Some(ref repo_filter) = query.repo {
        let (owner, name) = repo_filter
            .rsplit_once('/')
            .ok_or_else(|| ApiError::BadRequest("repo filter must be OWNER/NAME".into()))?;
        let Some(repository) = database::find_repo(&state.reader, owner, name).await? else {
            return paginated_response(Vec::<run::Model>::new(), 0, limit, offset, envelope);
        };
        if !can_read_repo(identity, &repository) {
            return paginated_response(Vec::<run::Model>::new(), 0, limit, offset, envelope);
        }
        select = select.filter(run::Column::RepoId.eq(repository.id));
    } else {
        let visible_repo_ids: Vec<String> = repo::Entity::find()
            .filter(repo::Column::Id.ne(exec::ADHOC_REPO_ID))
            .all(&state.reader)
            .await?
            .into_iter()
            .filter(|r| can_read_repo(identity, r))
            .map(|r| r.id)
            .collect();
        if visible_repo_ids.is_empty() {
            return paginated_response(Vec::<run::Model>::new(), 0, limit, offset, envelope);
        }
        select = select.filter(run::Column::RepoId.is_in(visible_repo_ids));
    }

    if let Some(branch) = &query.branch {
        select = select.filter(run::Column::Branch.eq(branch));
    }
    if let Some(status) = &query.status {
        select = select.filter(run::Column::Status.eq(status));
    }
    if let Some(commit) = &query.commit {
        select = select.filter(run::Column::Commit.eq(commit));
    }
    if let Some(since) = query.since {
        select = select.filter(run::Column::CreatedAt.gte(since));
    }
    if let Some(until) = query.until {
        select = select.filter(run::Column::CreatedAt.lte(until));
    }

    let needs_event_filter = query.tag.is_some() || query.kind.is_some();
    if !needs_event_filter {
        let total = select.clone().count(&state.reader).await? as usize;
        let page = select
            .order_by_desc(run::Column::CreatedAt)
            .order_by_desc(run::Column::Id)
            .offset(offset as u64)
            .limit(limit as u64)
            .all(&state.reader)
            .await?;
        let enriched = enrich_runs(state, page).await?;
        return paginated_response(enriched, total, limit, offset, envelope);
    }

    let candidates = select
        .order_by_desc(run::Column::CreatedAt)
        .order_by_desc(run::Column::Id)
        .all(&state.reader)
        .await?;
    let events: HashMap<String, crate::server::rules::Event> = if candidates.is_empty() {
        HashMap::new()
    } else {
        run_event::Entity::find()
            .filter(run_event::Column::Id.is_in(candidates.iter().map(|r| r.id.clone())))
            .all(&state.reader)
            .await?
            .into_iter()
            .filter_map(|row| {
                serde_json::from_value::<crate::server::rules::Event>(row.context)
                    .ok()
                    .map(|ev| (row.id, ev))
            })
            .collect()
    };
    let filtered: Vec<run::Model> = candidates
        .into_iter()
        .filter(|r| {
            let ev = events.get(&r.id);
            if let Some(want_kind) = &query.kind {
                let actual = ev.map(|e| e.kind.as_str()).unwrap_or("push");
                if actual != want_kind {
                    return false;
                }
            }
            if let Some(want_tag) = &query.tag {
                let want_clean = want_tag.strip_prefix("refs/tags/").unwrap_or(want_tag);
                let ev_match = ev.and_then(|e| e.tag.as_deref()).is_some_and(|t| {
                    t == want_tag || t.strip_prefix("refs/tags/").unwrap_or(t) == want_clean
                });
                let branch_match =
                    r.branch == format!("refs/tags/{want_clean}") || r.branch == *want_tag;
                if !ev_match && !branch_match {
                    return false;
                }
            }
            true
        })
        .collect();
    let total = filtered.len();
    let page: Vec<run::Model> = filtered.into_iter().skip(offset).take(limit).collect();
    let enriched = enrich_runs(state, page).await?;
    paginated_response(enriched, total, limit, offset, envelope)
}

async fn runs(
    State(state): State<AppState>,
    identity: Identity,
    Query(query): Query<RunQuery>,
) -> Result<Response, ApiError> {
    query_runs(&state, &identity, None, query).await
}

async fn repo_runs(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
    Query(query): Query<RunQuery>,
) -> Result<Response, ApiError> {
    repo_runs_inner(state, identity, owner, name, query).await
}

async fn repo_runs_inner(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
    query: RunQuery,
) -> Result<Response, ApiError> {
    if owner == exec::ADHOC_REPO_OWNER {
        return Err(ApiError::NotFound);
    }
    let repo = database::find_repo(&state.reader, &owner, &name)
        .await?
        .ok_or(ApiError::NotFound)?;
    if repo.id == exec::ADHOC_REPO_ID {
        return Err(ApiError::NotFound);
    }
    query_runs(&state, &identity, Some(repo), query).await
}

async fn get_run(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let record = load_visible_run(&state, &identity, &id).await?;
    let mut enriched = enrich_runs(&state, vec![record]).await?;
    let value = enriched.pop().ok_or_else(|| {
        ApiError::Internal(anyhow::anyhow!("run enrichment produced empty result"))
    })?;
    Ok(Json(value))
}

#[derive(Deserialize)]
struct CompareQuery {
    from: String,
    to: String,
}

fn is_passing_status(status: &str) -> bool {
    matches!(status, "succeeded" | "cached")
}

fn is_failing_status(status: &str) -> bool {
    matches!(status, "failed" | "cancelled" | "interrupted")
}

async fn compare_runs(
    State(state): State<AppState>,
    identity: Identity,
    Query(query): Query<CompareQuery>,
) -> Result<Json<Value>, ApiError> {
    let from_run = load_visible_run(&state, &identity, &query.from).await?;
    let to_run = load_visible_run(&state, &identity, &query.to).await?;
    let from_jobs: BTreeMap<String, job::Model> = job::Entity::find()
        .filter(job::Column::RunId.eq(&from_run.id))
        .all(&state.reader)
        .await?
        .into_iter()
        .map(|j| (j.attr.clone(), j))
        .collect();
    let to_jobs: BTreeMap<String, job::Model> = job::Entity::find()
        .filter(job::Column::RunId.eq(&to_run.id))
        .all(&state.reader)
        .await?
        .into_iter()
        .map(|j| (j.attr.clone(), j))
        .collect();

    let all_attrs: std::collections::BTreeSet<String> =
        from_jobs.keys().chain(to_jobs.keys()).cloned().collect();
    let mut regressions = 0usize;
    let mut fixes = 0usize;
    let mut unchanged = 0usize;
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut still_failing = 0usize;
    let mut diffs = Vec::with_capacity(all_attrs.len());

    let duration_of = |j: &job::Model| match (j.started_at, j.finished_at) {
        (Some(s), Some(f)) => Some(f.saturating_sub(s)),
        _ => None,
    };

    for attr in all_attrs {
        let from_j = from_jobs.get(&attr);
        let to_j = to_jobs.get(&attr);
        let from_dur = from_j.and_then(duration_of);
        let to_dur = to_j.and_then(duration_of);
        let delta_ms = match (from_dur, to_dur) {
            (Some(a), Some(b)) => Some(b - a),
            _ => None,
        };
        let change = match (from_j, to_j) {
            (None, Some(_)) => {
                added += 1;
                "added"
            }
            (Some(_), None) => {
                removed += 1;
                "removed"
            }
            (Some(a), Some(b)) => {
                if is_passing_status(&a.status) && is_failing_status(&b.status) {
                    regressions += 1;
                    "regression"
                } else if is_failing_status(&a.status) && is_passing_status(&b.status) {
                    fixes += 1;
                    "fix"
                } else if is_failing_status(&a.status) && is_failing_status(&b.status) {
                    still_failing += 1;
                    "still_failing"
                } else if a.status == b.status {
                    unchanged += 1;
                    "unchanged"
                } else {
                    "changed"
                }
            }
            (None, None) => unreachable!(),
        };
        diffs.push(json!({
            "attr": attr,
            "system": to_j.or(from_j).map(|j| j.system.as_str()),
            "change": change,
            "from_job_id": from_j.map(|j| j.id.as_str()),
            "to_job_id": to_j.map(|j| j.id.as_str()),
            "from_status": from_j.map(|j| j.status.as_str()),
            "to_status": to_j.map(|j| j.status.as_str()),
            "from_duration_ms": from_dur,
            "to_duration_ms": to_dur,
            "duration_delta_ms": delta_ms,
        }));
    }

    let from_manifest = run_manifest::Entity::find()
        .filter(run_manifest::Column::RunId.eq(&from_run.id))
        .order_by_desc(run_manifest::Column::CreatedAt)
        .order_by_desc(run_manifest::Column::Id)
        .one(&state.reader)
        .await?;
    let to_manifest = run_manifest::Entity::find()
        .filter(run_manifest::Column::RunId.eq(&to_run.id))
        .order_by_desc(run_manifest::Column::CreatedAt)
        .order_by_desc(run_manifest::Column::Id)
        .one(&state.reader)
        .await?;
    let from_inputs = from_manifest
        .as_ref()
        .map(|m| crate::server::manifests::extract_manifest_flake_inputs(&m.content))
        .unwrap_or_default();
    let to_inputs = to_manifest
        .as_ref()
        .map(|m| crate::server::manifests::extract_manifest_flake_inputs(&m.content))
        .unwrap_or_default();
    let flake_inputs = crate::server::manifests::diff_flake_inputs(&from_inputs, &to_inputs);

    Ok(Json(json!({
        "from": {
            "id": from_run.id,
            "repo_id": from_run.repo_id,
            "branch": from_run.branch,
            "commit": from_run.commit,
            "status": from_run.status,
            "run_number": from_run.run_number,
            "attempt": from_run.attempt,
            "created_at": from_run.created_at,
            "finished_at": from_run.finished_at,
        },
        "to": {
            "id": to_run.id,
            "repo_id": to_run.repo_id,
            "branch": to_run.branch,
            "commit": to_run.commit,
            "status": to_run.status,
            "run_number": to_run.run_number,
            "attempt": to_run.attempt,
            "created_at": to_run.created_at,
            "finished_at": to_run.finished_at,
        },
        "summary": {
            "regressions": regressions,
            "fixes": fixes,
            "still_failing": still_failing,
            "unchanged": unchanged,
            "added": added,
            "removed": removed,
        },
        "jobs": diffs,
        "flake_inputs": flake_inputs,
    })))
}

async fn run_manifests(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    load_visible_run(&state, &identity, &id).await?;
    let rows = run_manifest::Entity::find()
        .filter(run_manifest::Column::RunId.eq(id))
        .order_by_desc(run_manifest::Column::CreatedAt)
        .order_by_desc(run_manifest::Column::Id)
        .all(&state.reader)
        .await?;
    Ok(Json(json!(rows)))
}

async fn get_job(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let row = load_visible_job(&state, &identity, &id).await?;
    let metadata = job_eval::Entity::find_by_id(&id).one(&state.reader).await?;
    let reuse = job_reuse::Entity::find_by_id(&id)
        .one(&state.reader)
        .await?;
    let attempts = build_attempt::Entity::find()
        .filter(build_attempt::Column::JobId.eq(&id))
        .order_by_asc(build_attempt::Column::StartedAt)
        .order_by_asc(build_attempt::Column::Id)
        .all(&state.reader)
        .await?;
    let publications = publish_queue::Entity::find()
        .filter(publish_queue::Column::JobId.eq(&id))
        .order_by_asc(publish_queue::Column::Id)
        .all(&state.reader)
        .await?;
    let artifacts = if let Some(job_name) = crate::server::ci::job_name(&row.attr) {
        crate::server::ci::artifact_index_or_s3(&state, &row.run_id, job_name).await
    } else {
        Vec::new()
    };
    let manifest_entry = run_manifest::Entity::find()
        .filter(run_manifest::Column::RunId.eq(&row.run_id))
        .order_by_desc(run_manifest::Column::CreatedAt)
        .order_by_desc(run_manifest::Column::Id)
        .one(&state.reader)
        .await?
        .and_then(|m| {
            m.content
                .get("jobs")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter()
                        .find(|entry| entry.get("job_id").and_then(Value::as_str) == Some(&row.id))
                        .cloned()
                })
        });
    let duration_ms = match (row.started_at, row.finished_at) {
        (Some(s), Some(f)) => Some(f.saturating_sub(s)),
        _ => None,
    };
    let warnings = metadata
        .as_ref()
        .map(|m| m.warnings.clone())
        .unwrap_or_else(|| json!([]));
    let recipe = metadata
        .as_ref()
        .and_then(|m| m.raw.get("recipe"))
        .cloned()
        .unwrap_or(Value::Null);
    let source_attr = metadata
        .as_ref()
        .and_then(|m| m.raw.get("attr"))
        .cloned()
        .unwrap_or_else(|| json!(&row.attr));
    let prov_rows = provenance_entity::Entity::find()
        .filter(provenance_entity::Column::JobId.eq(&id))
        .order_by_asc(provenance_entity::Column::CreatedAt)
        .order_by_asc(provenance_entity::Column::Id)
        .all(&state.reader)
        .await?;
    let prov_summaries: Vec<Value> = prov_rows
        .iter()
        .map(|p| {
            json!({
                "id": p.id,
                "out_path": p.out_path,
                "subject_digest": p.subject_digest,
                "predicate_type": p.predicate_type,
                "signer_key_id": p.signer_key_id,
                "bank_referrer_digest": p.bank_referrer_digest,
                "created_at": p.created_at,
            })
        })
        .collect();
    let provenance_count = prov_rows.len();
    let provenance = json!({
        "derivation": row.drv_path,
        "outputs": row.outputs,
        "attempt_count": attempts.len(),
        "signed_count": provenance_count,
        "signed": provenance_count > 0,
        "attestations": prov_summaries,
        "candidates": manifest_entry.as_ref().and_then(|e| e.get("candidates")).cloned().unwrap_or_else(|| json!([])),
        "blocked_reason": manifest_entry.as_ref().and_then(|e| e.get("blocked_reason")).cloned().unwrap_or(Value::Null),
        "requirements": manifest_entry.as_ref().and_then(|e| e.get("requirements")).cloned().unwrap_or(Value::Null),
    });
    let mut value = serde_json::to_value(row).map_err(|e| ApiError::Internal(e.into()))?;
    value["duration_ms"] = json!(duration_ms);
    value["warnings"] = warnings;
    value["recipe"] = recipe;
    value["source_attr"] = source_attr;
    value["reused_from"] = serde_json::to_value(reuse).map_err(|e| ApiError::Internal(e.into()))?;
    value["attempts_history"] =
        serde_json::to_value(attempts).map_err(|e| ApiError::Internal(e.into()))?;
    value["artifacts"] =
        serde_json::to_value(artifacts).map_err(|e| ApiError::Internal(e.into()))?;
    value["publications"] =
        serde_json::to_value(publications).map_err(|e| ApiError::Internal(e.into()))?;
    value["provenance_count"] = json!(provenance_count);
    value["provenance"] = provenance;
    Ok(Json(value))
}

async fn job_attempts(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    load_visible_job(&state, &identity, &id).await?;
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
    load_visible_job(&state, &identity, &attempt.job_id).await?;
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

#[derive(Default, Deserialize)]
struct JobsQuery {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    system: Option<String>,
    #[serde(default)]
    attr: Option<String>,
    #[serde(default)]
    cached: Option<bool>,
    #[serde(default)]
    include: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    envelope: Option<bool>,
}

async fn run_jobs(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    Query(query): Query<JobsQuery>,
) -> Result<Response, ApiError> {
    load_visible_run(&state, &identity, &id).await?;
    let include_artifacts = query.include.as_deref().is_some_and(|raw| {
        raw.split(',')
            .any(|part| part.trim().eq_ignore_ascii_case("artifacts"))
    });
    let mut select = job::Entity::find().filter(job::Column::RunId.eq(&id));
    if let Some(status) = &query.status {
        select = select.filter(job::Column::Status.eq(status));
    }
    if let Some(system) = &query.system {
        select = select.filter(job::Column::System.eq(system));
    }
    if let Some(attr) = &query.attr {
        select = select.filter(job::Column::Attr.contains(attr));
    }
    if let Some(cached) = query.cached {
        if cached {
            select = select.filter(job::Column::Status.eq("cached"));
        } else {
            select = select.filter(job::Column::Status.ne("cached"));
        }
    }
    let total = select.clone().count(&state.reader).await? as usize;
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let offset = query.offset.unwrap_or(0);
    let jobs = select
        .order_by_asc(job::Column::Attr)
        .offset(offset as u64)
        .limit(limit as u64)
        .all(&state.reader)
        .await?;
    let job_ids: Vec<String> = jobs.iter().map(|job| job.id.clone()).collect();
    let metadata = if job_ids.is_empty() {
        HashMap::new()
    } else {
        job_eval::Entity::find()
            .filter(job_eval::Column::Id.is_in(job_ids.clone()))
            .all(&state.reader)
            .await?
            .into_iter()
            .map(|metadata| (metadata.id.clone(), metadata))
            .collect::<HashMap<_, _>>()
    };
    let mut publications = HashMap::<String, Vec<publish_queue::Model>>::new();
    let reuse = if job_ids.is_empty() {
        HashMap::new()
    } else {
        job_reuse::Entity::find()
            .filter(job_reuse::Column::Id.is_in(job_ids.clone()))
            .all(&state.reader)
            .await?
            .into_iter()
            .map(|source| (source.id.clone(), source))
            .collect::<HashMap<_, _>>()
    };
    if !job_ids.is_empty() {
        for publication in publish_queue::Entity::find()
            .filter(publish_queue::Column::JobId.is_in(job_ids))
            .order_by_asc(publish_queue::Column::Id)
            .all(&state.reader)
            .await?
        {
            publications
                .entry(publication.job_id.clone())
                .or_default()
                .push(publication);
        }
    }
    let mut result = Vec::with_capacity(jobs.len());
    for job in jobs {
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
        let job_pubs = publications.remove(&job.id).unwrap_or_default();
        let source =
            serde_json::to_value(reuse.get(&job.id)).map_err(|e| ApiError::Internal(e.into()))?;
        let job_artifacts = if include_artifacts {
            if let Some(job_name) = crate::server::ci::job_name(&job.attr) {
                Some(crate::server::ci::artifact_index_or_s3(&state, &job.run_id, job_name).await)
            } else {
                Some(Vec::new())
            }
        } else {
            None
        };
        let mut value = serde_json::to_value(job).map_err(|e| ApiError::Internal(e.into()))?;
        value["warnings"] = warnings;
        value["recipe"] = recipe;
        value["source_attr"] = source_attr;
        value["reused_from"] = source;
        value["publications"] =
            serde_json::to_value(job_pubs).map_err(|e| ApiError::Internal(e.into()))?;
        if let Some(arts) = job_artifacts {
            value["artifacts"] =
                serde_json::to_value(arts).map_err(|e| ApiError::Internal(e.into()))?;
        }
        result.push(value);
    }
    paginated_response(
        result,
        total,
        limit,
        offset,
        query.envelope.unwrap_or(false),
    )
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
    require_repo_read(&identity, &repo)?;
    let tags_map = load_repo_tags_map(&state, std::slice::from_ref(&repo.id)).await?;
    let latest = tags_map.get(&repo.id).and_then(latest_tag_from_map);
    Ok(Json(public_repo(&state, &identity, repo, latest)?))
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

fn double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

/// Partial update payload for `PATCH /api/v1/repos/{*repo}`.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RepoUpdate {
    #[serde(default)]
    pub(crate) enabled: Option<bool>,
    #[serde(default)]
    pub(crate) url: Option<String>,
    #[serde(default)]
    pub(crate) default_branch: Option<String>,
    #[serde(default, alias = "poll_interval")]
    pub(crate) poll_interval_secs: Option<u64>,
    #[serde(default, deserialize_with = "double_option")]
    pub(crate) credentials_ref: Option<Option<String>>,
    #[serde(default)]
    pub(crate) private: Option<bool>,
    #[serde(default, deserialize_with = "double_option")]
    pub(crate) forge: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub(crate) description: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub(crate) default_priority: Option<Option<i32>>,
    #[serde(default, deserialize_with = "double_option")]
    pub(crate) build_timeout_secs: Option<Option<i64>>,
    #[serde(default, deserialize_with = "double_option")]
    pub(crate) eval_timeout_secs: Option<Option<i64>>,
    #[serde(default, deserialize_with = "double_option")]
    pub(crate) max_concurrent_jobs: Option<Option<i32>>,
    #[serde(default, deserialize_with = "double_option")]
    pub(crate) retention_run_age_secs: Option<Option<i64>>,
    #[serde(default, deserialize_with = "double_option")]
    pub(crate) retention_runs_per_repo: Option<Option<i32>>,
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
    if update.credentials_ref.is_some()
        && !identity.allows(None, crate::server::token::Permission::Admin)
    {
        return Err(ApiError::Forbidden);
    }
    if let Some(ref url) = update.url {
        crate::server::core::api::validate_repo_url(url)
            .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    }
    if let Some(ref branch) = update.default_branch {
        crate::server::core::api::validate_default_branch(branch)
            .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    }
    if let Some(interval) = update.poll_interval_secs {
        crate::server::core::api::validate_poll_interval(interval)
            .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    }
    if let Some(Some(ref cred)) = update.credentials_ref {
        crate::server::core::api::validate_repo_component(cred)
            .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    }
    crate::server::core::api::validate_repo_overrides(
        update.forge.as_ref().and_then(|v| v.as_deref()),
        update.description.as_ref().and_then(|v| v.as_deref()),
        update.default_priority.flatten(),
        update.build_timeout_secs.flatten(),
        update.eval_timeout_secs.flatten(),
        update.max_concurrent_jobs.flatten(),
        update.retention_run_age_secs.flatten(),
        update.retention_runs_per_repo.flatten(),
    )
    .map_err(|e| ApiError::BadRequest(e.to_string()))?;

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
    if let Some(enabled) = update.enabled {
        repo.enabled = Set(enabled);
    }
    if let Some(url) = update.url {
        repo.url = Set(url);
    }
    if let Some(branch) = update.default_branch {
        repo.default_branch = Set(branch);
    }
    if let Some(interval) = update.poll_interval_secs {
        repo.poll_interval = Set(interval as i64);
    }
    if let Some(credentials_ref) = update.credentials_ref {
        repo.credentials_ref = Set(credentials_ref);
    }
    if let Some(private) = update.private {
        repo.private = Set(private);
    }
    if let Some(forge) = update.forge {
        repo.forge = Set(forge);
    }
    if let Some(description) = update.description {
        repo.description = Set(description);
    }
    if let Some(default_priority) = update.default_priority {
        repo.default_priority = Set(default_priority);
    }
    if let Some(build_timeout_secs) = update.build_timeout_secs {
        repo.build_timeout_secs = Set(build_timeout_secs);
    }
    if let Some(eval_timeout_secs) = update.eval_timeout_secs {
        repo.eval_timeout_secs = Set(eval_timeout_secs);
    }
    if let Some(max_concurrent_jobs) = update.max_concurrent_jobs {
        repo.max_concurrent_jobs = Set(max_concurrent_jobs);
    }
    if let Some(retention_run_age_secs) = update.retention_run_age_secs {
        repo.retention_run_age_secs = Set(retention_run_age_secs);
    }
    if let Some(retention_runs_per_repo) = update.retention_runs_per_repo {
        repo.retention_runs_per_repo = Set(retention_runs_per_repo);
    }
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

fn parse_uri_query<T: serde::de::DeserializeOwned>(uri: &Uri) -> Result<T, ApiError> {
    Query::<T>::try_from_uri(uri)
        .map(|Query(value)| value)
        .map_err(|e| ApiError::BadRequest(format!("invalid query parameters: {e}")))
}

async fn nested_repo_get(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name, rest)): Path<(String, String, String)>,
    uri: Uri,
) -> Result<Response, ApiError> {
    let trimmed = rest.trim_end_matches('/');
    if let Some(prefix) = trimmed.strip_suffix("/runs") {
        let (repo_owner, repo_name) = split_nested_repo(&owner, &name, prefix)?;
        let query: RunQuery = parse_uri_query(&uri)?;
        return repo_runs_inner(state, identity, repo_owner, repo_name, query).await;
    }
    if let Some(prefix) = trimmed.strip_suffix("/settings") {
        let (repo_owner, repo_name) = split_nested_repo(&owner, &name, prefix)?;
        return Ok(
            repo_settings::read_inner(state, identity, repo_owner, repo_name)
                .await?
                .into_response(),
        );
    }
    if let Some(prefix) = trimmed.strip_suffix("/caches") {
        let (repo_owner, repo_name) = split_nested_repo(&owner, &name, prefix)?;
        return Ok(
            isolation::caches_inner(state, identity, repo_owner, repo_name)
                .await?
                .into_response(),
        );
    }
    if let Some(prefix) = trimmed.strip_suffix("/secrets") {
        let (repo_owner, repo_name) = split_nested_repo(&owner, &name, prefix)?;
        return Ok(
            secrets::list_repo_inner(state, identity, repo_owner, repo_name)
                .await?
                .into_response(),
        );
    }
    if let Some(prefix) = trimmed.strip_suffix("/refs") {
        let (repo_owner, repo_name) = split_nested_repo(&owner, &name, prefix)?;
        let query: catalog::RefsQuery = parse_uri_query(&uri)?;
        return Ok(
            catalog::repo_refs_inner(state, identity, repo_owner, repo_name, query)
                .await?
                .into_response(),
        );
    }
    if let Some(prefix) = trimmed.strip_suffix("/flake-inputs") {
        let (repo_owner, repo_name) = split_nested_repo(&owner, &name, prefix)?;
        let query: catalog::FlakeInputsQuery = parse_uri_query(&uri)?;
        return Ok(
            catalog::repo_flake_inputs_inner(state, identity, repo_owner, repo_name, query)
                .await?
                .into_response(),
        );
    }
    if let Some(prefix) = trimmed.strip_suffix("/outputs") {
        let (repo_owner, repo_name) = split_nested_repo(&owner, &name, prefix)?;
        let query: catalog::OutputsQuery = parse_uri_query(&uri)?;
        return Ok(
            catalog::repo_outputs_inner(state, identity, repo_owner, repo_name, query)
                .await?
                .into_response(),
        );
    }
    if let Some(prefix) = trimmed.strip_suffix("/schedules") {
        let (repo_owner, repo_name) = split_nested_repo(&owner, &name, prefix)?;
        let query: catalog::SchedulesQuery = parse_uri_query(&uri)?;
        return Ok(
            catalog::repo_schedules_inner(state, identity, repo_owner, repo_name, query)
                .await?
                .into_response(),
        );
    }
    if let Some(prefix) = trimmed.strip_suffix("/badge") {
        let (repo_owner, repo_name) = split_nested_repo(&owner, &name, prefix)?;
        let options: crate::server::badge::Options = parse_uri_query(&uri)?;
        return crate::server::badge::render_badge(state, identity, repo_owner, repo_name, options)
            .await;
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
        let bytes = axum::body::to_bytes(body, 64 * 1024)
            .await
            .map_err(|_| ApiError::BadRequest("invalid trigger body".into()))?;
        let options = trigger::parse_optional_trigger(&bytes)?;
        return Ok(trigger::start_with_options(
            state, identity, repo_owner, repo_name, options, false,
        )
        .await?
        .into_response());
    }
    if let Some(prefix) = trimmed.strip_suffix("/dispatch") {
        let (repo_owner, repo_name) = split_nested_repo(&owner, &name, prefix)?;
        let bytes = axum::body::to_bytes(body, 64 * 1024)
            .await
            .map_err(|_| ApiError::BadRequest("invalid dispatch body".into()))?;
        let mut options = trigger::parse_optional_trigger(&bytes)?;
        if options.inputs.is_none() {
            options.inputs = Some(BTreeMap::new());
        }
        return Ok(trigger::start_with_options(
            state, identity, repo_owner, repo_name, options, true,
        )
        .await?
        .into_response());
    }
    for (suffix, action) in [
        ("/pause", "pause"),
        ("/resume", "resume"),
        ("/fire", "fire"),
    ] {
        if let Some(before_action) = trimmed.strip_suffix(suffix)
            && let Some((prefix, sched_name)) = before_action.rsplit_once("/schedules/")
            && !sched_name.is_empty()
            && !sched_name.contains('/')
        {
            let (repo_owner, repo_name) = split_nested_repo(&owner, &name, prefix)?;
            let sched_name = sched_name.to_owned();
            return Ok(match action {
                "pause" => catalog::pause_schedule_inner(
                    state, identity, repo_owner, repo_name, sched_name,
                )
                .await?
                .into_response(),
                "resume" => catalog::resume_schedule_inner(
                    state, identity, repo_owner, repo_name, sched_name,
                )
                .await?
                .into_response(),
                _ => {
                    catalog::fire_schedule_inner(state, identity, repo_owner, repo_name, sched_name)
                        .await?
                        .into_response()
                }
            });
        }
    }
    Err(ApiError::NotFound)
}

async fn nested_repo_put(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name, rest)): Path<(String, String, String)>,
    body: axum::body::Body,
) -> Result<Response, ApiError> {
    let trimmed = rest.trim_end_matches('/');
    let bytes = axum::body::to_bytes(body, 256 * 1024)
        .await
        .map_err(|_| ApiError::BadRequest("invalid request body".into()))?;
    if let Some(prefix) = trimmed.strip_suffix("/settings") {
        let (repo_owner, repo_name) = split_nested_repo(&owner, &name, prefix)?;
        let input: Value = serde_json::from_slice(&bytes)
            .map_err(|e| ApiError::BadRequest(format!("invalid settings body: {e}")))?;
        return Ok(
            repo_settings::write_inner(state, identity, repo_owner, repo_name, input)
                .await?
                .into_response(),
        );
    }
    if let Some(prefix) = trimmed.strip_suffix("/caches") {
        let (repo_owner, repo_name) = split_nested_repo(&owner, &name, prefix)?;
        let input: isolation::Caches = serde_json::from_slice(&bytes)
            .map_err(|e| ApiError::BadRequest(format!("invalid caches body: {e}")))?;
        return Ok(
            isolation::set_caches_inner(state, identity, repo_owner, repo_name, input)
                .await?
                .into_response(),
        );
    }
    if let Some((prefix, secret_name)) = trimmed.rsplit_once("/secrets/")
        && !secret_name.is_empty()
        && !secret_name.contains('/')
    {
        let (repo_owner, repo_name) = split_nested_repo(&owner, &name, prefix)?;
        let input: secrets::Secret = serde_json::from_slice(&bytes)
            .map_err(|e| ApiError::BadRequest(format!("invalid secret body: {e}")))?;
        return Ok(secrets::set_repo_inner(
            state,
            identity,
            repo_owner,
            repo_name,
            secret_name.to_owned(),
            input,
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
) -> Result<Response, ApiError> {
    let trimmed = rest.trim_end_matches('/');
    if let Some(prefix) = trimmed.strip_suffix("/caches") {
        let (repo_owner, repo_name) = split_nested_repo(&owner, &name, prefix)?;
        return Ok(
            isolation::unrestrict_inner(state, identity, repo_owner, repo_name)
                .await?
                .into_response(),
        );
    }
    if let Some((prefix, secret_name)) = trimmed.rsplit_once("/secrets/")
        && !secret_name.is_empty()
        && !secret_name.contains('/')
    {
        let (repo_owner, repo_name) = split_nested_repo(&owner, &name, prefix)?;
        return Ok(secrets::delete_repo_inner(
            state,
            identity,
            repo_owner,
            repo_name,
            secret_name.to_owned(),
        )
        .await?
        .into_response());
    }
    let (repo_owner, repo_name) = split_nested_repo(&owner, &name, trimmed)?;
    Ok(delete_repo_inner(state, repo_owner, repo_name, identity)
        .await?
        .into_response())
}

async fn nested_repo_patch(
    State(state): State<AppState>,
    Path((owner, name, rest)): Path<(String, String, String)>,
    identity: Identity,
    body: axum::body::Body,
) -> Result<Response, ApiError> {
    let trimmed = rest.trim_end_matches('/');
    let bytes = axum::body::to_bytes(body, 256 * 1024)
        .await
        .map_err(|_| ApiError::BadRequest("invalid request body".into()))?;
    if let Some((prefix, secret_name)) = trimmed.rsplit_once("/secrets/")
        && !secret_name.is_empty()
        && !secret_name.contains('/')
    {
        let (repo_owner, repo_name) = split_nested_repo(&owner, &name, prefix)?;
        let input: secrets::SecretPatch = serde_json::from_slice(&bytes)
            .map_err(|e| ApiError::BadRequest(format!("invalid secret patch body: {e}")))?;
        return Ok(secrets::patch_repo_inner(
            state,
            identity,
            repo_owner,
            repo_name,
            secret_name.to_owned(),
            input,
        )
        .await?
        .into_response());
    }
    let (repo_owner, repo_name) = split_nested_repo(&owner, &name, trimmed)?;
    let update: RepoUpdate = serde_json::from_slice(&bytes)
        .map_err(|e| ApiError::BadRequest(format!("invalid repo update body: {e}")))?;
    Ok(
        update_repo_inner(state, repo_owner, repo_name, identity, update)
            .await?
            .into_response(),
    )
}
