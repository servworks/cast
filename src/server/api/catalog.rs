use std::collections::{BTreeMap, HashMap};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{get, post},
};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use serde::Deserialize;
use serde_json::{Value, json};

use super::ApiError;
use crate::server::{
    AppState, access,
    access::Identity,
    core::{git::References, repo_config::RepoConfig},
    database::{
        self,
        entities::{job, repo, run, run_event, run_manifest},
    },
    manifests, pipeline, rules, schedules,
};

/// Registers Phase 2 version catalog, flake inputs, outputs, and schedule routes.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/repos/{owner}/{name}/refs", get(repo_refs))
        .route("/api/v1/runs/{id}/flake-inputs", get(run_flake_inputs))
        .route(
            "/api/v1/repos/{owner}/{name}/flake-inputs",
            get(repo_flake_inputs),
        )
        .route("/api/v1/repos/{owner}/{name}/outputs", get(repo_outputs))
        .route(
            "/api/v1/repos/{owner}/{name}/schedules",
            get(repo_schedules),
        )
        .route("/api/v1/schedules", get(global_schedules))
        .route(
            "/api/v1/repos/{owner}/{name}/schedules/{schedule}/pause",
            post(pause_schedule),
        )
        .route(
            "/api/v1/repos/{owner}/{name}/schedules/{schedule}/resume",
            post(resume_schedule),
        )
        .route(
            "/api/v1/repos/{owner}/{name}/schedules/{schedule}/fire",
            post(fire_schedule),
        )
}

async fn load_visible_repo(
    state: &AppState,
    identity: &Identity,
    owner: &str,
    name: &str,
) -> Result<repo::Model, ApiError> {
    if owner == super::exec::ADHOC_REPO_OWNER {
        return Err(ApiError::NotFound);
    }
    let repo = database::find_repo(&state.reader, owner, name)
        .await?
        .ok_or(ApiError::NotFound)?;
    if repo.id == super::exec::ADHOC_REPO_ID {
        return Err(ApiError::NotFound);
    }
    super::require_repo_read(identity, &repo)?;
    Ok(repo)
}

#[derive(Default, Deserialize)]
pub(crate) struct RefsQuery {
    #[serde(default)]
    pub(crate) kind: Option<String>,
    #[serde(default)]
    pub(crate) q: Option<String>,
    #[serde(default)]
    pub(crate) limit: Option<usize>,
    #[serde(default)]
    pub(crate) offset: Option<usize>,
}

async fn repo_refs(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
    Query(query): Query<RefsQuery>,
) -> Result<Json<Value>, ApiError> {
    repo_refs_inner(state, identity, owner, name, query).await
}

pub(crate) async fn repo_refs_inner(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
    query: RefsQuery,
) -> Result<Json<Value>, ApiError> {
    if let Some(kind) = &query.kind
        && !matches!(kind.as_str(), "branch" | "tag")
    {
        return Err(ApiError::BadRequest(
            "kind must be 'branch' or 'tag'".into(),
        ));
    }
    let repo = load_visible_repo(&state, &identity, &owner, &name).await?;
    let settings = rules::settings(&state, &repo).await?;
    let refs: References = serde_json::from_value(settings.refs).unwrap_or_default();
    let runs = run::Entity::find()
        .filter(run::Column::RepoId.eq(&repo.id))
        .order_by_desc(run::Column::CreatedAt)
        .order_by_desc(run::Column::Id)
        .all(&state.reader)
        .await?;
    let events: HashMap<String, rules::Event> = if runs.is_empty() {
        HashMap::new()
    } else {
        run_event::Entity::find()
            .filter(run_event::Column::Id.is_in(runs.iter().map(|r| r.id.clone())))
            .all(&state.reader)
            .await?
            .into_iter()
            .filter_map(|row| {
                serde_json::from_value::<rules::Event>(row.context)
                    .ok()
                    .map(|ev| (row.id, ev))
            })
            .collect()
    };
    let mut latest_branch: HashMap<String, &run::Model> = HashMap::new();
    let mut latest_tag: HashMap<String, &run::Model> = HashMap::new();
    for r in &runs {
        if let Some(ev) = events.get(&r.id)
            && let Some(tag) = &ev.tag
        {
            let clean = tag.strip_prefix("refs/tags/").unwrap_or(tag).to_owned();
            latest_tag.entry(clean).or_insert(r);
            continue;
        }
        if let Some(tag) = r.branch.strip_prefix("refs/tags/") {
            latest_tag.entry(tag.to_owned()).or_insert(r);
        } else {
            let clean = r
                .branch
                .strip_prefix("refs/heads/")
                .unwrap_or(&r.branch)
                .to_owned();
            latest_branch.entry(clean).or_insert(r);
        }
    }
    let filter_q = query.q.as_deref().map(str::to_ascii_lowercase);
    let mut items = Vec::new();
    if query.kind.as_deref().is_none_or(|k| k == "branch") {
        for (branch, oid) in refs.branches {
            if let Some(needle) = &filter_q
                && !branch.to_ascii_lowercase().contains(needle)
                && !oid.to_ascii_lowercase().contains(needle)
            {
                continue;
            }
            let latest = latest_branch.get(&branch).copied();
            items.push(json!({
                "kind": "branch",
                "name": branch,
                "commit_oid": oid,
                "last_seen_at": latest.map(|r| r.created_at).or(Some(repo.created_at)),
                "latest_run_id": latest.map(|r| r.id.as_str()),
                "latest_run_status": latest.map(|r| r.status.as_str()),
                "latest_run_at": latest.map(|r| r.created_at),
            }));
        }
    }
    if query.kind.as_deref().is_none_or(|k| k == "tag") {
        for (tag, oid) in refs.tags {
            if let Some(needle) = &filter_q
                && !tag.to_ascii_lowercase().contains(needle)
                && !oid.to_ascii_lowercase().contains(needle)
            {
                continue;
            }
            let latest = latest_tag.get(&tag).copied();
            items.push(json!({
                "kind": "tag",
                "name": tag,
                "commit_oid": oid,
                "last_seen_at": latest.map(|r| r.created_at).or(Some(repo.created_at)),
                "latest_run_id": latest.map(|r| r.id.as_str()),
                "latest_run_status": latest.map(|r| r.status.as_str()),
                "latest_run_at": latest.map(|r| r.created_at),
            }));
        }
    }
    let total = items.len();
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let offset = query.offset.unwrap_or(0);
    let page: Vec<Value> = items.into_iter().skip(offset).take(limit).collect();
    let has_more = offset.saturating_add(page.len()) < total;
    Ok(Json(json!({
        "items": page,
        "total": total,
        "limit": limit,
        "offset": offset,
        "has_more": has_more,
    })))
}

async fn flake_inputs_for_run(state: &AppState, current: &run::Model) -> Result<Value, ApiError> {
    let manifest = run_manifest::Entity::find()
        .filter(run_manifest::Column::RunId.eq(&current.id))
        .order_by_desc(run_manifest::Column::CreatedAt)
        .order_by_desc(run_manifest::Column::Id)
        .one(&state.reader)
        .await?;
    let locks = manifest
        .as_ref()
        .and_then(|m| m.content.get("inputs").cloned())
        .unwrap_or_else(|| json!([]));
    let current_inputs = manifest
        .as_ref()
        .map(|m| manifests::extract_manifest_flake_inputs(&m.content))
        .unwrap_or_default();
    let earlier_runs = run::Entity::find()
        .filter(run::Column::RepoId.eq(&current.repo_id))
        .filter(run::Column::Branch.eq(&current.branch))
        .filter(run::Column::Id.ne(&current.id))
        .filter(run::Column::CreatedAt.lte(current.created_at))
        .order_by_desc(run::Column::CreatedAt)
        .order_by_desc(run::Column::Id)
        .all(&state.reader)
        .await?;
    let mut previous_run_id = None;
    let mut previous_inputs = BTreeMap::new();
    for prev in earlier_runs {
        if prev.created_at == current.created_at && prev.id >= current.id {
            continue;
        }
        if let Some(prev_manifest) = run_manifest::Entity::find()
            .filter(run_manifest::Column::RunId.eq(&prev.id))
            .order_by_desc(run_manifest::Column::CreatedAt)
            .order_by_desc(run_manifest::Column::Id)
            .one(&state.reader)
            .await?
        {
            previous_run_id = Some(prev.id);
            previous_inputs = manifests::extract_manifest_flake_inputs(&prev_manifest.content);
            break;
        }
    }
    let diff = previous_run_id
        .as_ref()
        .map(|_| manifests::diff_flake_inputs(&previous_inputs, &current_inputs));
    Ok(json!({
        "run_id": current.id,
        "branch": current.branch,
        "commit": current.commit,
        "previous_run_id": previous_run_id,
        "locks": locks,
        "inputs": current_inputs,
        "diff": diff,
    }))
}

async fn run_flake_inputs(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let record = super::load_visible_run(&state, &identity, &id).await?;
    Ok(Json(flake_inputs_for_run(&state, &record).await?))
}

#[derive(Default, Deserialize)]
pub(crate) struct FlakeInputsQuery {
    #[serde(rename = "ref", default)]
    pub(crate) reference: Option<String>,
}

async fn repo_flake_inputs(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
    Query(query): Query<FlakeInputsQuery>,
) -> Result<Json<Value>, ApiError> {
    repo_flake_inputs_inner(state, identity, owner, name, query).await
}

pub(crate) async fn repo_flake_inputs_inner(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
    query: FlakeInputsQuery,
) -> Result<Json<Value>, ApiError> {
    let repo = load_visible_repo(&state, &identity, &owner, &name).await?;
    let target_ref = query
        .reference
        .as_deref()
        .map(|r| r.strip_prefix("refs/heads/").unwrap_or(r))
        .unwrap_or(&repo.default_branch);
    let latest = run::Entity::find()
        .filter(run::Column::RepoId.eq(&repo.id))
        .filter(run::Column::Branch.eq(target_ref))
        .order_by_desc(run::Column::CreatedAt)
        .order_by_desc(run::Column::Id)
        .one(&state.reader)
        .await?;
    let Some(current) = latest else {
        return Ok(Json(json!({
            "run_id": null,
            "branch": target_ref,
            "commit": null,
            "previous_run_id": null,
            "locks": [],
            "inputs": {},
            "diff": null,
        })));
    };
    Ok(Json(flake_inputs_for_run(&state, &current).await?))
}

#[derive(Default, Deserialize)]
pub(crate) struct OutputsQuery {
    #[serde(rename = "ref", default)]
    pub(crate) reference: Option<String>,
    #[serde(default)]
    pub(crate) run_id: Option<String>,
    #[serde(default)]
    pub(crate) system: Option<String>,
    #[serde(default)]
    pub(crate) limit: Option<usize>,
    #[serde(default)]
    pub(crate) offset: Option<usize>,
}

async fn repo_outputs(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
    Query(query): Query<OutputsQuery>,
) -> Result<Json<Value>, ApiError> {
    repo_outputs_inner(state, identity, owner, name, query).await
}

pub(crate) async fn repo_outputs_inner(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
    query: OutputsQuery,
) -> Result<Json<Value>, ApiError> {
    let repo = load_visible_repo(&state, &identity, &owner, &name).await?;
    let target_run = if let Some(run_id) = &query.run_id {
        let found = run::Entity::find_by_id(run_id)
            .one(&state.reader)
            .await?
            .ok_or(ApiError::NotFound)?;
        if found.repo_id != repo.id {
            return Err(ApiError::NotFound);
        }
        Some(found)
    } else {
        let mut select = run::Entity::find().filter(run::Column::RepoId.eq(&repo.id));
        if let Some(raw_ref) = &query.reference {
            let clean = raw_ref.strip_prefix("refs/heads/").unwrap_or(raw_ref);
            select = select.filter(run::Column::Branch.eq(clean));
        }
        select
            .order_by_desc(run::Column::CreatedAt)
            .order_by_desc(run::Column::Id)
            .one(&state.reader)
            .await?
    };
    let Some(target_run) = target_run else {
        let limit = query.limit.unwrap_or(50).clamp(1, 500);
        let offset = query.offset.unwrap_or(0);
        return Ok(Json(json!({
            "run_id": null,
            "ref": query.reference,
            "items": [],
            "total": 0,
            "limit": limit,
            "offset": offset,
            "has_more": false,
        })));
    };
    let mut job_select = job::Entity::find()
        .filter(job::Column::RunId.eq(&target_run.id))
        .order_by_asc(job::Column::Attr);
    if let Some(sys) = &query.system {
        job_select = job_select.filter(job::Column::System.eq(sys));
    }
    let rows = job_select.all(&state.reader).await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            let out_path = primary_output_path(&row.outputs);
            let duration_ms = match (row.started_at, row.finished_at) {
                (Some(s), Some(f)) => Some(f.saturating_sub(s)),
                _ => None,
            };
            json!({
                "job_id": row.id,
                "run_id": row.run_id,
                "attr": row.attr,
                "system": row.system,
                "drv_path": row.drv_path,
                "out_path": out_path,
                "outputs": row.outputs,
                "last_status": row.status,
                "cache_status": row.cache_status,
                "last_duration_ms": duration_ms,
            })
        })
        .collect();
    let total = items.len();
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let offset = query.offset.unwrap_or(0);
    let page: Vec<Value> = items.into_iter().skip(offset).take(limit).collect();
    let has_more = offset.saturating_add(page.len()) < total;
    Ok(Json(json!({
        "run_id": target_run.id,
        "ref": target_run.branch,
        "commit": target_run.commit,
        "items": page,
        "total": total,
        "limit": limit,
        "offset": offset,
        "has_more": has_more,
    })))
}

pub(crate) fn primary_output_path(outputs: &Value) -> Option<String> {
    if let Some(map) = outputs.as_object() {
        map.get("out")
            .and_then(Value::as_str)
            .or_else(|| map.values().find_map(Value::as_str))
            .map(str::to_owned)
    } else {
        outputs
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(Value::as_str)
            .map(str::to_owned)
    }
}

#[derive(Default, Deserialize)]
pub(crate) struct SchedulesQuery {
    #[serde(default)]
    pub(crate) repo: Option<String>,
    #[serde(default)]
    pub(crate) limit: Option<usize>,
    #[serde(default)]
    pub(crate) offset: Option<usize>,
}

async fn collect_repo_schedules(
    state: &AppState,
    repository: &repo::Model,
) -> Result<Vec<Value>, ApiError> {
    let record = rules::settings(state, repository).await?;
    let snapshot = record.resolved.clone().unwrap_or(record.config.clone());
    let config = RepoConfig::from_snapshot(snapshot).unwrap_or_default();
    let configured = config.schedules.unwrap_or_default();
    if configured.is_empty() {
        return Ok(Vec::new());
    }
    let repo_runs = run::Entity::find()
        .filter(run::Column::RepoId.eq(&repository.id))
        .order_by_desc(run::Column::CreatedAt)
        .order_by_desc(run::Column::Id)
        .all(&state.reader)
        .await?;
    let events: HashMap<String, rules::Event> = if repo_runs.is_empty() {
        HashMap::new()
    } else {
        run_event::Entity::find()
            .filter(run_event::Column::Id.is_in(repo_runs.iter().map(|r| r.id.clone())))
            .all(&state.reader)
            .await?
            .into_iter()
            .filter_map(|row| {
                serde_json::from_value::<rules::Event>(row.context)
                    .ok()
                    .map(|ev| (row.id, ev))
            })
            .collect()
    };
    let mut latest_by_schedule: HashMap<String, &run::Model> = HashMap::new();
    for r in &repo_runs {
        if let Some(ev) = events.get(&r.id)
            && let Some(sched) = &ev.schedule
        {
            latest_by_schedule.entry(sched.clone()).or_insert(r);
        }
    }
    let now = database::now();
    let full_name = format!("{}/{}", repository.owner, repository.name);
    let mut items = Vec::with_capacity(configured.len());
    for sched in configured {
        let paused = schedules::is_paused(state, &repository.id, &sched.name).await?;
        let next_fire_at = if paused || !repository.enabled {
            None
        } else {
            schedules::next_fire_ms(&sched.cron, now)
        };
        let last = latest_by_schedule.get(&sched.name).copied();
        items.push(json!({
            "repo": full_name,
            "name": sched.name,
            "cron": sched.cron,
            "branch": repository.default_branch,
            "paused": paused,
            "last_run_id": last.map(|r| r.id.as_str()),
            "last_run_status": last.map(|r| r.status.as_str()),
            "last_run_at": last.map(|r| r.created_at),
            "next_fire_at": next_fire_at,
        }));
    }
    Ok(items)
}

async fn repo_schedules(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
    Query(query): Query<SchedulesQuery>,
) -> Result<Json<Value>, ApiError> {
    repo_schedules_inner(state, identity, owner, name, query).await
}

pub(crate) async fn repo_schedules_inner(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
    query: SchedulesQuery,
) -> Result<Json<Value>, ApiError> {
    let repo = load_visible_repo(&state, &identity, &owner, &name).await?;
    let items = collect_repo_schedules(&state, &repo).await?;
    let total = items.len();
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let offset = query.offset.unwrap_or(0);
    let page: Vec<Value> = items.into_iter().skip(offset).take(limit).collect();
    let has_more = offset.saturating_add(page.len()) < total;
    Ok(Json(json!({
        "items": page,
        "total": total,
        "limit": limit,
        "offset": offset,
        "has_more": has_more,
    })))
}

async fn global_schedules(
    State(state): State<AppState>,
    identity: Identity,
    Query(query): Query<SchedulesQuery>,
) -> Result<Json<Value>, ApiError> {
    let repos = repo::Entity::find()
        .filter(repo::Column::Id.ne(super::exec::ADHOC_REPO_ID))
        .order_by_asc(repo::Column::Owner)
        .order_by_asc(repo::Column::Name)
        .all(&state.reader)
        .await?;
    let mut items = Vec::new();
    for repository in repos {
        if !super::can_read_repo(&identity, &repository) {
            continue;
        }
        let full_name = format!("{}/{}", repository.owner, repository.name);
        if let Some(filter_repo) = &query.repo
            && filter_repo != &full_name
        {
            continue;
        }
        items.extend(collect_repo_schedules(&state, &repository).await?);
    }
    let total = items.len();
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let offset = query.offset.unwrap_or(0);
    let page: Vec<Value> = items.into_iter().skip(offset).take(limit).collect();
    let has_more = offset.saturating_add(page.len()) < total;
    Ok(Json(json!({
        "items": page,
        "total": total,
        "limit": limit,
        "offset": offset,
        "has_more": has_more,
    })))
}

async fn find_schedule_repo(
    state: &AppState,
    identity: &Identity,
    owner: &str,
    name: &str,
    schedule_name: &str,
) -> Result<
    (
        repo::Model,
        crate::server::database::entities::repo_settings::Model,
        RepoConfig,
        crate::server::core::schedule::Schedule,
    ),
    ApiError,
> {
    access::require(
        identity,
        state,
        Some(&format!("{owner}/{name}")),
        crate::server::token::Permission::Control,
    )
    .await?;
    if owner == super::exec::ADHOC_REPO_OWNER {
        return Err(ApiError::NotFound);
    }
    let repository = database::find_repo(&state.db, owner, name)
        .await?
        .ok_or(ApiError::NotFound)?;
    if repository.id == super::exec::ADHOC_REPO_ID {
        return Err(ApiError::NotFound);
    }
    let record = rules::settings(state, &repository).await?;
    let snapshot = record.resolved.clone().unwrap_or(record.config.clone());
    let config = RepoConfig::from_snapshot(snapshot).map_err(ApiError::Internal)?;
    let sched = config
        .schedules
        .as_deref()
        .unwrap_or_default()
        .iter()
        .find(|s| s.name == schedule_name)
        .cloned()
        .ok_or(ApiError::NotFound)?;
    Ok((repository, record, config, sched))
}

async fn pause_schedule(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name, schedule)): Path<(String, String, String)>,
) -> Result<Json<Value>, ApiError> {
    pause_schedule_inner(state, identity, owner, name, schedule).await
}

pub(crate) async fn pause_schedule_inner(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
    schedule: String,
) -> Result<Json<Value>, ApiError> {
    let (repository, _, _, sched) =
        find_schedule_repo(&state, &identity, &owner, &name, &schedule).await?;
    schedules::set_paused(&state, &repository.id, &sched.name, true).await?;
    Ok(Json(json!({
        "repo": format!("{}/{}", repository.owner, repository.name),
        "name": sched.name,
        "cron": sched.cron,
        "paused": true,
        "next_fire_at": null,
    })))
}

async fn resume_schedule(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name, schedule)): Path<(String, String, String)>,
) -> Result<Json<Value>, ApiError> {
    resume_schedule_inner(state, identity, owner, name, schedule).await
}

pub(crate) async fn resume_schedule_inner(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
    schedule: String,
) -> Result<Json<Value>, ApiError> {
    let (repository, _, _, sched) =
        find_schedule_repo(&state, &identity, &owner, &name, &schedule).await?;
    schedules::set_paused(&state, &repository.id, &sched.name, false).await?;
    let next_fire_at = if repository.enabled {
        schedules::next_fire_ms(&sched.cron, database::now())
    } else {
        None
    };
    Ok(Json(json!({
        "repo": format!("{}/{}", repository.owner, repository.name),
        "name": sched.name,
        "cron": sched.cron,
        "paused": false,
        "next_fire_at": next_fire_at,
    })))
}

async fn fire_schedule(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name, schedule)): Path<(String, String, String)>,
) -> Result<Json<Value>, ApiError> {
    fire_schedule_inner(state, identity, owner, name, schedule).await
}

pub(crate) async fn fire_schedule_inner(
    state: AppState,
    identity: Identity,
    owner: String,
    name: String,
    schedule: String,
) -> Result<Json<Value>, ApiError> {
    let (repository, record, config, sched) =
        find_schedule_repo(&state, &identity, &owner, &name, &schedule).await?;
    if !repository.enabled {
        return Err(ApiError::BadRequest(
            "enable the repository before firing a schedule".into(),
        ));
    }
    let refs: References = serde_json::from_value(record.refs.clone()).unwrap_or_default();
    let head = match refs.branches.get(&repository.default_branch).cloned() {
        Some(oid) => oid,
        None => {
            let fetched = pipeline::fetcher(&repository)
                .map_err(|e| ApiError::BadRequest(format!("{e:#}")))?
                .references(&repository.url)
                .await
                .map_err(|_| {
                    ApiError::BadRequest(
                        "could not resolve default branch commit for schedule".into(),
                    )
                })?;
            fetched
                .branches
                .get(&repository.default_branch)
                .cloned()
                .ok_or_else(|| {
                    ApiError::BadRequest("configured default branch was not found".into())
                })?
        }
    };
    let inputs = rules::inputs(&config, &BTreeMap::new())
        .map_err(|error| ApiError::BadRequest(format!("{error:#}")))?;
    let now = database::now();
    let mut candidate = rules::scheduled(&repository, &record, &head, &sched.name, now, inputs);
    use sha2::Digest;
    let unique_key = sha2::Sha256::digest(
        serde_json::to_vec(&(&candidate.event.key, now, uuid::Uuid::new_v4().to_string()))
            .map_err(|error| ApiError::Internal(error.into()))?,
    );
    candidate.event.key = hex::encode(unique_key);
    let run_id =
        pipeline::enqueue_event_with_options(&state, &repository.id, &candidate, None, true)
            .await?
            .ok_or(ApiError::Conflict)?;
    Ok(Json(json!({
        "run_id": run_id,
        "repo": format!("{}/{}", repository.owner, repository.name),
        "schedule": sched.name,
        "status": "queued",
    })))
}
