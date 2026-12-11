use std::{path::Path, sync::Arc};

use anyhow::Result;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, JoinType, QueryFilter, QueryOrder,
    QuerySelect, QueryTrait, TransactionTrait, sea_query::Expr,
};

use crate::server::{
    AppState,
    database::{
        self,
        entities::{job, job_reuse, job_runtime, log, run, run_policy},
    },
    logs::LiveLog,
    roots, scheduler,
};

pub enum Candidate {
    None,
    Success,
    Failure(Box<job_reuse::Model>),
}

pub async fn lookup(
    state: &AppState,
    parent: &run::Model,
    target: &job::Model,
) -> Result<Candidate> {
    if target.run_id == parent.id
        && let Some(candidate) = alias(state, parent, target).await?
    {
        return Ok(candidate);
    }
    if parent.repo_id == crate::server::api::exec::ADHOC_REPO_ID {
        return Ok(Candidate::None);
    }
    let Some(tree) = &parent.tree_hash else {
        return Ok(Candidate::None);
    };
    let parents = run::Entity::find()
        .filter(run::Column::RepoId.eq(&parent.repo_id))
        .filter(run::Column::TreeHash.eq(tree))
        .filter(run::Column::Id.ne(&parent.id))
        .filter(run::Column::Status.is_in(["building", "succeeded", "failed"]))
        .select_only()
        .column(run::Column::Id)
        .into_query();
    let previous = job::Entity::find()
        .filter(job::Column::RunId.in_subquery(parents))
        .filter(job::Column::Attr.eq(&target.attr))
        .filter(job::Column::System.eq(&target.system))
        .filter(job::Column::DrvPath.eq(&target.drv_path))
        .filter(job::Column::Status.is_in(["succeeded", "cached", "failed"]))
        .filter(job::Column::FinishedAt.is_not_null())
        .join(
            JoinType::LeftJoin,
            job::Entity::belongs_to(job_reuse::Entity)
                .from(job::Column::Id)
                .to(job_reuse::Column::Id)
                .into(),
        )
        .order_by_desc(Expr::cust(
            "COALESCE(job_reuse.source_finished_at, job.finished_at)",
        ))
        .order_by_desc(job::Column::FinishedAt)
        .order_by_desc(job::Column::Id)
        .select_also(job_reuse::Entity)
        .one(&state.db)
        .await?;
    let Some((previous, origin)) = previous else {
        return Ok(Candidate::None);
    };
    if previous.status != "failed" {
        return Ok(
            if roots::available(&scheduler::output_paths(&previous.outputs)).await? {
                Candidate::Success
            } else {
                Candidate::None
            },
        );
    }
    if target.cache_status != "notBuilt" {
        return Ok(Candidate::None);
    }
    if roots::available(&scheduler::output_paths(&target.outputs)).await? {
        return Ok(Candidate::Success);
    }
    if run_policy::Entity::find_by_id(&parent.id)
        .one(&state.db)
        .await?
        .is_some_and(|policy| !policy.reuse_failures)
    {
        return Ok(Candidate::None);
    }
    let mut source = origin.unwrap_or(job_reuse::Model {
        id: String::new(),
        source_run_id: previous.run_id,
        source_job_id: previous.id,
        source_log_id: previous.log_id,
        source_finished_at: previous.finished_at.unwrap(),
        source_error: previous.error,
    });
    if !source.source_error.as_deref().is_some_and(reusable_failure) {
        return Ok(Candidate::None);
    }
    source.id = target.id.clone();
    Ok(Candidate::Failure(Box::new(source)))
}

async fn alias(
    state: &AppState,
    parent: &run::Model,
    target: &job::Model,
) -> Result<Option<Candidate>> {
    let previous = job::Entity::find()
        .filter(job::Column::RunId.eq(&parent.id))
        .filter(job::Column::Id.ne(&target.id))
        .filter(job::Column::DrvPath.eq(&target.drv_path))
        .filter(job::Column::System.eq(&target.system))
        .filter(job::Column::Status.is_in(["succeeded", "cached", "failed"]))
        .filter(job::Column::FinishedAt.is_not_null())
        .order_by_desc(job::Column::FinishedAt)
        .order_by_asc(job::Column::Id)
        .one(&state.db)
        .await?;
    let Some(previous) = previous else {
        return Ok(None);
    };
    if roots::available(&scheduler::output_paths(&previous.outputs)).await? {
        return Ok(Some(Candidate::Success));
    }
    if previous.status != "failed" || target.cache_status != "notBuilt" {
        return Ok(None);
    }
    if !previous.error.as_deref().is_some_and(reusable_failure) {
        return Ok(None);
    }
    if run_policy::Entity::find_by_id(&parent.id)
        .one(&state.db)
        .await?
        .is_some_and(|policy| !policy.reuse_failures)
    {
        return Ok(None);
    }
    let mut source = job_reuse::Entity::find_by_id(&previous.id)
        .one(&state.db)
        .await?
        .unwrap_or(job_reuse::Model {
            id: target.id.clone(),
            source_run_id: parent.id.clone(),
            source_job_id: previous.id,
            source_log_id: previous.log_id,
            source_finished_at: previous.finished_at.unwrap(),
            source_error: previous.error,
        });
    if !source.source_error.as_deref().is_some_and(reusable_failure) {
        return Ok(None);
    }
    source.id = target.id.clone();
    Ok(Some(Candidate::Failure(Box::new(source))))
}

fn reusable_failure(error: &str) -> bool {
    let Some(diagnostic) = error
        .strip_prefix("nix build exited with exit status: 100: ")
        .or_else(|| {
            error
                .strip_prefix("nix build exited with exit status: 1: ")
                .filter(|text| {
                    text.contains("Reason: builder failed with exit code ")
                        || (text.contains("builder for '")
                            && text.contains("' failed with exit code "))
                })
        })
    else {
        return false;
    };
    let diagnostic = diagnostic.to_ascii_lowercase();
    ![
        "timed out",
        "timeout",
        "silent",
        "signal",
        "killed",
        "out of memory",
        "out-of-memory",
        "no space left",
        "disk quota",
        "resource temporarily unavailable",
        "connection",
        "unable to download",
        "unexpected end-of-file",
        "broken pipe",
        "name resolution",
        "network",
        "cannot allocate memory",
        "exit code 137",
        "exit code 143",
    ]
    .iter()
    .any(|marker| diagnostic.contains(marker))
}

pub async fn replay_log(
    state: &AppState,
    source: &job_reuse::Model,
    capture: &Arc<LiveLog>,
) -> Result<()> {
    capture
        .append(
            format!(
                "[cast: reusing failed result from job {} in run {}]\n",
                source.source_job_id, source.source_run_id
            )
            .into_bytes(),
        )
        .await?;
    let previous = async {
        if let Some(id) = &source.source_log_id
            && let Some(record) = log::Entity::find_by_id(id).one(&state.db).await?
        {
            return Ok::<_, anyhow::Error>(Some(
                state
                    .logs
                    .snapshot(id, Path::new(&record.path))
                    .await?
                    .bytes,
            ));
        }
        Ok(None)
    }
    .await;
    match previous {
        Ok(Some(bytes)) => capture.append(bytes).await?,
        _ => {
            capture
                .append(b"[cast: source log unavailable]\n".to_vec())
                .await?
        }
    }
    capture
        .append(
            format!(
                "\n[cast: reused failure: {}]\n",
                source
                    .source_error
                    .as_deref()
                    .unwrap_or("previous build failed")
            )
            .into_bytes(),
        )
        .await
}

pub async fn finish_failure(
    state: &AppState,
    source: job_reuse::Model,
    generation: &str,
    cancelled: bool,
) -> Result<()> {
    let tx = state.db.begin().await?;
    let current = job::Entity::find_by_id(&source.id).one(&tx).await?;
    if current
        .is_none_or(|job| job.status != "building" || job.log_id.as_deref() != Some(generation))
    {
        return Ok(());
    }
    let cancelled = cancelled
        || job_runtime::Entity::find_by_id(&source.id)
            .one(&tx)
            .await?
            .is_some_and(|runtime| runtime.cancel_requested);
    let error = if cancelled {
        Some("build cancelled before failure reuse".to_owned())
    } else {
        source
            .source_error
            .clone()
            .or_else(|| Some("previous build failed".into()))
    };
    job::Entity::update_many()
        .col_expr(
            job::Column::Status,
            Expr::value(if cancelled { "skipped" } else { "failed" }),
        )
        .col_expr(job::Column::Error, Expr::value(error))
        .col_expr(job::Column::FinishedAt, Expr::value(database::now()))
        .filter(job::Column::Id.eq(&source.id))
        .exec(&tx)
        .await?;
    if !cancelled {
        source.into_active_model().insert(&tx).await?;
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests;
