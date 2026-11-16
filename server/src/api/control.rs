use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::post,
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set, TransactionTrait,
    sea_query::{Expr, OnConflict},
};
use serde_json::{Value, json};

use super::ApiError;
use crate::{
    AppState, access,
    access::Identity,
    database::{
        self,
        entities::{
            job, job_restart, job_reuse, job_runtime, publish_queue, repo, run, run_policy,
        },
    },
    scheduler,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/runs/{id}/cancel", post(cancel))
        .route("/api/v1/runs/{id}/restart", post(restart))
        .route("/api/v1/jobs/{id}/restart", post(restart_job))
        .route("/api/v1/publications/{id}/retry", post(retry_publication))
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
    let repo = repo::Entity::find_by_id(&parent.repo_id)
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)?;
    access::require(
        identity,
        state,
        Some(&format!("{}/{}", repo.owner, repo.name)),
        muros_token::Permission::Control,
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
    job::Entity::update_many()
        .col_expr(job::Column::Status, Expr::value("skipped"))
        .col_expr(job::Column::FinishedAt, Expr::value(database::now()))
        .filter(job::Column::RunId.eq(id))
        .filter(job::Column::Status.eq("queued"))
        .exec(&tx)
        .await?;
    crate::feed::record_run(&tx, id).await?;
    tx.commit().await?;
    state.feed.notify();
    scheduler::finish_run(state, id).await?;
    state.dispatch.notify_one();
    Ok(true)
}

pub(crate) async fn restart(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    schedule_restart(&state, &identity, &id, None, false, None).await
}

pub(crate) async fn restart_enabled(
    state: &AppState,
    identity: &Identity,
    id: &str,
    event: &crate::rules::Event,
) -> Result<Json<Value>, ApiError> {
    schedule_restart(state, identity, id, None, true, Some(event)).await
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
    if !crate::publishing::retry_failed(&state, &id)
        .await
        .map_err(|error| ApiError::BadRequest(format!("{error:#}")))?
    {
        return Err(ApiError::NotFound);
    }
    Ok(Json(
        json!({"id": id, "run_id": job.run_id, "status": "queued"}),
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
        authorize(&state, &identity, &job.run_id).await?;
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
    event: Option<&crate::rules::Event>,
) -> Result<Json<Value>, ApiError> {
    authorize(state, identity, id).await?;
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
                "succeeded" | "cached" | "failed" | "skipped"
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
    crate::roots::cleanup_run(state, id).await?;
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
        crate::rules::record(&tx, id, event).await?;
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
    crate::feed::record_run(&tx, id).await?;
    tx.commit().await?;
    state.feed.notify();
    Ok(Json(
        json!({"id": selected.unwrap_or(id), "run_id": id, "status": "queued"}),
    ))
}
