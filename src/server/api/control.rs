use std::collections::{HashMap, HashSet};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{delete, get, post},
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set,
    TransactionTrait,
    sea_query::{Expr, OnConflict},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::ApiError;
use crate::server::{
    AppState, access,
    access::Identity,
    database::{
        self,
        entities::{
            adhoc_run, build_attempt, job, job_eval, job_restart, job_reuse, job_runtime, log,
            publish_payload, publish_queue, repo, run, run_event, run_policy,
        },
    },
    publishing, scheduler,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/runs/cancel-all", post(cancel_all_runs))
        .route("/api/v1/runs/{id}", delete(delete_run))
        .route("/api/v1/runs/{id}/cancel", post(cancel))
        .route("/api/v1/runs/{id}/priority", post(set_priority))
        .route("/api/v1/runs/{id}/restart", post(restart))
        .route("/api/v1/jobs/{id}/restart", post(restart_job))
        .route("/api/v1/jobs/{id}/cancel", post(cancel_job))
        .route("/api/v1/publications", get(list_publications))
        .route(
            "/api/v1/publications/retry-failed",
            post(retry_failed_publications),
        )
        .route(
            "/api/v1/publications/cancel-failed",
            post(cancel_failed_publications),
        )
        .route("/api/v1/publications/{id}/retry", post(retry_publication))
        .route(
            "/api/v1/publications/{id}/override",
            post(override_publication),
        )
        .route("/api/v1/publications/{id}/cancel", post(cancel_publication))
        .route("/api/v1/publications/{id}", delete(cancel_publication))
}

#[derive(Deserialize)]
pub(crate) struct PriorityRequest {
    priority: i32,
}

const MIN_PRIORITY: i32 = -100;
const MAX_PRIORITY: i32 = 100;

pub(crate) async fn set_priority(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    Json(body): Json<PriorityRequest>,
) -> Result<Json<Value>, ApiError> {
    if super::exec::check_adhoc_access(&state, &identity, &id).await? {
        if !identity.allows(None, crate::server::token::Permission::Admin)
            && !identity.allows(Some("*/*"), crate::server::token::Permission::Control)
        {
            return Err(ApiError::Forbidden);
        }
    } else {
        authorize(&state, &identity, &id).await?;
    }
    if !(MIN_PRIORITY..=MAX_PRIORITY).contains(&body.priority) {
        return Err(ApiError::BadRequest(format!(
            "priority must be between {MIN_PRIORITY} and {MAX_PRIORITY}"
        )));
    }
    let tx = state.db.begin().await?;
    let changed = run::Entity::update_many()
        .col_expr(run::Column::Priority, Expr::value(body.priority))
        .filter(run::Column::Id.eq(&id))
        .filter(run::Column::Status.is_in(["queued", "evaluating", "building"]))
        .exec(&tx)
        .await?;
    if changed.rows_affected == 0 {
        return Err(ApiError::Conflict);
    }
    crate::server::feed::record_run(&tx, &id).await?;
    tx.commit().await?;
    state.feed.notify();
    state.dispatch.notify_one();
    Ok(Json(json!({"id": id, "priority": body.priority})))
}

async fn adhoc_repo_hint(state: &AppState, run_id: &str) -> Result<Option<String>, ApiError> {
    let Some(adhoc) = adhoc_run::Entity::find_by_id(run_id).one(&state.db).await? else {
        return Ok(None);
    };
    let Some(hint_id) = adhoc.repo_hint_id else {
        return Ok(None);
    };
    Ok(repo::Entity::find_by_id(&hint_id)
        .one(&state.db)
        .await?
        .map(|repo| format!("{}/{}", repo.owner, repo.name)))
}

async fn authorize_adhoc_restart(
    state: &AppState,
    identity: &Identity,
    parent: &run::Model,
) -> Result<(), ApiError> {
    let is_adhoc = parent.repo_id == super::exec::ADHOC_REPO_ID
        || adhoc_run::Entity::find_by_id(&parent.id)
            .one(&state.db)
            .await?
            .is_some();
    if !is_adhoc {
        return Ok(());
    }
    if !state.config.exec.enabled {
        return Err(ApiError::Forbidden);
    }
    let hint = adhoc_repo_hint(state, &parent.id).await?;
    access::require_exec(identity, hint.as_deref()).await?;
    Ok(())
}

async fn authorize(
    state: &AppState,
    identity: &Identity,
    id: &str,
) -> Result<run::Model, ApiError> {
    let parent = run::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)?;
    if super::exec::check_adhoc_access(state, identity, id).await? {
        let hint = adhoc_repo_hint(state, id).await?;
        if !identity.allows_exec(hint.as_deref())
            && !identity.allows(Some("*/*"), crate::server::token::Permission::Control)
        {
            return Err(ApiError::Forbidden);
        }
        return Ok(parent);
    }
    let repo = repo::Entity::find_by_id(&parent.repo_id)
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)?;
    access::require(
        identity,
        state,
        Some(&format!("{}/{}", repo.owner, repo.name)),
        crate::server::token::Permission::Control,
    )
    .await?;
    Ok(parent)
}

pub(crate) async fn cancel(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    authorize(&state, &identity, &id).await?;
    if cancel_run(&state, &id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::Conflict)
    }
}

pub(crate) async fn cancel_run(state: &AppState, id: &str) -> anyhow::Result<bool> {
    let tx = state.db.begin().await?;
    let changed = run::Entity::update_many()
        .col_expr(run::Column::Status, Expr::value("cancelled"))
        .col_expr(run::Column::FinishedAt, Expr::value(database::now()))
        .filter(run::Column::Id.eq(id))
        .filter(run::Column::Status.is_in(["queued", "evaluating", "building"]))
        .exec(&tx)
        .await?;
    if changed.rows_affected == 0 {
        return Ok(false);
    }
    let jobs = job::Entity::find()
        .filter(job::Column::RunId.eq(id))
        .all(&tx)
        .await?;
    job_runtime::Entity::update_many()
        .col_expr(job_runtime::Column::CancelRequested, Expr::value(true))
        .filter(job_runtime::Column::Id.is_in(jobs.iter().map(|job| job.id.clone())))
        .exec(&tx)
        .await?;
    crate::server::ci::cancel_queued(&tx, id, "run cancelled").await?;
    crate::server::feed::record_run(&tx, id).await?;
    tx.commit().await?;
    if let Ok(mut secrets) = state.ephemeral_secrets.lock() {
        secrets.remove(id);
    }
    state.feed.notify();
    scheduler::finish_run(state, id).await?;
    state.dispatch.notify_one();
    Ok(true)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RestartRequest {
    #[serde(default)]
    pub(crate) failed_only: bool,
    #[serde(default)]
    pub(crate) priority: Option<i32>,
}

fn parse_optional_json<T: Default + serde::de::DeserializeOwned>(
    bytes: &[u8],
) -> Result<T, ApiError> {
    let trimmed: Vec<u8> = bytes
        .iter()
        .copied()
        .skip_while(|b| b.is_ascii_whitespace())
        .collect();
    if trimmed.is_empty() || trimmed == b"null" {
        return Ok(T::default());
    }
    serde_json::from_slice(&trimmed)
        .map_err(|error| ApiError::BadRequest(format!("invalid request body: {error}")))
}

pub(crate) async fn restart(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let req: RestartRequest = parse_optional_json(&body)?;
    schedule_linked_restart(&state, &identity, &id, req, false, None).await
}

pub(crate) async fn restart_enabled(
    state: &AppState,
    identity: &Identity,
    id: &str,
    event: &crate::server::rules::Event,
) -> Result<Json<Value>, ApiError> {
    schedule_linked_restart(
        state,
        identity,
        id,
        RestartRequest::default(),
        true,
        Some(event),
    )
    .await
}

async fn schedule_linked_restart(
    state: &AppState,
    identity: &Identity,
    id: &str,
    req: RestartRequest,
    require_enabled: bool,
    event: Option<&crate::server::rules::Event>,
) -> Result<Json<Value>, ApiError> {
    if let Some(priority) = req.priority
        && !(MIN_PRIORITY..=MAX_PRIORITY).contains(&priority)
    {
        return Err(ApiError::BadRequest(format!(
            "priority must be between {MIN_PRIORITY} and {MAX_PRIORITY}"
        )));
    }
    let parent = authorize(state, identity, id).await?;
    authorize_adhoc_restart(state, identity, &parent).await?;
    let _guard = state.run_control.lock().await;
    if state
        .evaluating
        .lock()
        .map_err(|_| ApiError::Internal(anyhow::anyhow!("evaluation registry panicked")))?
        .contains(id)
    {
        return Err(ApiError::Conflict);
    }
    let tx = state.db.begin().await?;
    let parent = run::Entity::find_by_id(id)
        .one(&tx)
        .await?
        .ok_or(ApiError::NotFound)?;
    if require_enabled
        && repo::Entity::update_many()
            .col_expr(
                repo::Column::Enabled,
                Expr::col(repo::Column::Enabled).into(),
            )
            .filter(repo::Column::Id.eq(&parent.repo_id))
            .filter(repo::Column::Enabled.eq(true))
            .exec(&tx)
            .await?
            .rows_affected
            == 0
    {
        return Err(ApiError::Conflict);
    }
    if !matches!(parent.status.as_str(), "succeeded" | "failed" | "cancelled")
        || job::Entity::find()
            .filter(job::Column::RunId.eq(id))
            .filter(job::Column::Status.eq("building"))
            .one(&tx)
            .await?
            .is_some()
        || run::Entity::find()
            .filter(run::Column::ParentRunId.eq(id))
            .filter(run::Column::Status.is_in(["queued", "evaluating", "building"]))
            .one(&tx)
            .await?
            .is_some()
    {
        return Err(ApiError::Conflict);
    }

    let next_number = run::Entity::find()
        .filter(run::Column::RepoId.eq(&parent.repo_id))
        .order_by_desc(run::Column::RunNumber)
        .one(&tx)
        .await?
        .and_then(|row| row.run_number)
        .unwrap_or(0)
        + 1;
    let new_id = uuid::Uuid::new_v4().to_string();
    let new_attempt = parent.attempt.saturating_add(1);
    let new_priority = req.priority.unwrap_or(parent.priority);
    let now = database::now();

    let parent_jobs = job::Entity::find()
        .filter(job::Column::RunId.eq(id))
        .order_by_asc(job::Column::Attr)
        .all(&tx)
        .await?;

    let use_failed_only = req.failed_only && !parent_jobs.is_empty();
    let new_status = if use_failed_only {
        let has_rerunnable = parent_jobs
            .iter()
            .any(|j| !matches!(j.status.as_str(), "succeeded" | "cached" | "unneeded"));
        if !has_rerunnable {
            return Err(ApiError::Conflict);
        }
        "building"
    } else {
        "queued"
    };

    run::ActiveModel {
        id: Set(new_id.clone()),
        repo_id: Set(parent.repo_id.clone()),
        branch: Set(parent.branch.clone()),
        commit: Set(parent.commit.clone()),
        tree_hash: Set(if use_failed_only {
            parent.tree_hash.clone()
        } else {
            None
        }),
        status: Set(new_status.into()),
        priority: Set(new_priority),
        created_at: Set(now),
        started_at: Set(use_failed_only.then_some(now)),
        finished_at: Set(None),
        eval_log_id: Set(if use_failed_only {
            parent.eval_log_id.clone()
        } else {
            None
        }),
        config: Set(
            if use_failed_only || (event.is_none() && parent.config.get("recipes").is_some()) {
                parent.config.clone()
            } else {
                json!({})
            },
        ),
        error: Set(None),
        parent_run_id: Set(Some(parent.id.clone())),
        run_number: Set(Some(next_number)),
        attempt: Set(new_attempt),
        pr_number: Set(parent.pr_number),
    }
    .insert(&tx)
    .await?;

    if let Some(adhoc) = adhoc_run::Entity::find_by_id(id).one(&tx).await? {
        adhoc_run::ActiveModel {
            id: Set(new_id.clone()),
            owner_sub: Set(adhoc.owner_sub),
            project_key: Set(adhoc.project_key),
            repo_hint_id: Set(adhoc.repo_hint_id),
            targets_json: Set(adhoc.targets_json),
            manifest_hash: Set(adhoc.manifest_hash),
            system_override: Set(adhoc.system_override),
            no_cache: Set(adhoc.no_cache),
            expires_at: Set(adhoc.expires_at),
        }
        .insert(&tx)
        .await?;
    }

    run_policy::Entity::insert(run_policy::ActiveModel {
        id: Set(new_id.clone()),
        reuse_failures: Set(false),
    })
    .on_conflict(
        OnConflict::column(run_policy::Column::Id)
            .update_column(run_policy::Column::ReuseFailures)
            .to_owned(),
    )
    .exec(&tx)
    .await?;

    let derived_event = match event {
        Some(ev) => Some(ev.clone()),
        None => run_event::Entity::find_by_id(id)
            .one(&tx)
            .await?
            .and_then(|row| {
                serde_json::from_value::<crate::server::rules::Event>(row.context).ok()
            }),
    };
    if let Some(mut ev) = derived_event {
        use sha2::Digest;
        ev.key = hex::encode(sha2::Sha256::digest(
            format!("{}:restart:{new_id}", ev.key).as_bytes(),
        ));
        crate::server::rules::record(&tx, &new_id, &ev).await?;
    }

    if use_failed_only {
        let evals: HashMap<String, job_eval::Model> = job_eval::Entity::find()
            .filter(job_eval::Column::Id.is_in(parent_jobs.iter().map(|j| j.id.clone())))
            .all(&tx)
            .await?
            .into_iter()
            .map(|row| (row.id.clone(), row))
            .collect();
        let runtimes: HashMap<String, i64> = job_runtime::Entity::find()
            .filter(job_runtime::Column::Id.is_in(parent_jobs.iter().map(|j| j.id.clone())))
            .all(&tx)
            .await?
            .into_iter()
            .map(|row| (row.id, row.ordinal))
            .collect();

        for (index, old_job) in parent_jobs.into_iter().enumerate() {
            let child_job_id = uuid::Uuid::new_v4().to_string();
            let ordinal = runtimes.get(&old_job.id).copied().unwrap_or(index as i64);
            let keep_passed =
                matches!(old_job.status.as_str(), "succeeded" | "cached" | "unneeded");
            job::ActiveModel {
                id: Set(child_job_id.clone()),
                run_id: Set(new_id.clone()),
                attr: Set(old_job.attr.clone()),
                system: Set(old_job.system.clone()),
                drv_path: Set(old_job.drv_path.clone()),
                outputs: Set(if keep_passed {
                    old_job.outputs.clone()
                } else {
                    json!({})
                }),
                cache_status: Set(old_job.cache_status.clone()),
                status: Set(if keep_passed {
                    old_job.status.clone()
                } else {
                    "queued".into()
                }),
                builder: Set(if keep_passed {
                    old_job.builder.clone()
                } else {
                    None
                }),
                started_at: Set(if keep_passed {
                    old_job.started_at
                } else {
                    None
                }),
                finished_at: Set(if keep_passed {
                    old_job.finished_at
                } else {
                    None
                }),
                log_id: Set(if keep_passed {
                    old_job.log_id.clone()
                } else {
                    None
                }),
                error: Set(None),
                attempts: Set(if keep_passed { old_job.attempts } else { 0 }),
            }
            .insert(&tx)
            .await?;
            job_runtime::ActiveModel {
                id: Set(child_job_id.clone()),
                ordinal: Set(ordinal),
                cancel_requested: Set(false),
            }
            .insert(&tx)
            .await?;
            if let Some(ev) = evals.get(&old_job.id) {
                job_eval::ActiveModel {
                    id: Set(child_job_id.clone()),
                    warnings: Set(ev.warnings.clone()),
                    raw: Set(ev.raw.clone()),
                }
                .insert(&tx)
                .await?;
            }
            if keep_passed {
                job_reuse::ActiveModel {
                    id: Set(child_job_id),
                    source_run_id: Set(parent.id.clone()),
                    source_job_id: Set(old_job.id),
                    source_log_id: Set(old_job.log_id),
                    source_finished_at: Set(old_job.finished_at.unwrap_or(now)),
                    source_error: Set(None),
                }
                .insert(&tx)
                .await?;
            }
        }
    }

    crate::server::feed::record_run(&tx, &new_id).await?;
    tx.commit().await?;
    state.feed.notify();
    state.dispatch.notify_one();
    Ok(Json(json!({
        "id": new_id,
        "run_id": new_id,
        "parent_run_id": parent.id,
        "run_number": next_number,
        "attempt": new_attempt,
        "failed_only": use_failed_only,
        "priority": new_priority,
        "status": new_status,
    })))
}

async fn cancel_job(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let row = job::Entity::find_by_id(&id)
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)?;
    authorize(&state, &identity, &row.run_id).await?;
    if !matches!(row.status.as_str(), "queued" | "building") {
        return Err(ApiError::Conflict);
    }
    let tx = state.db.begin().await?;
    job_runtime::Entity::insert(job_runtime::ActiveModel {
        id: Set(id.clone()),
        ordinal: Set(0),
        cancel_requested: Set(true),
    })
    .on_conflict(
        OnConflict::column(job_runtime::Column::Id)
            .update_column(job_runtime::Column::CancelRequested)
            .to_owned(),
    )
    .exec(&tx)
    .await?;
    let mut final_status = row.status.clone();
    if row.status == "queued" {
        let updated = job::Entity::update_many()
            .col_expr(job::Column::Status, Expr::value("cancelled"))
            .col_expr(job::Column::Error, Expr::value("job cancelled"))
            .col_expr(job::Column::FinishedAt, Expr::value(database::now()))
            .filter(job::Column::Id.eq(&id))
            .filter(job::Column::Status.eq("queued"))
            .exec(&tx)
            .await?;
        if updated.rows_affected == 1 {
            final_status = "cancelled".into();
        }
    }
    tx.commit().await?;
    if final_status == "cancelled" {
        let _ =
            crate::server::feed::append_job(&state, &id, "job.finished", Default::default()).await;
    }
    scheduler::finish_run(&state, &row.run_id).await?;
    state.dispatch.notify_one();
    Ok(Json(json!({
        "id": id,
        "run_id": row.run_id,
        "status": final_status,
        "cancel_requested": true,
    })))
}

#[derive(Default, Deserialize)]
struct CancelAllQuery {
    #[serde(default)]
    repo: Option<String>,
}

async fn cancel_all_runs(
    State(state): State<AppState>,
    identity: Identity,
    Query(query): Query<CancelAllQuery>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let body_req: CancelAllQuery = parse_optional_json(&body)?;
    let repo_filter = query.repo.or(body_req.repo);
    let active_runs = if let Some(target) = &repo_filter {
        let (owner, name) = target
            .rsplit_once('/')
            .ok_or_else(|| ApiError::BadRequest("repo must be OWNER/NAME".into()))?;
        access::require(
            &identity,
            &state,
            Some(&format!("{owner}/{name}")),
            crate::server::token::Permission::Control,
        )
        .await?;
        let repository = database::find_repo(&state.db, owner, name)
            .await?
            .ok_or(ApiError::NotFound)?;
        run::Entity::find()
            .filter(run::Column::RepoId.eq(repository.id))
            .filter(run::Column::Status.is_in(["queued", "evaluating", "building"]))
            .all(&state.db)
            .await?
    } else {
        if !identity.signed_in() {
            return Err(ApiError::Unauthorized);
        }
        if !identity.allows(None, crate::server::token::Permission::Admin)
            && !identity.allows(Some("*/*"), crate::server::token::Permission::Control)
        {
            return Err(ApiError::Forbidden);
        }
        run::Entity::find()
            .filter(run::Column::RepoId.ne(super::exec::ADHOC_REPO_ID))
            .filter(run::Column::Status.is_in(["queued", "evaluating", "building"]))
            .all(&state.db)
            .await?
    };
    let mut cancelled = Vec::new();
    for r in active_runs {
        if cancel_run(&state, &r.id).await? {
            cancelled.push(r.id);
        }
    }
    Ok(Json(json!({
        "cancelled": cancelled.len(),
        "run_ids": cancelled,
    })))
}

async fn delete_run(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let parent = run::Entity::find_by_id(&id)
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)?;
    if super::exec::check_adhoc_access(&state, &identity, &id).await? {
        if !identity.allows(None, crate::server::token::Permission::Admin)
            && !identity.allows_exec(adhoc_repo_hint(&state, &id).await?.as_deref())
        {
            return Err(ApiError::Forbidden);
        }
    } else {
        let repository = repo::Entity::find_by_id(&parent.repo_id)
            .one(&state.db)
            .await?
            .ok_or(ApiError::NotFound)?;
        access::require(
            &identity,
            &state,
            Some(&format!("{}/{}", repository.owner, repository.name)),
            crate::server::token::Permission::Admin,
        )
        .await?;
    }
    let _guard = state.run_control.lock().await;
    if state
        .evaluating
        .lock()
        .map_err(|_| ApiError::Internal(anyhow::anyhow!("evaluation registry panicked")))?
        .contains(&id)
    {
        return Err(ApiError::Conflict);
    }
    let tx = state.db.begin().await?;
    let current = run::Entity::find_by_id(&id)
        .one(&tx)
        .await?
        .ok_or(ApiError::NotFound)?;
    if !matches!(
        current.status.as_str(),
        "succeeded" | "failed" | "cancelled"
    ) {
        return Err(ApiError::Conflict);
    }
    let jobs = job::Entity::find()
        .filter(job::Column::RunId.eq(&id))
        .all(&tx)
        .await?;
    if jobs.iter().any(|j| j.status == "building") {
        return Err(ApiError::Conflict);
    }
    let mut candidate_logs = HashSet::new();
    if let Some(eval_log) = &current.eval_log_id {
        candidate_logs.insert(eval_log.clone());
    }
    let job_ids: Vec<String> = jobs.iter().map(|j| j.id.clone()).collect();
    for j in &jobs {
        if let Some(lid) = &j.log_id {
            candidate_logs.insert(lid.clone());
        }
    }
    if !job_ids.is_empty() {
        for att in build_attempt::Entity::find()
            .filter(build_attempt::Column::JobId.is_in(job_ids.clone()))
            .all(&tx)
            .await?
        {
            candidate_logs.insert(att.log_id);
        }
        publish_queue::Entity::delete_many()
            .filter(publish_queue::Column::JobId.is_in(job_ids))
            .filter(publish_queue::Column::Status.is_in(["succeeded", "failed", "cancelled"]))
            .exec(&tx)
            .await?;
    }
    run::Entity::delete_by_id(&id).exec(&tx).await?;

    let mut logs_to_remove = Vec::new();
    if !candidate_logs.is_empty() {
        let still_jobs: HashSet<String> = job::Entity::find()
            .select_only()
            .column(job::Column::LogId)
            .filter(job::Column::LogId.is_in(candidate_logs.iter().cloned()))
            .into_tuple::<Option<String>>()
            .all(&tx)
            .await?
            .into_iter()
            .flatten()
            .collect();
        let still_runs: HashSet<String> = run::Entity::find()
            .select_only()
            .column(run::Column::EvalLogId)
            .filter(run::Column::EvalLogId.is_in(candidate_logs.iter().cloned()))
            .into_tuple::<Option<String>>()
            .all(&tx)
            .await?
            .into_iter()
            .flatten()
            .collect();
        let still_reused: HashSet<String> = job_reuse::Entity::find()
            .select_only()
            .column(job_reuse::Column::SourceLogId)
            .filter(job_reuse::Column::SourceLogId.is_in(candidate_logs.iter().cloned()))
            .into_tuple::<Option<String>>()
            .all(&tx)
            .await?
            .into_iter()
            .flatten()
            .collect();
        let still_attempts: HashSet<String> = build_attempt::Entity::find()
            .select_only()
            .column(build_attempt::Column::LogId)
            .filter(build_attempt::Column::LogId.is_in(candidate_logs.iter().cloned()))
            .into_tuple::<String>()
            .all(&tx)
            .await?
            .into_iter()
            .collect();
        let orphan_ids: Vec<String> = candidate_logs
            .into_iter()
            .filter(|lid| {
                !still_jobs.contains(lid)
                    && !still_runs.contains(lid)
                    && !still_reused.contains(lid)
                    && !still_attempts.contains(lid)
            })
            .collect();
        if !orphan_ids.is_empty() {
            let rows = log::Entity::find()
                .filter(log::Column::Id.is_in(orphan_ids.clone()))
                .all(&tx)
                .await?;
            for row in rows {
                logs_to_remove.push(row.path);
            }
            log::Entity::delete_many()
                .filter(log::Column::Id.is_in(orphan_ids))
                .exec(&tx)
                .await?;
        }
    }
    tx.commit().await?;

    let _ = crate::server::roots::cleanup_run(&state, &id).await;
    let _ = tokio::fs::remove_dir_all(crate::server::ci::artifacts_directory(&state, &id)).await;
    let _ = tokio::fs::remove_dir_all(crate::server::cas::adhoc_dir(&state.config.state.path, &id))
        .await;
    for path in logs_to_remove {
        let _ = tokio::fs::remove_dir_all(path).await;
    }
    if let Ok(mut secrets) = state.ephemeral_secrets.lock() {
        secrets.remove(&id);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Default, Deserialize)]
struct PublicationsQuery {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    run_id: Option<String>,
    #[serde(default)]
    endpoint: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
}

async fn list_publications(
    State(state): State<AppState>,
    identity: Identity,
    Query(query): Query<PublicationsQuery>,
) -> Result<Json<Value>, ApiError> {
    let mut select =
        publish_queue::Entity::find().order_by_desc(publish_queue::Column::NextAttemptAt);
    if let Some(status) = &query.status {
        select = select.filter(publish_queue::Column::Status.eq(status));
    }
    let rows = select.all(&state.reader).await?;
    let payloads: HashMap<String, publish_payload::Model> = if rows.is_empty() {
        HashMap::new()
    } else {
        publish_payload::Entity::find()
            .filter(publish_payload::Column::Id.is_in(rows.iter().map(|r| r.id.clone())))
            .all(&state.reader)
            .await?
            .into_iter()
            .map(|p| (p.id.clone(), p))
            .collect()
    };
    let repos: HashMap<String, repo::Model> = repo::Entity::find()
        .all(&state.reader)
        .await?
        .into_iter()
        .map(|r| (r.id.clone(), r))
        .collect();
    let jobs: HashMap<String, job::Model> = if rows.is_empty() {
        HashMap::new()
    } else {
        job::Entity::find()
            .filter(job::Column::Id.is_in(rows.iter().map(|r| r.job_id.clone())))
            .all(&state.reader)
            .await?
            .into_iter()
            .map(|j| (j.id.clone(), j))
            .collect()
    };
    let runs: HashMap<String, run::Model> = if jobs.is_empty() {
        HashMap::new()
    } else {
        run::Entity::find()
            .filter(run::Column::Id.is_in(jobs.values().map(|j| j.run_id.clone())))
            .all(&state.reader)
            .await?
            .into_iter()
            .map(|r| (r.id.clone(), r))
            .collect()
    };
    let configured_endpoint = state
        .config
        .publish
        .bank_endpoint
        .as_ref()
        .map(|u| u.as_str().to_owned());

    let mut items = Vec::new();
    for row in rows {
        let snapshot: Option<publishing::Snapshot> = payloads
            .get(&row.id)
            .and_then(|p| serde_json::from_value(p.snapshot.clone()).ok());
        let job_row = jobs.get(&row.job_id);
        let run_row = job_row.and_then(|j| runs.get(&j.run_id));
        let repo_id = snapshot
            .as_ref()
            .map(|s| s.repo_id.clone())
            .or_else(|| run_row.map(|r| r.repo_id.clone()));
        let repo_row = repo_id.as_deref().and_then(|id| repos.get(id));
        if let Some(r) = repo_row
            && !super::can_read_repo(&identity, r)
        {
            continue;
        }
        let repo_full = snapshot
            .as_ref()
            .map(|s| format!("{}/{}", s.owner, s.project))
            .or_else(|| repo_row.map(|r| format!("{}/{}", r.owner, r.name)));
        let run_id = snapshot
            .as_ref()
            .map(|s| s.run_id.clone())
            .or_else(|| job_row.map(|j| j.run_id.clone()));
        if let Some(filter_repo) = &query.repo
            && repo_full.as_deref() != Some(filter_repo.as_str())
        {
            continue;
        }
        if let Some(filter_run) = &query.run_id
            && run_id.as_deref() != Some(filter_run.as_str())
        {
            continue;
        }
        if let Some(filter_ep) = &query.endpoint
            && configured_endpoint.as_deref() != Some(filter_ep.as_str())
        {
            continue;
        }
        let created_at = payloads.get(&row.id).map(|p| p.created_at);
        items.push(json!({
            "id": row.id,
            "job_id": row.job_id,
            "run_id": run_id,
            "repo": repo_full,
            "attr": snapshot.as_ref().map(|s| s.attr.as_str()),
            "branch": snapshot.as_ref().map(|s| s.branch.as_str()),
            "target_cache": row.target_cache,
            "pin_name": row.pin_name,
            "endpoint": configured_endpoint,
            "status": row.status,
            "attempts": row.attempts,
            "last_error": row.last_error,
            "next_attempt_at": row.next_attempt_at,
            "created_at": created_at,
        }));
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

#[derive(Default, Deserialize)]
struct RetryFailedRequest {
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    run_id: Option<String>,
}

async fn retry_failed_publications(
    State(state): State<AppState>,
    identity: Identity,
    Query(query): Query<RetryFailedRequest>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let body_req: RetryFailedRequest = parse_optional_json(&body)?;
    let filter_repo = query.repo.or(body_req.repo);
    let filter_run = query.run_id.or(body_req.run_id);

    if let Some(target_repo) = &filter_repo {
        access::require(
            &identity,
            &state,
            Some(target_repo),
            crate::server::token::Permission::Control,
        )
        .await?;
    } else if let Some(target_run) = &filter_run {
        authorize(&state, &identity, target_run).await?;
    } else {
        access::require(
            &identity,
            &state,
            None,
            crate::server::token::Permission::Admin,
        )
        .await?;
    }

    let failed = publish_queue::Entity::find()
        .filter(publish_queue::Column::Status.eq("failed"))
        .all(&state.db)
        .await?;
    let mut retried = Vec::new();
    let mut skipped = Vec::new();
    for row in failed {
        let payload = publish_payload::Entity::find_by_id(&row.id)
            .one(&state.db)
            .await?;
        let snapshot: Option<publishing::Snapshot> =
            payload.and_then(|p| serde_json::from_value(p.snapshot).ok());
        if let Some(ref want_repo) = filter_repo {
            let actual = snapshot
                .as_ref()
                .map(|s| format!("{}/{}", s.owner, s.project));
            if actual.as_deref() != Some(want_repo.as_str()) {
                continue;
            }
        }
        if let Some(ref want_run) = filter_run {
            let actual = snapshot.as_ref().map(|s| s.run_id.as_str());
            if actual != Some(want_run.as_str()) {
                continue;
            }
        }
        match publishing::retry_failed(&state, &row.id).await {
            Ok(true) => retried.push(row.id),
            Ok(false) => {}
            Err(error) => skipped.push(json!({"id": row.id, "error": format!("{error:#}")})),
        }
    }
    Ok(Json(json!({
        "retried": retried.len(),
        "ids": retried,
        "skipped": skipped,
    })))
}

pub(crate) async fn retry_publication(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let publication = publish_queue::Entity::find_by_id(&id)
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)?;
    let job = job::Entity::find_by_id(&publication.job_id)
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)?;
    authorize(&state, &identity, &job.run_id).await?;
    if !crate::server::publishing::retry_failed(&state, &id)
        .await
        .map_err(|error| ApiError::BadRequest(format!("{error:#}")))?
    {
        return Err(ApiError::NotFound);
    }
    Ok(Json(
        json!({"id": id, "run_id": job.run_id, "status": "queued"}),
    ))
}

pub(crate) async fn override_publication(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    access::require(
        &identity,
        &state,
        None,
        crate::server::token::Permission::Admin,
    )
    .await?;
    let publication = publish_queue::Entity::find_by_id(&id)
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)?;
    let job = job::Entity::find_by_id(&publication.job_id)
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)?;
    if !crate::server::publishing::override_pin_and_retry(&state, &id)
        .await
        .map_err(|error| ApiError::BadRequest(format!("{error:#}")))?
    {
        return Err(ApiError::NotFound);
    }
    Ok(Json(json!({
        "id": id,
        "run_id": job.run_id,
        "pin_name": publication.pin_name,
        "status": "queued",
        "overridden": true,
    })))
}

async fn cancel_failed_publications(
    State(state): State<AppState>,
    identity: Identity,
    Query(query): Query<RetryFailedRequest>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let body_req: RetryFailedRequest = parse_optional_json(&body)?;
    let filter_repo = query.repo.or(body_req.repo);
    let filter_run = query.run_id.or(body_req.run_id);

    if let Some(target_repo) = &filter_repo {
        access::require(
            &identity,
            &state,
            Some(target_repo),
            crate::server::token::Permission::Control,
        )
        .await?;
    } else if let Some(target_run) = &filter_run {
        authorize(&state, &identity, target_run).await?;
    } else {
        access::require(
            &identity,
            &state,
            None,
            crate::server::token::Permission::Admin,
        )
        .await?;
    }

    let failed = publish_queue::Entity::find()
        .filter(publish_queue::Column::Status.eq("failed"))
        .all(&state.db)
        .await?;
    let mut cancelled = Vec::new();
    let mut skipped = Vec::new();
    for row in failed {
        let payload = publish_payload::Entity::find_by_id(&row.id)
            .one(&state.db)
            .await?;
        let snapshot: Option<publishing::Snapshot> =
            payload.and_then(|p| serde_json::from_value(p.snapshot).ok());
        if let Some(ref want_repo) = filter_repo {
            let actual = snapshot
                .as_ref()
                .map(|s| format!("{}/{}", s.owner, s.project));
            if actual.as_deref() != Some(want_repo.as_str()) {
                continue;
            }
        }
        if let Some(ref want_run) = filter_run {
            let actual = snapshot.as_ref().map(|s| s.run_id.as_str());
            if actual != Some(want_run.as_str()) {
                continue;
            }
        }
        match publishing::cancel_publication(&state, &row.id).await {
            Ok(true) => cancelled.push(row.id),
            Ok(false) => {}
            Err(error) => skipped.push(json!({"id": row.id, "error": format!("{error:#}")})),
        }
    }
    Ok(Json(json!({
        "cancelled": cancelled.len(),
        "ids": cancelled,
        "skipped": skipped,
    })))
}

pub(crate) async fn cancel_publication(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let publication = publish_queue::Entity::find_by_id(&id)
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)?;
    let run_id = if let Some(job) = job::Entity::find_by_id(&publication.job_id)
        .one(&state.db)
        .await?
    {
        authorize(&state, &identity, &job.run_id).await?;
        Some(job.run_id)
    } else {
        access::require(
            &identity,
            &state,
            None,
            crate::server::token::Permission::Admin,
        )
        .await?;
        None
    };
    if !crate::server::publishing::cancel_publication(&state, &id)
        .await
        .map_err(|error| ApiError::BadRequest(format!("{error:#}")))?
    {
        return Err(ApiError::NotFound);
    }
    Ok(Json(
        json!({"id": id, "run_id": run_id, "status": "cancelled"}),
    ))
}

pub(crate) async fn restart_job(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let job = job::Entity::find_by_id(&id)
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)?;
    if job.status == "interrupted" {
        let parent = authorize(&state, &identity, &job.run_id).await?;
        authorize_adhoc_restart(&state, &identity, &parent).await?;
        let requeued = job::Entity::update_many()
            .col_expr(job::Column::Status, Expr::value("queued"))
            .col_expr(job::Column::Error, Expr::value(Option::<String>::None))
            .col_expr(job::Column::StartedAt, Expr::value(Option::<i64>::None))
            .col_expr(job::Column::FinishedAt, Expr::value(Option::<i64>::None))
            .filter(job::Column::Id.eq(&id))
            .filter(job::Column::Status.eq("interrupted"))
            .exec(&state.db)
            .await?;
        if requeued.rows_affected != 1 {
            return Err(ApiError::Conflict);
        }
        state.dispatch.notify_one();
        return Ok(Json(
            json!({"id": job.run_id, "run_id": job.run_id, "status": "queued"}),
        ));
    }
    schedule_restart(&state, &identity, &job.run_id, Some(&id), false, None).await
}

async fn schedule_restart(
    state: &AppState,
    identity: &Identity,
    id: &str,
    selected: Option<&str>,
    require_enabled: bool,
    event: Option<&crate::server::rules::Event>,
) -> Result<Json<Value>, ApiError> {
    let parent = authorize(state, identity, id).await?;
    authorize_adhoc_restart(state, identity, &parent).await?;
    let _guard = state.run_control.lock().await;
    if state
        .evaluating
        .lock()
        .map_err(|_| ApiError::Internal(anyhow::anyhow!("evaluation registry panicked")))?
        .contains(id)
    {
        return Err(ApiError::Conflict);
    }
    let tx = state.db.begin().await?;
    let parent = run::Entity::find_by_id(id)
        .one(&tx)
        .await?
        .ok_or(ApiError::NotFound)?;
    if require_enabled
        && repo::Entity::update_many()
            .col_expr(
                repo::Column::Enabled,
                Expr::col(repo::Column::Enabled).into(),
            )
            .filter(repo::Column::Id.eq(&parent.repo_id))
            .filter(repo::Column::Enabled.eq(true))
            .exec(&tx)
            .await?
            .rows_affected
            == 0
    {
        return Err(ApiError::Conflict);
    }
    if !matches!(parent.status.as_str(), "succeeded" | "failed" | "cancelled")
        || job::Entity::find()
            .filter(job::Column::RunId.eq(id))
            .filter(job::Column::Status.eq("building"))
            .one(&tx)
            .await?
            .is_some()
    {
        return Err(ApiError::Conflict);
    }
    if let Some(selected) = selected {
        let target = job::Entity::find_by_id(selected)
            .one(&tx)
            .await?
            .ok_or(ApiError::NotFound)?;
        if target.run_id != id
            || !matches!(
                target.status.as_str(),
                "succeeded" | "cached" | "failed" | "skipped" | "cancelled"
            )
        {
            return Err(ApiError::Conflict);
        }
        let jobs = job::Entity::find()
            .filter(job::Column::RunId.eq(id))
            .all(&tx)
            .await?;
        job_restart::Entity::delete_many()
            .filter(job_restart::Column::Id.is_in(jobs.into_iter().map(|job| job.id)))
            .exec(&tx)
            .await?;
        job_restart::ActiveModel {
            id: Set(selected.into()),
        }
        .insert(&tx)
        .await?;
        job::Entity::update_many()
            .col_expr(job::Column::Status, Expr::value("queued"))
            .col_expr(job::Column::Error, Expr::value(Option::<String>::None))
            .col_expr(job::Column::FinishedAt, Expr::value(Option::<i64>::None))
            .filter(job::Column::Id.eq(selected))
            .exec(&tx)
            .await?;
        job_runtime::Entity::update_many()
            .col_expr(job_runtime::Column::CancelRequested, Expr::value(false))
            .filter(job_runtime::Column::Id.eq(selected))
            .exec(&tx)
            .await?;
        job_reuse::Entity::delete_by_id(selected).exec(&tx).await?;
    } else {
        job::Entity::delete_many()
            .filter(job::Column::RunId.eq(id))
            .exec(&tx)
            .await?;
    }
    crate::server::roots::cleanup_run(state, id).await?;
    run_policy::Entity::insert(run_policy::ActiveModel {
        id: Set(id.into()),
        reuse_failures: Set(false),
    })
    .on_conflict(
        OnConflict::column(run_policy::Column::Id)
            .update_column(run_policy::Column::ReuseFailures)
            .to_owned(),
    )
    .exec(&tx)
    .await?;
    if let Some(event) = event {
        crate::server::rules::record(&tx, id, event).await?;
    }
    run::Entity::update_many()
        .col_expr(run::Column::Status, Expr::value("queued"))
        .col_expr(run::Column::StartedAt, Expr::value(Option::<i64>::None))
        .col_expr(run::Column::FinishedAt, Expr::value(Option::<i64>::None))
        .col_expr(run::Column::EvalLogId, Expr::value(Option::<String>::None))
        .col_expr(run::Column::TreeHash, Expr::value(Option::<String>::None))
        .col_expr(run::Column::Error, Expr::value(Option::<String>::None))
        .col_expr(
            run::Column::Config,
            Expr::value(
                if event.is_none() && parent.config.get("recipes").is_some() {
                    parent.config.clone()
                } else {
                    json!({})
                },
            ),
        )
        .filter(run::Column::Id.eq(id))
        .exec(&tx)
        .await?;
    crate::server::feed::record_run(&tx, id).await?;
    tx.commit().await?;
    state.feed.notify();
    Ok(Json(
        json!({"id": selected.unwrap_or(id), "run_id": id, "status": "queued"}),
    ))
}
