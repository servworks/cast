use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Result;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, TransactionTrait};
use serde::Serialize;
use tokio::sync::watch;

use crate::server::{
    AppState, database,
    database::entities::{
        build_attempt, job, job_reuse, log, publish_queue, repo, root_record, run,
    },
};

const FINISHED: [&str; 3] = ["succeeded", "failed", "cancelled"];
const BATCH: usize = 500;

#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub runs: usize,
    pub logs: usize,
    pub directories: usize,
    pub feed: u64,
    pub artifacts: usize,
}

pub struct Candidate {
    pub id: String,
    pub repo_id: String,
    pub branch: String,
    pub status: String,
    pub created_at: i64,
    pub finished_at: Option<i64>,
}

pub fn select(
    runs: &[Candidate],
    rooted: &HashSet<String>,
    now: i64,
    age: Duration,
    keep: usize,
) -> Vec<String> {
    if age.is_zero() {
        return Vec::new();
    }
    let cutoff = now.saturating_sub(i64::try_from(age.as_millis()).unwrap_or(i64::MAX));
    let mut ordered: Vec<_> = runs.iter().collect();
    ordered.sort_by(|left, right| (right.created_at, &right.id).cmp(&(left.created_at, &left.id)));
    let mut newest_branch = HashSet::new();
    let mut per_repo = HashMap::<&str, usize>::new();
    let mut selected = Vec::new();
    for run in ordered {
        let newest = newest_branch.insert((run.repo_id.as_str(), run.branch.as_str()));
        let rank = per_repo.entry(run.repo_id.as_str()).or_default();
        *rank += 1;
        if !newest
            && *rank > keep
            && FINISHED.contains(&run.status.as_str())
            && run.finished_at.is_some_and(|finished| finished < cutoff)
            && !rooted.contains(&run.id)
        {
            selected.push(run.id.clone());
        }
    }
    selected
}

async fn candidates(state: &AppState) -> Result<Vec<Candidate>> {
    let rows: Vec<(String, String, String, String, i64, Option<i64>)> = run::Entity::find()
        .select_only()
        .columns([
            run::Column::Id,
            run::Column::RepoId,
            run::Column::Branch,
            run::Column::Status,
            run::Column::CreatedAt,
            run::Column::FinishedAt,
        ])
        .order_by_desc(run::Column::CreatedAt)
        .into_tuple()
        .all(&state.db)
        .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, repo_id, branch, status, created_at, finished_at)| Candidate {
                id,
                repo_id,
                branch,
                status,
                created_at,
                finished_at,
            },
        )
        .collect())
}

async fn rooted(state: &AppState) -> Result<HashSet<String>> {
    let jobs: Vec<String> = root_record::Entity::find()
        .select_only()
        .column(root_record::Column::JobId)
        .into_tuple()
        .all(&state.db)
        .await?;
    let mut runs = HashSet::new();
    for chunk in jobs.chunks(BATCH) {
        let owners: Vec<String> = job::Entity::find()
            .select_only()
            .column(job::Column::RunId)
            .filter(job::Column::Id.is_in(chunk.iter().cloned()))
            .into_tuple()
            .all(&state.db)
            .await?;
        runs.extend(owners);
    }
    Ok(runs)
}

async fn referenced_logs(state: &AppState) -> Result<HashSet<String>> {
    let mut ids = HashSet::new();
    let jobs: Vec<Option<String>> = job::Entity::find()
        .select_only()
        .column(job::Column::LogId)
        .into_tuple()
        .all(&state.db)
        .await?;
    let runs: Vec<Option<String>> = run::Entity::find()
        .select_only()
        .column(run::Column::EvalLogId)
        .into_tuple()
        .all(&state.db)
        .await?;
    let reused: Vec<Option<String>> = job_reuse::Entity::find()
        .select_only()
        .column(job_reuse::Column::SourceLogId)
        .into_tuple()
        .all(&state.db)
        .await?;
    let attempts: Vec<String> = build_attempt::Entity::find()
        .select_only()
        .column(build_attempt::Column::LogId)
        .into_tuple()
        .all(&state.db)
        .await?;
    ids.extend(jobs.into_iter().chain(runs).chain(reused).flatten());
    ids.extend(attempts);
    Ok(ids)
}

fn logs_root(state: &AppState) -> PathBuf {
    state.config.state.path.join("logs")
}

fn removable(state: &AppState, id: &str, path: &Path) -> bool {
    if state.logs.live(id).ok().flatten().is_some() {
        return false;
    }
    let sealed = std::fs::read(path.join("meta.json"))
        .ok()
        .and_then(|bytes| {
            serde_json::from_slice::<crate::server::core::logstore::Metadata>(&bytes).ok()
        })
        .is_some_and(|metadata| metadata.closed);
    let stale = state.config.build.timeout + Duration::from_secs(3600);
    sealed
        || std::fs::symlink_metadata(path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_none_or(|elapsed| elapsed > stale)
}

async fn delete_runs(state: &AppState, ids: &[String]) -> Result<()> {
    for chunk in ids.chunks(BATCH) {
        let transaction = state.db.begin().await?;
        let removable: Vec<String> = run::Entity::find()
            .select_only()
            .column(run::Column::Id)
            .filter(run::Column::Id.is_in(chunk.iter().cloned()))
            .filter(run::Column::Status.is_in(FINISHED))
            .into_tuple()
            .all(&transaction)
            .await?;
        if removable.is_empty() {
            continue;
        }
        let jobs: Vec<String> = job::Entity::find()
            .select_only()
            .column(job::Column::Id)
            .filter(job::Column::RunId.is_in(removable.iter().cloned()))
            .into_tuple()
            .all(&transaction)
            .await?;
        for jobs in jobs.chunks(BATCH) {
            publish_queue::Entity::delete_many()
                .filter(publish_queue::Column::JobId.is_in(jobs.iter().cloned()))
                .filter(publish_queue::Column::Status.is_in(["succeeded", "failed", "cancelled"]))
                .exec(&transaction)
                .await?;
        }
        run::Entity::delete_many()
            .filter(run::Column::Id.is_in(removable.iter().cloned()))
            .filter(run::Column::Status.is_in(FINISHED))
            .exec(&transaction)
            .await?;
        transaction.commit().await?;
        for id in &removable {
            remove(&crate::server::ci::artifacts_directory(state, id)).await;
            remove(&crate::server::cas::adhoc_dir(&state.config.state.path, id)).await;
            if let Ok(mut secrets) = state.ephemeral_secrets.lock() {
                secrets.remove(id);
            }
        }
    }
    Ok(())
}

pub fn select_with_overrides(
    runs: &[Candidate],
    rooted: &HashSet<String>,
    now: i64,
    default_age: Duration,
    default_keep: usize,
    overrides: &HashMap<String, (Option<Duration>, Option<usize>)>,
) -> Vec<String> {
    let mut ordered: Vec<_> = runs.iter().collect();
    ordered.sort_by(|left, right| (right.created_at, &right.id).cmp(&(left.created_at, &left.id)));
    let mut newest_branch = HashSet::new();
    let mut per_repo = HashMap::<&str, usize>::new();
    let mut selected = Vec::new();
    for run in ordered {
        let (age, keep) = overrides
            .get(&run.repo_id)
            .map(|(age, keep)| (age.unwrap_or(default_age), keep.unwrap_or(default_keep)))
            .unwrap_or((default_age, default_keep));
        let newest = newest_branch.insert((run.repo_id.as_str(), run.branch.as_str()));
        let rank = per_repo.entry(run.repo_id.as_str()).or_default();
        *rank += 1;
        if age.is_zero() {
            continue;
        }
        let cutoff = now.saturating_sub(i64::try_from(age.as_millis()).unwrap_or(i64::MAX));
        if !newest
            && *rank > keep
            && FINISHED.contains(&run.status.as_str())
            && run.finished_at.is_some_and(|finished| finished < cutoff)
            && !rooted.contains(&run.id)
        {
            selected.push(run.id.clone());
        }
    }
    selected
}

pub async fn collect(state: &AppState, dry_run: bool) -> Result<Report> {
    let config = &state.config.retention;
    let mut report = Report::default();
    let overrides: HashMap<String, (Option<Duration>, Option<usize>)> = repo::Entity::find()
        .all(&state.db)
        .await?
        .into_iter()
        .filter(|row| row.retention_run_age_secs.is_some() || row.retention_runs_per_repo.is_some())
        .map(|row| {
            let age = row
                .retention_run_age_secs
                .and_then(|s| u64::try_from(s).ok())
                .map(Duration::from_secs);
            let keep = row
                .retention_runs_per_repo
                .and_then(|n| usize::try_from(n).ok());
            (row.id, (age, keep))
        })
        .collect();
    let runs = select_with_overrides(
        &candidates(state).await?,
        &rooted(state).await?,
        database::now(),
        config.run_age,
        config.runs_per_repo,
        &overrides,
    );
    report.runs = runs.len();
    if !dry_run {
        report.feed = crate::server::feed::expire(state, config.feed_age).await?;
    }
    report.artifacts = expire_artifacts(state, config.artifact_age, dry_run).await?;
    if !dry_run {
        delete_runs(state, &runs).await?;
        let now = database::now();
        let expired_ids: Vec<String> = crate::server::database::entities::adhoc_run::Entity::find()
            .select_only()
            .column(crate::server::database::entities::adhoc_run::Column::Id)
            .filter(crate::server::database::entities::adhoc_run::Column::ExpiresAt.lt(now))
            .into_tuple()
            .all(&state.db)
            .await?;
        let mut expired_adhoc = Vec::new();
        for chunk in expired_ids.chunks(BATCH) {
            let finished: Vec<String> = run::Entity::find()
                .select_only()
                .column(run::Column::Id)
                .filter(run::Column::Id.is_in(chunk.iter().cloned()))
                .filter(run::Column::Status.is_in(FINISHED))
                .into_tuple()
                .all(&state.db)
                .await?;
            expired_adhoc.extend(finished);
        }
        if !expired_adhoc.is_empty() {
            delete_runs(state, &expired_adhoc).await?;
        }
        let _ = crate::server::cas::gc_lru(
            &state.db,
            &state.config.state.path,
            state.config.cas.max_bytes()?,
        )
        .await;
        let _ = crate::server::action_cache::gc(
            &state.db,
            state.config.exec.action_cache_age,
            state.config.exec.action_cache_max_bytes()?,
        )
        .await;
    }
    if !config.orphans {
        return Ok(report);
    }
    let root = logs_root(state);
    let referenced = referenced_logs(state).await?;
    let rows = log::Entity::find().all(&state.db).await?;
    let known: HashSet<_> = rows.iter().map(|row| row.id.clone()).collect();
    let mut unreferenced = Vec::new();
    for row in rows {
        let path = PathBuf::from(&row.path);
        if !referenced.contains(&row.id)
            && path.starts_with(&root)
            && removable(state, &row.id, &path)
        {
            unreferenced.push((row.id, path));
        }
    }
    report.logs = unreferenced.len();
    if !dry_run {
        for chunk in unreferenced.chunks(BATCH) {
            log::Entity::delete_many()
                .filter(log::Column::Id.is_in(chunk.iter().map(|(id, _)| id.clone())))
                .exec(&state.db)
                .await?;
            for (_, path) in chunk {
                remove(path).await;
            }
        }
    }
    let mut entries = match tokio::fs::read_dir(&root).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(report),
        Err(error) => return Err(error.into()),
    };
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if !known.contains(&name)
            && entry.file_type().await?.is_dir()
            && removable(state, &name, &path)
        {
            report.directories += 1;
            if !dry_run {
                remove(&path).await;
            }
        }
    }
    Ok(report)
}

/// Deletes the artifact archives of runs that finished before `age`, keeping job outputs.
async fn expire_artifacts(state: &AppState, age: Duration, dry_run: bool) -> Result<usize> {
    if age.is_zero() {
        return Ok(0);
    }
    let cutoff = database::now().saturating_sub(i64::try_from(age.as_millis()).unwrap_or(i64::MAX));
    let mut runs = Vec::new();
    match tokio::fs::read_dir(state.config.state.path.join("artifacts")).await {
        Ok(mut entries) => {
            while let Some(entry) = entries.next_entry().await? {
                runs.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.into()),
    }
    let mut removed = 0;
    for chunk in runs.chunks(BATCH) {
        let expired: Vec<String> = run::Entity::find()
            .select_only()
            .column(run::Column::Id)
            .filter(run::Column::Id.is_in(chunk.iter().cloned()))
            .filter(run::Column::FinishedAt.lt(cutoff))
            .into_tuple()
            .all(&state.db)
            .await?;
        for id in expired {
            let Ok(mut entries) =
                tokio::fs::read_dir(crate::server::ci::artifacts_directory(state, &id)).await
            else {
                continue;
            };
            while let Some(entry) = entries.next_entry().await? {
                if entry.file_type().await?.is_dir() {
                    removed += 1;
                    if !dry_run {
                        remove(&entry.path()).await;
                    }
                }
            }
        }
    }
    Ok(removed)
}

async fn remove(path: &Path) {
    match tokio::fs::remove_dir_all(path).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(path = %path.display(), %error, "removing retained log"),
    }
}

pub async fn run_loop(state: AppState, mut stopped: watch::Receiver<bool>) {
    let mut tick = tokio::time::interval(state.config.retention.interval);
    tick.tick().await;
    loop {
        tokio::select! {
            _ = stopped.changed() => break,
            _ = tick.tick() => {
                match collect(&state, false).await {
                    Ok(report) if report.runs + report.logs + report.directories + report.artifacts > 0 || report.feed > 0 => {
                        tracing::info!(runs = report.runs, logs = report.logs, directories = report.directories, feed = report.feed, artifacts = report.artifacts, "retention pass");
                    }
                    Ok(_) => {}
                    Err(error) => tracing::error!(%error, "retention pass failed"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ActiveModelTrait, Set, sea_query::Expr};

    const DAY: i64 = 86_400_000;

    fn candidate(id: &str, branch: &str, status: &str, age_days: i64) -> Candidate {
        Candidate {
            id: id.into(),
            repo_id: "repo".into(),
            branch: branch.into(),
            status: status.into(),
            created_at: 1000 * DAY - age_days * DAY,
            finished_at: Some(1000 * DAY - age_days * DAY),
        }
    }

    #[test]
    fn selection_keeps_newest_per_branch_recent_active_and_rooted_runs() {
        let runs = vec![
            candidate("main-new", "main", "succeeded", 200),
            candidate("main-old", "main", "failed", 300),
            candidate("main-rooted", "main", "succeeded", 310),
            candidate("main-active", "main", "building", 320),
            candidate("main-recent", "main", "failed", 10),
            candidate("topic-only", "topic", "failed", 400),
        ];
        let rooted = HashSet::from(["main-rooted".to_owned()]);
        let age = Duration::from_secs(90 * 86_400);
        let mut selected = select(&runs, &rooted, 1000 * DAY, age, 0);
        selected.sort();
        assert_eq!(selected, ["main-new", "main-old"]);
        assert_eq!(select(&runs, &rooted, 1000 * DAY, age, 2), ["main-old"]);
        assert!(select(&runs, &rooted, 1000 * DAY, age, 3).is_empty());
        assert!(select(&runs, &rooted, 1000 * DAY, Duration::ZERO, 0).is_empty());
    }

    async fn log(state: &AppState, id: &str, closed: bool) -> Result<PathBuf> {
        let path = logs_root(state).join(id);
        let live = state.logs.create(id, path.clone(), 1024).await?;
        live.append(id.as_bytes().to_vec()).await?;
        if closed {
            live.close().await?;
        } else {
            std::mem::forget(live);
        }
        log::ActiveModel {
            id: Set(id.into()),
            path: Set(path.to_string_lossy().into_owned()),
            size: Set(0),
            truncated: Set(false),
        }
        .insert(&state.db)
        .await?;
        Ok(path)
    }

    #[tokio::test]
    async fn collection_deletes_old_runs_and_orphaned_logs_but_keeps_referenced_ones() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        let mut config = crate::server::config::Config::default();
        config.state.path = root.path().into();
        config.build.gc_roots = root.path().join("roots");
        config.database.url = "sqlite::memory:".into();
        config.retention.runs_per_repo = 0;
        let state = AppState::new(config).await?;
        let repo = database::add_repo(&state.db, serde_json::from_value(serde_json::json!({"url":"https://example.org/team/project", "owner":"team", "name":"project"}))?, "test").await?;
        let mut runs = Vec::new();
        for commit in ['a', 'b'] {
            let id = crate::server::pipeline::enqueue(
                &state,
                &repo.id,
                "main",
                &commit.to_string().repeat(40),
            )
            .await?
            .unwrap();
            runs.push(id);
        }
        let old = database::now() - 200 * DAY;
        for (index, id) in runs.iter().enumerate() {
            run::Entity::update_many()
                .col_expr(run::Column::Status, Expr::value("failed"))
                .col_expr(run::Column::CreatedAt, Expr::value(old + index as i64))
                .col_expr(run::Column::FinishedAt, Expr::value(old + index as i64))
                .filter(run::Column::Id.eq(id))
                .exec(&state.db)
                .await?;
        }
        let deleted_log = log(&state, "deleted-run-log", true).await?;
        let reused_log = log(&state, "reused-source-log", true).await?;
        let restarted_log = log(&state, "restart-orphan", true).await?;
        let live_log = log(&state, "live-unreferenced", false).await?;
        let stray = logs_root(&state).join("stray");
        std::fs::create_dir_all(&stray)?;
        std::fs::write(
            stray.join("meta.json"),
            br#"{"size":0,"cap":1024,"truncated":false,"closed":true}"#,
        )?;
        run::Entity::update_many()
            .col_expr(run::Column::EvalLogId, Expr::value("deleted-run-log"))
            .filter(run::Column::Id.eq(&runs[0]))
            .exec(&state.db)
            .await?;
        job::ActiveModel {
            id: Set("kept-job".into()),
            run_id: Set(runs[1].clone()),
            attr: Set("x".into()),
            system: Set("x86_64-linux".into()),
            drv_path: Set(format!("/nix/store/{}-x.drv", "0".repeat(32))),
            outputs: Set(serde_json::Value::Null),
            cache_status: Set("notBuilt".into()),
            status: Set("failed".into()),
            builder: Set(None),
            started_at: Set(None),
            finished_at: Set(None),
            log_id: Set(None),
            error: Set(None),
            attempts: Set(0),
        }
        .insert(&state.db)
        .await?;
        job_reuse::ActiveModel {
            id: Set("kept-job".into()),
            source_run_id: Set(runs[0].clone()),
            source_job_id: Set("gone".into()),
            source_log_id: Set(Some("reused-source-log".into())),
            source_finished_at: Set(old),
            source_error: Set(None),
        }
        .insert(&state.db)
        .await?;
        let archive = crate::server::ci::artifact_file(&state, &runs[1], "build", "build");
        std::fs::create_dir_all(archive.parent().unwrap())?;
        std::fs::write(&archive, b"tar")?;
        let outputs = crate::server::ci::outputs_path(&state, &runs[1], "build");
        std::fs::write(&outputs, b"{}")?;
        let preview = collect(&state, true).await?;
        assert_eq!((preview.runs, preview.logs, preview.directories), (1, 1, 1));
        assert_eq!(preview.artifacts, 1);
        assert!(deleted_log.exists() && restarted_log.exists() && stray.exists());
        assert!(archive.exists());
        let report = collect(&state, false).await?;
        assert_eq!((report.runs, report.logs, report.directories), (1, 2, 1));
        assert!(!archive.exists() && outputs.exists());
        assert!(
            run::Entity::find_by_id(&runs[0])
                .one(&state.db)
                .await?
                .is_none()
        );
        assert!(
            run::Entity::find_by_id(&runs[1])
                .one(&state.db)
                .await?
                .is_some()
        );
        assert!(!deleted_log.exists() && !restarted_log.exists() && !stray.exists());
        assert!(reused_log.exists() && live_log.exists());
        assert!(
            log::Entity::find_by_id("reused-source-log")
                .one(&state.db)
                .await?
                .is_some()
        );
        Ok(())
    }

    #[tokio::test]
    async fn expired_active_adhoc_runs_are_preserved_while_finished_ones_are_deleted() -> Result<()>
    {
        use crate::server::database::entities::{adhoc_run, repo};
        let root = tempfile::tempdir()?;
        let mut config = crate::server::config::Config::default();
        config.state.path = root.path().into();
        config.build.gc_roots = root.path().join("roots");
        config.database.url = "sqlite::memory:".into();
        let state = AppState::new(config).await?;

        repo::ActiveModel {
            id: Set(crate::server::api::exec::ADHOC_REPO_ID.into()),
            url: Set("adhoc://local".into()),
            owner: Set(crate::server::api::exec::ADHOC_REPO_OWNER.into()),
            name: Set(crate::server::api::exec::ADHOC_REPO_NAME.into()),
            default_branch: Set("adhoc".into()),
            enabled: Set(false),
            poll_interval: Set(0),
            credentials_ref: Set(None),
            added_by: Set("system".into()),
            created_at: Set(database::now()),
            ..Default::default()
        }
        .insert(&state.db)
        .await?;

        let past = database::now() - 10_000;
        for (id, status) in [("adhoc-active", "building"), ("adhoc-done", "succeeded")] {
            run::ActiveModel {
                id: Set(id.into()),
                repo_id: Set(crate::server::api::exec::ADHOC_REPO_ID.into()),
                branch: Set(format!("adhoc/{id}")),
                commit: Set("a".repeat(40)),
                tree_hash: Set(None),
                status: Set(status.into()),
                priority: Set(10),
                created_at: Set(past),
                started_at: Set(Some(past)),
                finished_at: Set((status == "succeeded").then_some(past)),
                eval_log_id: Set(None),
                config: Set(serde_json::json!({})),
                error: Set(None),
                ..Default::default()
            }
            .insert(&state.db)
            .await?;
            adhoc_run::ActiveModel {
                id: Set(id.into()),
                owner_sub: Set("alice".into()),
                project_key: Set("demo".into()),
                repo_hint_id: Set(None),
                targets_json: Set("{}".into()),
                manifest_hash: Set("a".repeat(64)),
                system_override: Set(None),
                no_cache: Set(false),
                expires_at: Set(past),
            }
            .insert(&state.db)
            .await?;
            let adhoc_path = crate::server::cas::adhoc_dir(&state.config.state.path, id);
            std::fs::create_dir_all(&adhoc_path)?;
            std::fs::write(adhoc_path.join("manifest.json"), b"{}")?;
            state.ephemeral_secrets.lock().unwrap().insert(
                id.into(),
                std::collections::BTreeMap::from([("K".into(), "V".into())]),
            );
        }

        collect(&state, false).await?;

        assert!(
            run::Entity::find_by_id("adhoc-active")
                .one(&state.db)
                .await?
                .is_some()
        );
        assert!(crate::server::cas::adhoc_dir(&state.config.state.path, "adhoc-active").exists());
        assert!(
            state
                .ephemeral_secrets
                .lock()
                .unwrap()
                .contains_key("adhoc-active")
        );

        assert!(
            run::Entity::find_by_id("adhoc-done")
                .one(&state.db)
                .await?
                .is_none()
        );
        assert!(!crate::server::cas::adhoc_dir(&state.config.state.path, "adhoc-done").exists());
        assert!(
            !state
                .ephemeral_secrets
                .lock()
                .unwrap()
                .contains_key("adhoc-done")
        );
        Ok(())
    }
}
