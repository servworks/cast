use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::PathBuf,
    time::Duration,
};

use crate::server::core::{
    publish::{Endpoints, Publisher},
    repo_config::RepoConfig,
};
use anyhow::{Context, Result, ensure};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, Set, TransactionTrait,
    sea_query::{Expr, OnConflict},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{io::AsyncReadExt, process::Command, sync::watch, task::JoinSet};

use crate::server::{
    AppState,
    database::{
        self,
        entities::{
            job, job_runtime, pin_generation, pin_owner, publish_payload, publish_queue, repo,
            repo_cache, run,
        },
    },
    scheduler,
};

const PENDING: [&str; 3] = ["queued", "uploading", "post-build"];

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub repo_id: String,
    pub owner: String,
    pub project: String,
    pub url: String,
    pub run_id: String,
    pub generation: String,
    pub branch: String,
    pub default_branch: String,
    pub revision: String,
    pub tree: Option<String>,
    pub attr: String,
    pub system: String,
    pub drv_path: String,
    pub outputs: BTreeMap<String, String>,
    pub run_created_at: i64,
    pub cached: bool,
    pub publish: bool,
    pub commands: Vec<Vec<String>>,
}

impl Snapshot {
    fn paths(&self) -> Vec<String> {
        self.outputs.values().cloned().collect()
    }

    fn primary(&self) -> Result<&str> {
        self.outputs
            .get("out")
            .or_else(|| {
                (self.outputs.len() == 1)
                    .then(|| self.outputs.values().next())
                    .flatten()
            })
            .map(String::as_str)
            .context("multiple outputs without a primary out output")
    }
}

fn root_directory(state: &AppState, id: &str) -> Result<PathBuf> {
    crate::server::core::api::validate_repo_component(id)?;
    Ok(state.config.build.gc_roots.join("publish").join(id))
}

async fn retain(state: &AppState, id: &str, snapshot: &Snapshot) -> Result<()> {
    ensure!(
        !snapshot.outputs.is_empty(),
        "cannot retain empty publication outputs"
    );
    let directory = root_directory(state, id)?;
    tokio::fs::create_dir_all(&directory).await?;
    for (index, path) in snapshot.outputs.values().enumerate() {
        crate::server::core::eval::validate_store_path(path)?;
        let root = directory.join(index.to_string());
        match tokio::fs::read_link(&root).await {
            Ok(existing) => ensure!(
                existing == std::path::Path::new(path),
                "publication root has changed"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                tokio::fs::symlink(path, root).await?
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

async fn release(state: &AppState, id: &str) -> Result<()> {
    match tokio::fs::remove_dir_all(root_directory(state, id)?).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub async fn enqueue(
    state: &AppState,
    parent: &run::Model,
    target: &job::Model,
    generation: &str,
    outputs: BTreeMap<String, String>,
    cached: bool,
) -> Result<bool> {
    let publishing = state.config.publish.bank_endpoint.is_some();
    if (!publishing && state.config.build.post_build.is_empty())
        || target
            .attr
            .starts_with(&format!("{}::", crate::server::pipeline::jobs::ENV))
    {
        return Ok(false);
    }
    if !crate::server::rules::trusted(state, &parent.id).await? {
        return Ok(false);
    }
    if crate::server::database::entities::adhoc_run::Entity::find_by_id(&parent.id)
        .one(&state.db)
        .await?
        .is_some()
    {
        return Ok(false);
    }
    let repo = repo::Entity::find_by_id(&parent.repo_id)
        .one(&state.db)
        .await?
        .context("publication repository removed")?;
    let config = RepoConfig::from_snapshot(parent.config.clone())?;
    let destination = config.publish_target_with_default(
        &target.attr,
        &target.system,
        parent.branch == repo.default_branch,
        &state.config.publish.default_cache,
    )?;
    let allowed = permitted_caches(state, &repo.id).await?;
    if publishing && !allowed.contains(&destination.cache) {
        return Err(crate::server::core::publish::permanent(anyhow::anyhow!(
            "cache {} is not allowed for {}/{}; allowed: {}",
            destination.cache,
            repo.owner,
            repo.name,
            allowed.join(", ")
        )));
    }
    let snapshot = Snapshot {
        repo_id: repo.id,
        owner: repo.owner,
        project: repo.name,
        url: repo.url,
        run_id: parent.id.clone(),
        generation: generation.into(),
        branch: parent.branch.clone(),
        default_branch: repo.default_branch,
        revision: parent.commit.clone(),
        tree: parent.tree_hash.clone(),
        attr: target.attr.clone(),
        system: target.system.clone(),
        drv_path: target.drv_path.clone(),
        outputs,
        run_created_at: parent.created_at,
        cached,
        publish: publishing,
        commands: state.config.build.post_build.clone(),
    };
    let id = uuid::Uuid::new_v4().to_string();
    retain(state, &id, &snapshot).await?;
    let tx = state.db.begin().await?;
    let current = job::Entity::find_by_id(&target.id)
        .one(&tx)
        .await?
        .context("publication job removed")?;
    ensure!(
        current.status == "building" && current.log_id.as_deref() == Some(generation),
        "publication build attempt changed"
    );
    let now = database::now();
    publish_queue::ActiveModel {
        id: Set(id.clone()),
        job_id: Set(target.id.clone()),
        target_cache: Set(destination.cache),
        pin_name: Set(destination.pin),
        attempts: Set(0),
        last_error: Set(None),
        next_attempt_at: Set(now),
        status: Set(if publishing { "queued" } else { "post-build" }.into()),
    }
    .insert(&tx)
    .await?;
    publish_payload::ActiveModel {
        id: Set(id),
        snapshot: Set(serde_json::to_value(&snapshot)?),
        created_at: Set(now),
        post_index: Set(0),
    }
    .insert(&tx)
    .await?;
    job::Entity::update_many()
        .col_expr(
            job::Column::Outputs,
            Expr::value(serde_json::to_value(snapshot.paths())?),
        )
        .filter(job::Column::Id.eq(&target.id))
        .exec(&tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

pub async fn owns_attempt(state: &AppState, target: &job::Model) -> Result<bool> {
    for queued in publish_queue::Entity::find()
        .filter(publish_queue::Column::JobId.eq(&target.id))
        .filter(publish_queue::Column::Status.is_in(PENDING))
        .all(&state.db)
        .await?
    {
        if let Some(payload) = publish_payload::Entity::find_by_id(queued.id)
            .one(&state.db)
            .await?
        {
            let snapshot: Snapshot = serde_json::from_value(payload.snapshot)?;
            if target.log_id.as_deref() == Some(&snapshot.generation) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

async fn seed_pin_owners(state: &AppState) -> Result<()> {
    let config = &state.config.publish;
    let Some(endpoint) = config
        .pin_endpoint
        .as_ref()
        .or(config.bank_endpoint.as_ref())
    else {
        return Ok(());
    };
    for generation in pin_generation::Entity::find().all(&state.db).await? {
        if pin_owner::Entity::find_by_id(&generation.id)
            .one(&state.db)
            .await?
            .is_some()
        {
            continue;
        }
        let Some(queued) = publish_queue::Entity::find_by_id(&generation.publication_id)
            .one(&state.db)
            .await?
        else {
            continue;
        };
        let Some(name) = queued.pin_name else {
            continue;
        };
        let (base, key) = pin_key(endpoint, &name)?;
        let Some(payload) = publish_payload::Entity::find_by_id(&queued.id)
            .one(&state.db)
            .await?
        else {
            continue;
        };
        let snapshot: Snapshot = serde_json::from_value(payload.snapshot)?;
        if key == generation.id
            && repo::Entity::find_by_id(&snapshot.repo_id)
                .one(&state.db)
                .await?
                .is_some()
        {
            pin_owner::ActiveModel {
                id: Set(key),
                repo_id: Set(snapshot.repo_id),
                endpoint: Set(base.to_string()),
                name: Set(name),
                claimed_at: Set(database::now()),
            }
            .insert(&state.db)
            .await?;
        }
    }
    Ok(())
}

pub async fn recover(state: &AppState) -> Result<()> {
    seed_pin_owners(state).await?;
    publish_queue::Entity::update_many()
        .col_expr(publish_queue::Column::Status, Expr::value("queued"))
        .filter(publish_queue::Column::Status.eq("uploading"))
        .exec(&state.db)
        .await?;
    let mut retained = std::collections::HashSet::new();
    for blocked in publish_queue::Entity::find()
        .filter(publish_queue::Column::Status.eq("blocked"))
        .all(&state.db)
        .await?
    {
        retained.insert(blocked.id);
    }
    for queued in publish_queue::Entity::find()
        .filter(publish_queue::Column::Status.is_in(PENDING))
        .all(&state.db)
        .await?
    {
        if let Some(payload) = publish_payload::Entity::find_by_id(&queued.id)
            .one(&state.db)
            .await?
        {
            let snapshot: Snapshot = serde_json::from_value(payload.snapshot)?;
            retain(state, &queued.id, &snapshot).await?;
            retained.insert(queued.id);
        } else {
            publish_queue::Entity::update_many()
                .col_expr(publish_queue::Column::Status, Expr::value("blocked"))
                .col_expr(publish_queue::Column::LastError, Expr::value("legacy publication has no immutable payload; administrator repair required"))
                .filter(publish_queue::Column::Id.eq(&queued.id)).exec(&state.db).await?;
            retained.insert(queued.id);
        }
    }
    let directory = state.config.build.gc_roots.join("publish");
    let mut entries = match tokio::fs::read_dir(directory).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    while let Some(entry) = entries.next_entry().await? {
        if let Some(id) = entry.file_name().to_str()
            && !retained.contains(id)
        {
            release(state, id).await?;
        }
    }
    Ok(())
}

async fn cancelled(
    state: &AppState,
    queued: &publish_queue::Model,
    snapshot: &Snapshot,
) -> Result<bool> {
    let current = job::Entity::find_by_id(&queued.job_id)
        .one(&state.db)
        .await?;
    let Some(current) = current.filter(|current| {
        current.status == "building" && current.log_id.as_deref() == Some(&snapshot.generation)
    }) else {
        return Ok(false);
    };
    let runtime = job_runtime::Entity::find_by_id(&current.id)
        .one(&state.db)
        .await?;
    if runtime.is_some_and(|runtime| runtime.cancel_requested) {
        return Ok(true);
    }
    Ok(state.config.build.cancel_running
        && run::Entity::find_by_id(&snapshot.run_id)
            .one(&state.db)
            .await?
            .is_some_and(|run| run.status == "cancelled"))
}

async fn finish(
    state: &AppState,
    queued: &publish_queue::Model,
    snapshot: &Snapshot,
    cancelled: bool,
) -> Result<()> {
    let tx = state.db.begin().await?;
    publish_queue::Entity::update_many()
        .col_expr(
            publish_queue::Column::Status,
            Expr::value(if cancelled { "cancelled" } else { "succeeded" }),
        )
        .col_expr(
            publish_queue::Column::LastError,
            Expr::value(Option::<String>::None),
        )
        .filter(publish_queue::Column::Id.eq(&queued.id))
        .exec(&tx)
        .await?;
    job::Entity::update_many()
        .col_expr(
            job::Column::Status,
            Expr::value(if cancelled {
                "skipped"
            } else if snapshot.cached {
                "cached"
            } else {
                "succeeded"
            }),
        )
        .col_expr(job::Column::FinishedAt, Expr::value(database::now()))
        .filter(job::Column::Id.eq(&queued.job_id))
        .filter(job::Column::LogId.eq(&snapshot.generation))
        .filter(job::Column::Status.eq("building"))
        .exec(&tx)
        .await?;
    tx.commit().await?;
    release(state, &queued.id).await?;
    scheduler::finish_run(state, &snapshot.run_id).await
}

async fn fail(state: &AppState, queued: &publish_queue::Model, message: &str) -> Result<()> {
    let payload = publish_payload::Entity::find_by_id(&queued.id)
        .one(&state.db)
        .await?
        .context("publication payload missing")?;
    let snapshot: Snapshot = serde_json::from_value(payload.snapshot)?;
    let tx = state.db.begin().await?;
    publish_queue::Entity::update_many()
        .col_expr(publish_queue::Column::Status, Expr::value("failed"))
        .col_expr(publish_queue::Column::LastError, Expr::value(message))
        .filter(publish_queue::Column::Id.eq(&queued.id))
        .filter(publish_queue::Column::Status.is_in(PENDING))
        .exec(&tx)
        .await?;
    job::Entity::update_many()
        .col_expr(job::Column::Status, Expr::value("failed"))
        .col_expr(
            job::Column::Error,
            Expr::value(format!("publication failed: {message}")),
        )
        .col_expr(job::Column::FinishedAt, Expr::value(database::now()))
        .filter(job::Column::Id.eq(&queued.job_id))
        .filter(job::Column::LogId.eq(&snapshot.generation))
        .filter(job::Column::Status.eq("building"))
        .exec(&tx)
        .await?;
    tx.commit().await?;
    release(state, &queued.id).await?;
    crate::server::webhooks::dispatch(
        state,
        "publication.failed",
        Some((snapshot.owner.clone(), snapshot.project.clone())),
        serde_json::json!({
            "publication_id": queued.id,
            "job_id": queued.job_id,
            "run_id": snapshot.run_id,
            "repo": format!("{}/{}", snapshot.owner, snapshot.project),
            "attr": snapshot.attr,
            "target_cache": queued.target_cache,
            "error": message,
        }),
    );
    scheduler::finish_run(state, &snapshot.run_id).await
}

pub async fn retry_failed(state: &AppState, id: &str) -> Result<bool> {
    let Some(queued) = publish_queue::Entity::find_by_id(id).one(&state.db).await? else {
        return Ok(false);
    };
    ensure!(
        queued.status == "failed",
        "only failed publications can be retried"
    );
    let payload = publish_payload::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .context("publication payload missing")?;
    let snapshot: Snapshot = serde_json::from_value(payload.snapshot)?;
    let _control = state.run_control.lock().await;
    retain(state, id, &snapshot).await?;
    let tx = state.db.begin().await?;
    let job = job::Entity::update_many()
        .col_expr(job::Column::Status, Expr::value("building"))
        .col_expr(job::Column::Error, Expr::value(Option::<String>::None))
        .col_expr(job::Column::FinishedAt, Expr::value(Option::<i64>::None))
        .filter(job::Column::Id.eq(&queued.job_id))
        .filter(job::Column::LogId.eq(&snapshot.generation))
        .filter(job::Column::Status.eq("failed"))
        .exec(&tx)
        .await?;
    ensure!(
        job.rows_affected == 1,
        "the job was rebuilt since this publication failed; restart the job instead"
    );
    run::Entity::update_many()
        .col_expr(run::Column::Status, Expr::value("building"))
        .col_expr(run::Column::FinishedAt, Expr::value(Option::<i64>::None))
        .filter(run::Column::Id.eq(&snapshot.run_id))
        .filter(run::Column::Status.is_in(["building", "failed"]))
        .exec(&tx)
        .await?;
    publish_queue::Entity::update_many()
        .col_expr(
            publish_queue::Column::Status,
            Expr::value(if snapshot.publish {
                "queued"
            } else {
                "post-build"
            }),
        )
        .col_expr(publish_queue::Column::Attempts, Expr::value(0))
        .col_expr(
            publish_queue::Column::NextAttemptAt,
            Expr::value(database::now()),
        )
        .filter(publish_queue::Column::Id.eq(id))
        .exec(&tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// Releases any conflicting pin claim for a failed publication and requeues it.
pub async fn override_pin_and_retry(state: &AppState, id: &str) -> Result<bool> {
    let Some(queued) = publish_queue::Entity::find_by_id(id).one(&state.db).await? else {
        return Ok(false);
    };
    ensure!(
        queued.status == "failed",
        "only failed publications can be overridden"
    );
    if let Some(pin_name) = queued.pin_name.as_deref().filter(|s| !s.is_empty()) {
        pin_owner::Entity::delete_many()
            .filter(pin_owner::Column::Name.eq(pin_name))
            .exec(&state.db)
            .await?;
    }
    retry_failed(state, id).await
}

/// Cancels a queued, uploading, blocked, or failed publication and releases its GC roots.
pub async fn cancel_publication(state: &AppState, id: &str) -> Result<bool> {
    let Some(queued) = publish_queue::Entity::find_by_id(id).one(&state.db).await? else {
        return Ok(false);
    };
    if queued.status == "cancelled" {
        return Ok(true);
    }
    ensure!(
        !matches!(queued.status.as_str(), "succeeded" | "published"),
        "succeeded publications cannot be cancelled"
    );
    let snapshot: Option<Snapshot> = publish_payload::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .and_then(|p| serde_json::from_value(p.snapshot).ok());
    let _control = state.run_control.lock().await;
    let tx = state.db.begin().await?;
    publish_queue::Entity::update_many()
        .col_expr(publish_queue::Column::Status, Expr::value("cancelled"))
        .col_expr(
            publish_queue::Column::LastError,
            Expr::value(Option::<String>::None),
        )
        .filter(publish_queue::Column::Id.eq(id))
        .exec(&tx)
        .await?;
    if let Some(ref snap) = snapshot {
        job::Entity::update_many()
            .col_expr(job::Column::Status, Expr::value("cancelled"))
            .col_expr(job::Column::Error, Expr::value(Option::<String>::None))
            .col_expr(job::Column::FinishedAt, Expr::value(database::now()))
            .filter(job::Column::Id.eq(&queued.job_id))
            .filter(job::Column::LogId.eq(&snap.generation))
            .filter(job::Column::Status.eq("building"))
            .exec(&tx)
            .await?;
        crate::server::feed::record_run(&tx, &snap.run_id).await?;
    }
    tx.commit().await?;
    release(state, id).await?;
    if let Some(ref snap) = snapshot {
        scheduler::finish_run(state, &snap.run_id).await?;
    }
    state.feed.notify();
    Ok(true)
}

fn backoff(attempt: i32) -> i64 {
    (5000_i64 << attempt.saturating_sub(1).clamp(0, 10)).min(3_600_000)
}

const MAX_MISSING_OUTPUT_REQUEUES: usize = 3;
const MISSING_OUTPUT_REQUEUE_NOTE: &str = "output missing from local store; re-queued job";

async fn requeue_missing_outputs(state: &AppState, queued: &publish_queue::Model) -> Result<bool> {
    let Some(payload) = publish_payload::Entity::find_by_id(&queued.id)
        .one(&state.db)
        .await?
    else {
        return Ok(false);
    };
    let snapshot: Snapshot = serde_json::from_value(payload.snapshot)?;
    if cancelled(state, queued, &snapshot).await? {
        finish(state, queued, &snapshot, true).await?;
        return Ok(true);
    }
    let _control = state.run_control.lock().await;
    let tx = state.db.begin().await?;
    let Some(current_job) = job::Entity::find_by_id(&queued.job_id).one(&tx).await? else {
        return Ok(false);
    };
    if current_job.status != "building"
        || current_job.log_id.as_deref() != Some(&snapshot.generation)
    {
        return Ok(false);
    }
    let prior_requeues = publish_queue::Entity::find()
        .filter(publish_queue::Column::JobId.eq(&queued.job_id))
        .filter(publish_queue::Column::LastError.eq(MISSING_OUTPUT_REQUEUE_NOTE))
        .all(&tx)
        .await?
        .len();
    if prior_requeues >= MAX_MISSING_OUTPUT_REQUEUES {
        return Ok(false);
    }
    publish_queue::Entity::update_many()
        .col_expr(publish_queue::Column::Status, Expr::value("cancelled"))
        .col_expr(
            publish_queue::Column::LastError,
            Expr::value(MISSING_OUTPUT_REQUEUE_NOTE),
        )
        .filter(publish_queue::Column::Id.eq(&queued.id))
        .filter(publish_queue::Column::Status.is_in(PENDING))
        .exec(&tx)
        .await?;
    let updated = job::Entity::update_many()
        .col_expr(job::Column::Status, Expr::value("queued"))
        .col_expr(job::Column::StartedAt, Expr::value(Option::<i64>::None))
        .col_expr(job::Column::FinishedAt, Expr::value(Option::<i64>::None))
        .col_expr(job::Column::Builder, Expr::value(Option::<String>::None))
        .col_expr(job::Column::Error, Expr::value(Option::<String>::None))
        .filter(job::Column::Id.eq(&queued.job_id))
        .filter(job::Column::LogId.eq(&snapshot.generation))
        .filter(job::Column::Status.eq("building"))
        .exec(&tx)
        .await?;
    if updated.rows_affected != 1 {
        return Ok(false);
    }
    tx.commit().await?;
    drop(_control);
    release(state, &queued.id).await?;
    state.dispatch.notify_one();
    Ok(true)
}

async fn retry(
    state: &AppState,
    queued: &publish_queue::Model,
    error: &anyhow::Error,
) -> Result<()> {
    let current = publish_queue::Entity::find_by_id(&queued.id)
        .one(&state.db)
        .await?
        .context("publication removed")?;
    if !PENDING.contains(&current.status.as_str()) {
        return Ok(());
    }
    let message: String = format!("{error:#}").chars().take(4096).collect();
    if crate::server::core::publish::is_missing_store_path(error) {
        if requeue_missing_outputs(state, &current).await? {
            return Ok(());
        }
        return fail(state, &current, &message).await;
    }
    if crate::server::core::publish::is_permanent(error)
        || current.attempts >= state.config.publish.max_attempts
    {
        return fail(state, &current, &message).await;
    }
    publish_queue::Entity::update_many()
        .col_expr(
            publish_queue::Column::Status,
            Expr::value(if current.status == "post-build" {
                "post-build"
            } else {
                "queued"
            }),
        )
        .col_expr(publish_queue::Column::LastError, Expr::value(message))
        .col_expr(
            publish_queue::Column::NextAttemptAt,
            Expr::value(database::now().saturating_add(backoff(current.attempts))),
        )
        .filter(publish_queue::Column::Id.eq(&queued.id))
        .exec(&state.db)
        .await?;
    Ok(())
}

async fn token(path: Option<&PathBuf>, label: &str) -> Result<String> {
    let path = path.with_context(|| format!("{label} token file is not configured"))?;
    let resolved = oath::config::resolve_credential_path(path);
    let mut value = String::new();
    tokio::fs::File::open(&resolved)
        .await
        .with_context(|| format!("opening {label} token file"))?
        .take(65537)
        .read_to_string(&mut value)
        .await
        .with_context(|| format!("reading {label} token file"))?;
    ensure!(
        value.len() <= 65536 && !value.trim().is_empty(),
        "invalid {label} token file length"
    );
    Ok(value.trim().to_owned())
}

async fn resolve_token_or_credential(
    state: &AppState,
    path: Option<&PathBuf>,
    cred_name: &str,
    label: &str,
) -> Result<String> {
    if path.is_some() {
        return token(path, label).await;
    }
    if let Ok(Some(value)) =
        crate::server::secrets::get_daemon_credential_value(state, cred_name).await
    {
        return Ok(value);
    }
    if cred_name == "pin-token"
        && state.config.publish.pin_endpoint.is_none()
        && let Ok(Some(value)) =
            crate::server::secrets::get_daemon_credential_value(state, "bank-token").await
    {
        return Ok(value);
    }
    token(path, label).await
}

async fn resolve_publish_token(state: &AppState, is_pin: bool) -> Result<String> {
    let config = &state.config.publish;
    let fallback_file = if is_pin {
        config.pin_token_file.as_ref().or_else(|| {
            config
                .pin_endpoint
                .is_none()
                .then_some(config.bank_token_file.as_ref())
                .flatten()
        })
    } else {
        config.bank_token_file.as_ref()
    };
    let label = if is_pin { "pin" } else { "bank" };
    let cred_name = if is_pin { "pin-token" } else { "bank-token" };
    if let Some(exchange_url) = &config.token_exchange_url {
        let subject_file = config.subject_token_file.as_ref().or(fallback_file);
        let subject_token =
            resolve_token_or_credential(state, subject_file, cred_name, label).await?;
        let audience = if is_pin {
            config
                .pin_audience
                .as_deref()
                .or(config.bank_audience.as_deref())
                .unwrap_or("bank")
        } else {
            config.bank_audience.as_deref().unwrap_or("bank")
        };
        let key = (
            exchange_url.to_string(),
            audience.to_owned(),
            subject_token.clone(),
        );
        let exchanger = {
            let mut guard = state.publish_exchangers.lock().await;
            if let Some(existing) = guard.get(&key) {
                existing.clone()
            } else {
                let created = std::sync::Arc::new(oath::client::TokenExchanger::new(
                    exchange_url.as_str(),
                    subject_token,
                    audience,
                    config.token_exchange_ttl_secs,
                )?);
                guard.insert(key, created.clone());
                created
            }
        };
        return exchanger.get_token().await;
    }
    resolve_token_or_credential(state, fallback_file, cred_name, label).await
}

pub fn pin_key(endpoint: &url::Url, name: &str) -> Result<(url::Url, String)> {
    let mut base = endpoint.clone();
    if !base.path().ends_with('/') {
        base.set_path(&format!("{}/", base.path()));
    }
    let key = hex::encode(Sha256::digest(
        base.join(&format!("-/pins/{name}"))?.as_str().as_bytes(),
    ));
    Ok((base, key))
}

pub async fn allowed_caches(state: &AppState, repo_id: &str) -> Result<Option<Vec<String>>> {
    repo_cache::Entity::find_by_id(repo_id)
        .one(&state.db)
        .await?
        .map(|row| serde_json::from_value(row.caches).map_err(Into::into))
        .transpose()
}

/// The caches a repository may publish to: its allowlist, or else the server's default cache.
pub async fn permitted_caches(state: &AppState, repo_id: &str) -> Result<Vec<String>> {
    Ok(allowed_caches(state, repo_id)
        .await?
        .unwrap_or_else(|| vec![state.config.publish.default_cache.clone()]))
}

/// The caches a configuration would publish to that the repository's allowlist forbids,
/// counting the server's `publish.default-cache` where a recipe names no cache.
pub async fn disallowed_caches(
    state: &AppState,
    repo_id: &str,
    config: &crate::server::core::repo_config::RepoConfig,
) -> Result<Vec<String>> {
    let allowed = permitted_caches(state, repo_id).await?;
    let fallback = config
        .cache
        .default
        .clone()
        .unwrap_or_else(|| state.config.publish.default_cache.clone());
    let mut used = config
        .recipes
        .iter()
        .flatten()
        .map(|recipe| recipe.config().cache)
        .chain(std::iter::once(config.cache.clone()))
        .flat_map(|cache| {
            std::iter::once(cache.default.unwrap_or_else(|| fallback.clone()))
                .chain(cache.rules.into_values())
                .collect::<Vec<_>>()
        })
        .collect::<std::collections::BTreeSet<_>>();
    if let Some(jobs) = &config.jobs {
        for job in jobs {
            if let Some(publish) = &job.publish {
                used.insert(publish.cache.clone());
            }
        }
    }
    Ok(used
        .into_iter()
        .filter(|cache| !allowed.contains(cache))
        .collect())
}

async fn reserve_pin(
    state: &AppState,
    endpoint: &url::Url,
    name: &str,
    queued: &publish_queue::Model,
    payload: &publish_payload::Model,
    snapshot: &Snapshot,
) -> Result<bool> {
    let (base, key) = pin_key(endpoint, name)?;
    let tx = state.db.begin().await?;
    match pin_owner::Entity::find_by_id(&key).one(&tx).await? {
        Some(owner) if owner.repo_id != snapshot.repo_id => {
            if let Some(repo) = repo::Entity::find_by_id(&owner.repo_id).one(&tx).await? {
                let holder = format!("{}/{}", repo.owner, repo.name);
                return Err(crate::server::core::publish::permanent(anyhow::anyhow!(
                    "pin {name} is owned by {holder}; an administrator can release or transfer it"
                )));
            }
            let mut active: pin_owner::ActiveModel = owner.into();
            active.repo_id = Set(snapshot.repo_id.clone());
            active.claimed_at = Set(database::now());
            active.update(&tx).await?;
        }
        Some(_) => {}
        None => {
            if repo::Entity::find_by_id(&snapshot.repo_id)
                .one(&tx)
                .await?
                .is_some()
            {
                pin_owner::ActiveModel {
                    id: Set(key.clone()),
                    repo_id: Set(snapshot.repo_id.clone()),
                    endpoint: Set(base.to_string()),
                    name: Set(name.into()),
                    claimed_at: Set(database::now()),
                }
                .insert(&tx)
                .await?;
            }
        }
    }
    let rank = (
        snapshot.run_created_at,
        payload.created_at,
        queued.id.as_str(),
    );
    if pin_generation::Entity::find_by_id(&key)
        .one(&tx)
        .await?
        .is_some_and(|old| {
            (
                old.run_created_at,
                old.queued_at,
                old.publication_id.as_str(),
            ) > rank
        })
    {
        return Ok(false);
    }
    pin_generation::Entity::insert(pin_generation::ActiveModel {
        id: Set(key),
        run_created_at: Set(snapshot.run_created_at),
        queued_at: Set(payload.created_at),
        publication_id: Set(queued.id.clone()),
    })
    .on_conflict(
        OnConflict::column(pin_generation::Column::Id)
            .update_columns([
                pin_generation::Column::RunCreatedAt,
                pin_generation::Column::QueuedAt,
                pin_generation::Column::PublicationId,
            ])
            .to_owned(),
    )
    .exec(&tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

async fn publish(
    state: &AppState,
    queued: &publish_queue::Model,
    payload: &publish_payload::Model,
    snapshot: &Snapshot,
) -> Result<()> {
    if !snapshot.publish {
        return Ok(());
    }
    let config = &state.config.publish;
    let bank = config
        .bank_endpoint
        .clone()
        .context("publishing endpoint is not configured")
        .map_err(crate::server::core::publish::permanent)?;
    let publisher = Publisher::new(
        Endpoints {
            bank: bank.clone(),
            direct: config.direct_endpoint.clone(),
            upstream: config.upstream.clone(),
            pins: config.pin_endpoint.clone(),
        },
        resolve_publish_token(state, false)
            .await
            .map_err(crate::server::core::publish::permanent)?,
    )?;
    publisher
        .publish(&snapshot.paths(), &queued.target_cache)
        .await?;
    if state.mldsa65_signer.is_some() {
        use crate::server::database::entities::provenance as prov_entity;
        let existing = prov_entity::Entity::find()
            .filter(prov_entity::Column::JobId.eq(&queued.job_id))
            .one(&state.db)
            .await?;
        if existing.is_none()
            && let (Some(run_row), Some(job_row)) = (
                run::Entity::find_by_id(&snapshot.run_id)
                    .one(&state.db)
                    .await?,
                job::Entity::find_by_id(&queued.job_id)
                    .one(&state.db)
                    .await?,
            )
            && let Err(err) = crate::server::provenance::record_job_provenance(
                state,
                &run_row,
                &job_row,
                &snapshot.outputs,
                None,
            )
            .await
        {
            tracing::warn!(job = %queued.job_id, %err, "recording provenance during publish failed");
        }
    }
    if let Some(name) = &queued.pin_name {
        let primary = snapshot
            .primary()
            .map_err(crate::server::core::publish::permanent)?;
        let pin_token = resolve_publish_token(state, true)
            .await
            .map_err(crate::server::core::publish::permanent)?;
        if !cancelled(state, queued, snapshot).await?
            && reserve_pin(
                state,
                config.pin_endpoint.as_ref().unwrap_or(&bank),
                name,
                queued,
                payload,
                snapshot,
            )
            .await?
        {
            publisher
                .pin_in_cache(Some(&queued.target_cache), name, primary, &pin_token)
                .await?;
        }
    }
    Ok(())
}

/// Publishes a succeeded trusted CI job's portable artifacts to Bank when `spec.publish` is set.
pub async fn publish_job_artifacts(
    state: &AppState,
    parent: &run::Model,
    spec: &crate::server::core::jobs::JobSpec,
) -> Result<()> {
    let Some(pub_cfg) = &spec.publish else {
        return Ok(());
    };
    let Some(bank) = &state.config.publish.bank_endpoint else {
        return Ok(());
    };
    if !crate::server::rules::trusted(state, &parent.id).await? {
        return Ok(());
    }
    if crate::server::database::entities::adhoc_run::Entity::find_by_id(&parent.id)
        .one(&state.db)
        .await?
        .is_some()
    {
        return Ok(());
    }

    let repo = repo::Entity::find_by_id(&parent.repo_id)
        .one(&state.db)
        .await?
        .context("publication repository removed")?;
    let allowed = permitted_caches(state, &repo.id).await?;
    anyhow::ensure!(
        allowed.contains(&pub_cfg.cache),
        "cache {} is not allowed for {}/{}; allowed: {}",
        pub_cfg.cache,
        repo.owner,
        repo.name,
        allowed.join(", ")
    );

    let config = &state.config.publish;
    let publisher = Publisher::new(
        Endpoints {
            bank: bank.clone(),
            direct: config.direct_endpoint.clone(),
            upstream: config.upstream.clone(),
            pins: config.pin_endpoint.clone(),
        },
        resolve_publish_token(state, false).await?,
    )?;

    let artifacts = crate::server::ci::artifact_index(state, &parent.id, &spec.name);
    let tag = crate::server::rules::event(state, &parent.id)
        .await?
        .and_then(|event| event.tag);
    let git_ref = match &tag {
        Some(tag) => tag.strip_prefix("refs/tags/").unwrap_or(tag).to_owned(),
        None => parent
            .branch
            .strip_prefix("refs/tags/")
            .or_else(|| parent.branch.strip_prefix("refs/heads/"))
            .unwrap_or(&parent.branch)
            .to_owned(),
    };
    let mut uploaded_any = false;
    let mut seen_filenames = std::collections::HashSet::<String>::new();

    struct StagedEntry {
        rel: String,
        file: tempfile::NamedTempFile,
        size: u64,
        sha256: String,
        blake3: String,
    }

    for artifact in artifacts {
        if !pub_cfg.allow_nix_linked && !artifact.nix_linked.is_empty() {
            anyhow::bail!(
                "refusing to publish nix-linked artifact {:?} (set publish.allow_nix_linked = true to override)",
                artifact.name
            );
        }
        let tar_path =
            crate::server::ci::artifact_file(state, &parent.id, &spec.name, &artifact.name);
        let scratch = state.config.state.path.clone();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<StagedEntry>>(1);
        let reader_task = tokio::task::spawn_blocking(move || {
            use std::io::{Read, Write};
            let run = || -> Result<()> {
                let file = std::fs::File::open(&tar_path)?;
                let mut archive = tar::Archive::new(file);
                let mut buf = [0u8; 64 * 1024];
                for entry in archive.entries()? {
                    let mut entry = entry?;
                    if !entry.header().entry_type().is_file() {
                        continue;
                    }
                    let rel = entry.path()?.to_string_lossy().into_owned();
                    let mut tmp = tempfile::NamedTempFile::new_in(&scratch)?;
                    let mut sha = Sha256::new();
                    let mut b3 = blake3::Hasher::new();
                    let mut size = 0u64;
                    loop {
                        let n = entry.read(&mut buf)?;
                        if n == 0 {
                            break;
                        }
                        let chunk = &buf[..n];
                        sha.update(chunk);
                        b3.update(chunk);
                        tmp.write_all(chunk)?;
                        size += n as u64;
                    }
                    tmp.flush()?;
                    let staged = StagedEntry {
                        rel,
                        file: tmp,
                        size,
                        sha256: hex::encode(sha.finalize()),
                        blake3: b3.finalize().to_hex().to_string(),
                    };
                    if tx.blocking_send(Ok(staged)).is_err() {
                        break;
                    }
                }
                Ok(())
            };
            if let Err(err) = run() {
                let _ = tx.blocking_send(Err(err));
            }
        });

        while let Some(entry_res) = rx.recv().await {
            let staged = entry_res?;
            let filename = staged
                .rel
                .rsplit('/')
                .next()
                .unwrap_or(&staged.rel)
                .to_owned();
            ensure!(
                seen_filenames.insert(filename.clone()),
                "duplicate flattened artifact filename {filename:?}"
            );
            let remote_path = match &pub_cfg.path {
                Some(tmpl) => tmpl
                    .replace("{repo}", &format!("{}/{}", repo.owner, repo.name))
                    .replace("{tag}", &git_ref)
                    .replace("{branch}", &parent.branch)
                    .replace("{job}", &spec.name)
                    .replace("{file}", &filename),
                None => format!(
                    "ci/{}/{}/{}/{}/{}",
                    repo.owner, repo.name, git_ref, spec.name, filename
                ),
            };
            crate::server::core::publish::validate_remote_path(&remote_path)?;
            publisher
                .publish_job_artifact(
                    &pub_cfg.cache,
                    &pub_cfg.kind,
                    &repo.owner,
                    &repo.name,
                    &git_ref,
                    &remote_path,
                    &filename,
                    pub_cfg.platform.as_deref(),
                    staged.file.path(),
                    staged.size,
                    &staged.sha256,
                    &staged.blake3,
                )
                .await?;
            uploaded_any = true;
        }
        reader_task.await?;
    }

    if uploaded_any && pub_cfg.kind == "release" && pub_cfg.latest {
        publisher
            .set_release_latest(&pub_cfg.cache, &repo.owner, &repo.name, &git_ref)
            .await?;
    }

    Ok(())
}

async fn command(
    state: &AppState,
    queued: &publish_queue::Model,
    snapshot: &Snapshot,
    index: usize,
) -> Result<()> {
    let argv = &snapshot.commands[index];
    let executable = argv.first().context("empty post-build command")?;
    let mut command = Command::new(executable);
    command
        .args(&argv[1..])
        .current_dir(&state.config.state.path)
        .envs([
            ("CI_ATTR", snapshot.attr.as_str()),
            ("CI_SYSTEM", &snapshot.system),
            ("CI_OUT", snapshot.primary().unwrap_or("")),
            ("CI_PROJECT", &snapshot.project),
            ("CI_OWNER", &snapshot.owner),
            ("CI_REPO_URL", &snapshot.url),
            ("CI_BRANCH", &snapshot.branch),
            ("CI_DEFAULT_BRANCH", &snapshot.default_branch),
            ("CI_REVISION", &snapshot.revision),
            ("CI_DRV_PATH", &snapshot.drv_path),
            ("CI_RUN_ID", &snapshot.run_id),
            ("CI_JOB_ID", &queued.job_id),
            ("CI_PUBLICATION_ID", &queued.id),
        ])
        .env("CI_OUTPUTS", serde_json::to_string(&snapshot.outputs)?)
        .env("CI_POST_BUILD_INDEX", index.to_string());
    let output =
        crate::server::core::process::output(&mut command, Duration::from_secs(3600), 1024 * 1024)
            .await
            .with_context(|| format!("post-build command {index}"))?;
    ensure!(
        output.status.success(),
        "post-build command {index} exited with {}",
        output.status
    );
    Ok(())
}

async fn execute(
    state: &AppState,
    queued: &publish_queue::Model,
    payload: &publish_payload::Model,
    snapshot: &Snapshot,
) -> Result<()> {
    if queued.status != "post-build" {
        publish(state, queued, payload, snapshot).await?;
        publish_queue::Entity::update_many()
            .col_expr(publish_queue::Column::Status, Expr::value("post-build"))
            .filter(publish_queue::Column::Id.eq(&queued.id))
            .exec(&state.db)
            .await?;
    }
    for index in usize::try_from(payload.post_index)?..snapshot.commands.len() {
        ensure!(
            !cancelled(state, queued, snapshot).await?,
            "publication cancelled"
        );
        command(state, queued, snapshot, index).await?;
        publish_payload::Entity::update_many()
            .col_expr(
                publish_payload::Column::PostIndex,
                Expr::value(i32::try_from(index + 1)?),
            )
            .filter(publish_payload::Column::Id.eq(&queued.id))
            .exec(&state.db)
            .await?;
    }
    finish(
        state,
        queued,
        snapshot,
        cancelled(state, queued, snapshot).await?,
    )
    .await
}

struct Active {
    queued: publish_queue::Model,
    outputs: BTreeSet<String>,
    task: tokio::task::AbortHandle,
}

/// Whether a queued publication must wait: same job, same pin key, or concurrent upload of the same cache output path.
fn conflicts(
    active: &HashMap<String, Active>,
    queued: &publish_queue::Model,
    outputs: &[String],
    endpoint: Option<&url::Url>,
) -> bool {
    let key = |row: &publish_queue::Model| {
        let name = row.pin_name.as_deref()?;
        match endpoint {
            Some(endpoint) => pin_key(endpoint, name).ok().map(|(_, key)| key),
            None => Some(name.to_owned()),
        }
    };
    let wanted = key(queued);
    let uploading = queued.status != "post-build";
    active.values().any(|running| {
        running.queued.job_id == queued.job_id
            || (wanted.is_some() && key(&running.queued) == wanted)
            || (uploading
                && running.queued.status != "post-build"
                && running.queued.target_cache == queued.target_cache
                && outputs.iter().any(|path| running.outputs.contains(path)))
    })
}

pub async fn run_loop(state: AppState, mut stopped: watch::Receiver<bool>) {
    let mut tasks = JoinSet::<(String, Result<()>)>::new();
    let mut active = HashMap::<String, Active>::new();
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    loop {
        tokio::select! {
            _ = stopped.changed() => break,
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                let (id, result) = match result {
                    Ok(done) => done,
                    Err(error) if error.is_cancelled() => continue,
                    Err(error) => {
                        let Some(id) = active.iter().find_map(|(id, running)| (running.task.id() == error.id()).then(|| id.clone())) else { continue };
                        (id, Err(anyhow::anyhow!("publication worker stopped: {error}")))
                    }
                };
                if let Some(running) = active.remove(&id) && let Err(error) = result && let Err(error) = retry(&state, &running.queued, &error).await {
                    tracing::error!(%error, publication = %id, "persisting publication retry");
                }
            }
            _ = tick.tick() => {
                let result = async {
                    let pending = publish_queue::Entity::find()
                        .filter(publish_queue::Column::Status.is_in(PENDING))
                        .order_by_asc(publish_queue::Column::NextAttemptAt)
                        .order_by_asc(publish_queue::Column::Id)
                        .all(&state.db)
                        .await?;
                    let mut items = Vec::with_capacity(pending.len());
                    let mut run_ids = BTreeSet::new();
                    for queued in pending {
                        let payload = publish_payload::Entity::find_by_id(&queued.id).one(&state.db).await?.context("publication payload missing")?;
                        let snapshot: Snapshot = serde_json::from_value(payload.snapshot.clone())?;
                        run_ids.insert(snapshot.run_id.clone());
                        items.push((queued, payload, snapshot));
                    }
                    let priorities: HashMap<String, i32> = if run_ids.is_empty() {
                        HashMap::new()
                    } else {
                        run::Entity::find()
                            .filter(run::Column::Id.is_in(run_ids))
                            .all(&state.db)
                            .await?
                            .into_iter()
                            .map(|row| (row.id, row.priority))
                            .collect()
                    };
                    items.sort_by_key(|(queued, _, snapshot)| {
                        let prio = priorities.get(&snapshot.run_id).copied().unwrap_or(0);
                        (std::cmp::Reverse(prio), queued.next_attempt_at, queued.id.clone())
                    });
                    for (queued, payload, snapshot) in items {
                        if cancelled(&state, &queued, &snapshot).await? {
                            if let Some(running) = active.remove(&queued.id) {
                                running.task.abort();
                            }
                            finish(&state, &queued, &snapshot, true).await?;
                        } else if !active.contains_key(&queued.id)
                            && active.len() < state.config.publish.concurrency
                            && queued.next_attempt_at <= database::now()
                            && !conflicts(&active, &queued, &snapshot.paths(), state.config.publish.pin_endpoint.as_ref().or(state.config.publish.bank_endpoint.as_ref()))
                        {
                            publish_queue::Entity::update_many()
                                .col_expr(publish_queue::Column::Status, Expr::value(if queued.status == "post-build" { "post-build" } else { "uploading" }))
                                .col_expr(publish_queue::Column::Attempts, Expr::value(queued.attempts.saturating_add(1)))
                                .filter(publish_queue::Column::Id.eq(&queued.id)).exec(&state.db).await?;
                            let mut running = queued.clone();
                            running.attempts = queued.attempts.saturating_add(1);
                            let outputs: BTreeSet<String> = snapshot.outputs.values().cloned().collect();
                            let worker = state.clone();
                            let task = tasks.spawn(async move {
                                let result = execute(&worker, &queued, &payload, &snapshot).await;
                                (queued.id, result)
                            });
                            active.insert(running.id.clone(), Active { queued: running, outputs, task });
                        }
                    }
                    Ok::<_, anyhow::Error>(())
                }.await;
                if let Err(error) = result { tracing::error!(%error, "dispatching publications"); }
            }
        }
    }
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
}
