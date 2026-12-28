pub mod jobs;
pub(crate) mod recipe_plan;

const ERROR_BYTES: usize = 16 * 1024;

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use crate::server::core::{
    api::CacheStatus,
    cgroup::CgroupRoot,
    eval::{EvalJob, EvalSettings},
    git::Git,
};
use anyhow::{Context, Result, ensure};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, QueryOrder, Set,
    TransactionTrait,
    sea_query::{Expr, OnConflict},
};
use serde_json::{Value, json};
use tokio::{
    process::Command,
    sync::{mpsc, watch},
    task::JoinSet,
};

use crate::server::{
    AppState,
    database::{
        self,
        entities::{
            job, job_eval, job_restart, job_runtime, log, repo, run, run_event, run_policy,
        },
    },
};

pub struct Pipeline {
    stop: watch::Sender<bool>,
    tasks: JoinSet<()>,
}

/// How long a settings save or Build now waits behind a poll of the same repository;
/// the lock is first-come, first-served.
pub(crate) const SOURCE_WAIT: Duration = Duration::from_secs(120);

#[derive(Default)]
pub(crate) struct SourceLocks {
    locks: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
}

impl SourceLocks {
    pub(crate) async fn lock(&self, id: &str) -> Result<tokio::sync::OwnedMutexGuard<()>> {
        let lock = {
            let mut locks = self
                .locks
                .lock()
                .map_err(|_| anyhow::anyhow!("source lock registry panicked"))?;
            locks.retain(|_, lock| lock.strong_count() > 0);
            match locks.get(id).and_then(Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::new(tokio::sync::Mutex::new(()));
                    locks.insert(id.into(), Arc::downgrade(&lock));
                    lock
                }
            }
        };
        Ok(lock.lock_owned().await)
    }
}

impl Pipeline {
    pub async fn start(state: AppState) -> Result<Self> {
        recover(&state).await?;
        crate::server::publishing::recover(&state).await?;
        crate::server::scheduler::recover(&state).await?;
        crate::server::workers::recover(&state).await?;
        crate::server::roots::recover(&state).await?;
        let cgroups = match CgroupRoot::prepare() {
            Ok(root) => Some(root),
            Err(error) => {
                tracing::warn!(%error, "sandboxed evaluations will fail until cgroup delegation is available");
                None
            }
        };
        let (stop, stopped) = watch::channel(false);
        let mut tasks = JoinSet::new();
        tasks.spawn(poll_loop(state.clone(), stopped.clone()));
        tasks.spawn(crate::server::scheduler::run_loop(
            state.clone(),
            stopped.clone(),
        ));
        tasks.spawn(crate::server::workers::run_loop(
            state.clone(),
            stopped.clone(),
        ));
        tasks.spawn(crate::server::publishing::run_loop(
            state.clone(),
            stopped.clone(),
        ));
        tasks.spawn(crate::server::retention::run_loop(
            state.clone(),
            stopped.clone(),
        ));
        tasks.spawn(crate::server::ci::run_loop(state.clone(), stopped.clone()));
        tasks.spawn(crate::server::schedules::run_loop(
            state.clone(),
            stopped.clone(),
        ));
        tasks.spawn(crate::server::triggers::run_loop(
            state.clone(),
            stopped.clone(),
        ));
        tasks.spawn(crate::server::builders::health_check_loop(
            state.clone(),
            stopped.clone(),
        ));
        let effective_token = state.config.effective_token();
        if let (Some(jwks_url), Some(token_key)) = (
            effective_token.jwks_url.filter(|u| !u.trim().is_empty()),
            state.token_key.as_ref(),
        ) {
            let interval = Duration::from_secs(effective_token.jwks_refresh_secs);
            tasks.spawn(load_signing_keys(
                token_key.verifier().clone(),
                jwks_url.clone(),
                stopped.clone(),
            ));
            let handle = token_key
                .verifier()
                .spawn_jwks_refresher(jwks_url, interval);
            let mut jwks_stop = stopped.clone();
            tasks.spawn(async move {
                let _ = jwks_stop.changed().await;
                handle.abort();
            });
        }
        if let Some(revocations_url) = effective_token
            .revocations_url
            .filter(|u| !u.trim().is_empty())
        {
            let db = state.db.clone();
            let handle = oath::revocation::spawn_revocation_poller(
                oath::revocation::RevocationPollerConfig::new(
                    revocations_url,
                    None,
                    effective_token.revocations_bearer_token_file.clone(),
                    Duration::from_secs(effective_token.revocations_poll_secs),
                ),
                move |entries| {
                    let db = db.clone();
                    async move {
                        for entry in entries {
                            if let Err(error) = crate::server::access::upsert_revocation_tombstone(
                                &db,
                                &entry.jti,
                                Some(&entry.subject),
                                Some(entry.expires_at),
                            )
                            .await
                            {
                                tracing::warn!(jti = %entry.jti, %error, "recording polled revocation");
                            }
                        }
                        Ok(())
                    }
                },
            );
            let mut rev_stop = stopped.clone();
            tasks.spawn(async move {
                let _ = rev_stop.changed().await;
                handle.abort();
            });
        }
        tasks.spawn(eval_loop(state, Arc::new(cgroups), stopped));
        Ok(Self { stop, tasks })
    }

    pub async fn shutdown(mut self) {
        let _ = self.stop.send(true);
        while let Some(result) = self.tasks.join_next().await {
            if let Err(error) = result {
                tracing::error!(%error, "background task stopped");
            }
        }
    }
}

fn worktree_path(state: &AppState, run: &run::Model) -> PathBuf {
    let key = if run.repo_id == crate::server::api::exec::ADHOC_REPO_ID {
        run.id.as_str()
    } else {
        run.commit.as_str()
    };
    state
        .config
        .state
        .path
        .join("worktrees")
        .join(&run.repo_id)
        .join(key)
}

/// Fetches the token signing keys at startup, retrying until the first success.
async fn load_signing_keys(
    verifier: oath::token::TokenVerifier,
    url: String,
    mut stopped: watch::Receiver<bool>,
) {
    let Ok(client) = oath::client::build_http_client(Duration::from_secs(10)) else {
        return;
    };
    let mut delay = Duration::from_secs(1);
    while let Err(error) = verifier.refresh_jwks(&client, &url).await {
        tracing::warn!(%error, "token signing keys are not available yet");
        tokio::select! {
            _ = stopped.changed() => return,
            _ = tokio::time::sleep(delay) => {}
        }
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}

async fn recover(state: &AppState) -> Result<()> {
    for interrupted in run::Entity::find()
        .filter(run::Column::Status.eq("evaluating"))
        .all(&state.db)
        .await?
    {
        requeue_run(state, &interrupted.id).await?;
        if let Some(id) = &interrupted.eval_log_id {
            crate::server::logs::recover(state, id).await?;
        }
        let valid_key = if interrupted.repo_id == crate::server::api::exec::ADHOC_REPO_ID {
            crate::server::core::api::validate_repo_component(&interrupted.id).is_ok()
        } else {
            crate::server::core::git::validate_object_id(&interrupted.commit).is_ok()
        };
        if valid_key {
            let _ = tokio::fs::remove_dir_all(worktree_path(state, &interrupted)).await;
        }
        let _ = tokio::fs::remove_dir_all(
            state
                .config
                .state
                .path
                .join("gcroots")
                .join(&interrupted.id),
        )
        .await;
    }
    sweep_temporary(state).await;
    Ok(())
}

async fn sweep_temporary(state: &AppState) {
    use std::os::unix::fs::MetadataExt;
    let uid = nix::unistd::getuid().as_raw();
    let stale = state.config.build.timeout + Duration::from_secs(3600);
    for (directory, prefix, age) in [
        (state.config.state.path.as_path(), ".tmp", None),
        (Path::new("/tmp"), "cast-events-", Some(stale)),
    ] {
        let Ok(mut entries) = tokio::fs::read_dir(directory).await else {
            continue;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let Ok(metadata) = tokio::fs::symlink_metadata(entry.path()).await else {
                continue;
            };
            let old = age.is_none_or(|age| {
                metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.elapsed().ok())
                    .is_some_and(|elapsed| elapsed > age)
            });
            if entry.file_name().to_string_lossy().starts_with(prefix)
                && metadata.is_dir()
                && metadata.uid() == uid
                && old
                && let Err(error) = tokio::fs::remove_dir_all(entry.path()).await
            {
                tracing::warn!(path = %entry.path().display(), %error, "removing stale temporary directory");
            }
        }
    }
}

async fn poll_loop(state: AppState, mut stopped: watch::Receiver<bool>) {
    let mut due = HashMap::<String, Instant>::new();
    let mut active = HashSet::new();
    let mut polls = JoinSet::new();
    loop {
        tokio::select! {
            _ = stopped.changed() => break,
            Some(result) = polls.join_next(), if !polls.is_empty() => {
                match result {
                    Ok((id, result)) => { active.remove(&id); if let Err(error) = result { tracing::warn!(repo = %id, %error, "poll failed"); } }
                    Err(error) => tracing::error!(%error, "poll task panicked"),
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(250)) => {
                let repos = match repo::Entity::find().filter(repo::Column::Enabled.eq(true)).all(&state.db).await {
                    Ok(repos) => repos,
                    Err(error) => { tracing::error!(%error, "loading repositories"); continue; }
                };
                let ids: HashSet<_> = repos.iter().map(|repo| repo.id.clone()).collect();
                due.retain(|id, _| ids.contains(id));
                for repo in repos {
                    let deadline = due.entry(repo.id.clone()).or_insert_with(|| {
                        let millis = state.config.polling.spread.as_millis().min(u64::MAX as u128 - 1) as u64;
                        Instant::now() + Duration::from_millis(uuid::Uuid::new_v4().as_u128() as u64 % (millis + 1))
                    });
                    if Instant::now() < *deadline || active.contains(&repo.id) { continue; }
                    *deadline = Instant::now() + Duration::from_secs(repo.poll_interval.max(1) as u64);
                    active.insert(repo.id.clone());
                    let state = state.clone();
                    polls.spawn(async move { (repo.id.clone(), poll_repo(&state, &repo).await) });
                }
            }
        }
    }
    polls.abort_all();
    while polls.join_next().await.is_some() {}
}

pub(crate) fn fetcher(repo: &repo::Model) -> Result<Git> {
    let credential_file = repo
        .credentials_ref
        .as_ref()
        .map(|name| {
            crate::server::core::api::validate_repo_component(name)?;
            let directory = std::env::var_os("CREDENTIALS_DIRECTORY")
                .context("fetch credentials require CREDENTIALS_DIRECTORY")?;
            Ok::<_, anyhow::Error>(PathBuf::from(directory).join(name))
        })
        .transpose()?;
    Ok(Git {
        credential_file,
        ..Default::default()
    })
}

async fn poll_repo(state: &AppState, repository: &repo::Model) -> Result<()> {
    let _source = state.source_locks.lock(&repository.id).await?;
    let Some(repository) = repo::Entity::find_by_id(&repository.id)
        .one(&state.db)
        .await?
    else {
        return Ok(());
    };
    if !repository.enabled {
        return Ok(());
    }
    crate::server::rules::poll(state, &repository).await
}

pub(crate) async fn branch_patterns(
    state: &AppState,
    repository: &repo::Model,
) -> Result<Vec<glob::Pattern>> {
    if let Some(settings) =
        crate::server::database::entities::repo_settings::Entity::find_by_id(&repository.id)
            .one(&state.db)
            .await?
    {
        let config = crate::server::core::repo_config::RepoConfig::from_snapshot(
            settings.resolved.unwrap_or(settings.config),
        )?;
        return config
            .trigger_rules(&repository.default_branch)
            .branches
            .iter()
            .map(|branch| glob::Pattern::new(branch).map_err(Into::into))
            .collect();
    }
    #[derive(Default, serde::Deserialize)]
    struct BranchConfig {
        #[serde(default)]
        branches: Vec<String>,
    }
    let latest = run::Entity::find()
        .filter(run::Column::RepoId.eq(&repository.id))
        .filter(run::Column::Branch.eq(&repository.default_branch))
        .filter(run::Column::TreeHash.is_not_null())
        .order_by_desc(run::Column::CreatedAt)
        .order_by_desc(run::Column::Id)
        .one(&state.db)
        .await?;
    let config = latest
        .and_then(|run| serde_json::from_value::<BranchConfig>(run.config).ok())
        .unwrap_or_default();
    config
        .branches
        .iter()
        .map(|branch| glob::Pattern::new(branch))
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
}

pub async fn enqueue(
    state: &AppState,
    repo_id: &str,
    branch: &str,
    commit: &str,
) -> Result<Option<String>> {
    enqueue_inner(state, repo_id, branch, commit, false, None, None, false).await
}

pub(crate) async fn enqueue_event(
    state: &AppState,
    repo_id: &str,
    candidate: &crate::server::rules::Candidate,
) -> Result<Option<String>> {
    enqueue_event_with_options(state, repo_id, candidate, None, false).await
}

pub(crate) async fn enqueue_event_with_options(
    state: &AppState,
    repo_id: &str,
    candidate: &crate::server::rules::Candidate,
    priority_override: Option<i32>,
    force_rebuild: bool,
) -> Result<Option<String>> {
    enqueue_inner(
        state,
        repo_id,
        &candidate.branch,
        &candidate.commit,
        candidate.event.manual,
        Some(&candidate.event),
        priority_override,
        force_rebuild,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn enqueue_inner(
    state: &AppState,
    repo_id: &str,
    branch: &str,
    commit: &str,
    manual: bool,
    event: Option<&crate::server::rules::Event>,
    priority_override: Option<i32>,
    force_rebuild: bool,
) -> Result<Option<String>> {
    crate::server::core::git::validate_object_id(commit)?;
    let transaction = state.db.begin().await?;
    let eligible = repo::Entity::update_many()
        .col_expr(
            repo::Column::Enabled,
            Expr::col(repo::Column::Enabled).into(),
        )
        .filter(repo::Column::Id.eq(repo_id))
        .filter(repo::Column::Enabled.eq(true))
        .exec(&transaction)
        .await?;
    if eligible.rows_affected == 0 {
        return Ok(None);
    }
    let duplicate = if force_rebuild {
        false
    } else if let Some(event) = event {
        let recorded = run_event::Entity::find()
            .filter(run_event::Column::Key.eq(&event.key))
            .one(&transaction)
            .await?
            .is_some();
        recorded
            || (event.tag.is_none()
                && run::Entity::find()
                    .filter(run::Column::RepoId.eq(repo_id))
                    .filter(run::Column::Branch.eq(branch))
                    .filter(run::Column::Commit.eq(commit))
                    .filter(crate::server::rules::legacy_run())
                    .one(&transaction)
                    .await?
                    .is_some())
    } else {
        run::Entity::find()
            .filter(run::Column::RepoId.eq(repo_id))
            .filter(run::Column::Branch.eq(branch))
            .filter(run::Column::Commit.eq(commit))
            .one(&transaction)
            .await?
            .is_some()
    };
    if duplicate {
        return Ok(None);
    }
    let repo_row = repo::Entity::find_by_id(repo_id).one(&transaction).await?;
    let next_number = run::Entity::find()
        .filter(run::Column::RepoId.eq(repo_id))
        .order_by_desc(run::Column::RunNumber)
        .one(&transaction)
        .await?
        .and_then(|row| row.run_number)
        .unwrap_or(0)
        + 1;
    let default_priority = priority_override.unwrap_or_else(|| {
        repo_row
            .as_ref()
            .and_then(|row| row.default_priority)
            .unwrap_or(0)
    });
    let pr_number = event
        .and_then(|event| event.change.as_ref())
        .and_then(|change| change.id.parse::<i32>().ok());
    let id = uuid::Uuid::new_v4().to_string();
    run::ActiveModel {
        id: Set(id.clone()),
        repo_id: Set(repo_id.into()),
        branch: Set(branch.into()),
        commit: Set(commit.into()),
        tree_hash: Set(None),
        status: Set("queued".into()),
        priority: Set(default_priority),
        created_at: Set(database::now()),
        started_at: Set(None),
        finished_at: Set(None),
        eval_log_id: Set(None),
        config: Set(json!({})),
        error: Set(None),
        parent_run_id: Set(None),
        run_number: Set(Some(next_number)),
        attempt: Set(1),
        pr_number: Set(pr_number),
    }
    .insert(&transaction)
    .await?;
    if let Some(event) = event {
        crate::server::rules::record(&transaction, &id, event).await?;
    }
    if manual || force_rebuild {
        run_policy::ActiveModel {
            id: Set(id.clone()),
            reuse_failures: Set(false),
        }
        .insert(&transaction)
        .await?;
    }
    let mut superseded = if event.is_some_and(|event| event.tag.is_some()) {
        Vec::new()
    } else {
        run::Entity::find()
            .filter(run::Column::RepoId.eq(repo_id))
            .filter(run::Column::Branch.eq(branch))
            .filter(run::Column::Id.ne(&id))
            .filter(run::Column::Status.is_in(["queued", "evaluating", "building"]))
            .all(&transaction)
            .await?
    };
    if !superseded.is_empty() {
        let tagged = run_event::Entity::find()
            .filter(run_event::Column::Id.is_in(superseded.iter().map(|run| run.id.clone())))
            .all(&transaction)
            .await?
            .into_iter()
            .filter(|event| event.context.get("tag").is_some_and(Value::is_string))
            .map(|event| event.id)
            .collect::<HashSet<_>>();
        superseded.retain(|run| !tagged.contains(&run.id));
    }
    let old_builds: Vec<_> = superseded
        .iter()
        .filter(|run| run.status == "building")
        .map(|run| run.id.clone())
        .collect();
    let cancelled: Vec<_> = superseded.iter().map(|run| run.id.clone()).collect();
    for old in superseded {
        crate::server::ci::cancel_queued(&transaction, &old.id, "superseded by a newer run")
            .await?;
        let mut old = old.into_active_model();
        old.status = Set("cancelled".into());
        old.finished_at = Set(Some(database::now()));
        old.update(&transaction).await?;
    }
    for old in cancelled {
        crate::server::feed::record_run(&transaction, &old).await?;
    }
    crate::server::feed::record_run(&transaction, &id).await?;
    transaction.commit().await?;
    state.feed.notify();
    for old in old_builds {
        if let Err(error) = crate::server::scheduler::finish_run(state, &old).await {
            tracing::error!(run = %old, %error, "finishing superseded run");
        }
    }
    Ok(Some(id))
}

async fn eval_loop(
    state: AppState,
    cgroups: Arc<Option<CgroupRoot>>,
    mut stopped: watch::Receiver<bool>,
) {
    let mut tasks = JoinSet::new();
    let mut active = HashMap::<tokio::task::Id, (String, String)>::new();
    loop {
        tokio::select! {
            _ = stopped.changed() => break,
            Some(done) = tasks.join_next_with_id(), if !tasks.is_empty() => {
                let id = match done {
                    Ok((id, ())) => id,
                    Err(error) => {
                        tracing::error!(%error, "evaluation task stopped");
                        error.id()
                    }
                };
                active.remove(&id);
                continue;
            }
            _ = tokio::time::sleep(Duration::from_millis(250)) => {}
        }
        while tasks.len() < state.config.eval.concurrency {
            let busy = active
                .values()
                .filter(|(repo_id, _)| repo_id != crate::server::api::exec::ADHOC_REPO_ID)
                .map(|(repo_id, _)| repo_id.clone())
                .collect::<Vec<_>>();
            let active_runs = active
                .values()
                .map(|(_, run_id)| run_id.clone())
                .collect::<Vec<_>>();
            let run = match next_evaluation_excluding(&state, busy, active_runs).await {
                Ok(Some(run)) => run,
                Ok(None) => break,
                Err(error) => {
                    tracing::error!(%error, "loading evaluation queue");
                    break;
                }
            };
            let repository = run.repo_id.clone();
            let run_id = run.id.clone();
            let task = tasks.spawn(evaluate_one(
                state.clone(),
                cgroups.clone(),
                run,
                stopped.clone(),
            ));
            active.insert(task.id(), (repository, run_id));
        }
    }
    while tasks.join_next().await.is_some() {}
}

/// The highest-priority oldest queued run of a repository that has no evaluation running.
#[cfg_attr(not(test), allow(dead_code))]
async fn next_evaluation(state: &AppState, busy: Vec<String>) -> Result<Option<run::Model>> {
    next_evaluation_excluding(state, busy, Vec::new()).await
}

async fn next_evaluation_excluding(
    state: &AppState,
    busy: Vec<String>,
    active_runs: Vec<String>,
) -> Result<Option<run::Model>> {
    let busy: Vec<String> = busy
        .into_iter()
        .filter(|repo_id| repo_id != crate::server::api::exec::ADHOC_REPO_ID)
        .collect();
    let mut query = run::Entity::find()
        .filter(run::Column::Status.eq("queued"))
        .filter(run::Column::RepoId.is_not_in(busy));
    if !active_runs.is_empty() {
        query = query.filter(run::Column::Id.is_not_in(active_runs));
    }
    Ok(query
        .order_by_desc(run::Column::Priority)
        .order_by_asc(run::Column::CreatedAt)
        .order_by_asc(run::Column::Id)
        .one(&state.db)
        .await?)
}

async fn evaluate_one(
    state: AppState,
    cgroups: Arc<Option<CgroupRoot>>,
    run: run::Model,
    mut stopped: watch::Receiver<bool>,
) {
    let active = match EvaluationGuard::new(&state, &run.id) {
        Ok(active) => active,
        Err(error) => {
            tracing::error!(%error, "registering evaluation");
            return;
        }
    };
    let result = evaluate(&state, &run, cgroups.as_ref().as_ref(), &mut stopped).await;
    if let Err(error) = result {
        let persisted = if *stopped.borrow() {
            tracing::info!(run = %run.id, "evaluation interrupted by shutdown; requeued");
            requeue_run(&state, &run.id).await
        } else {
            tracing::warn!(run = %run.id, %error, "evaluation failed");
            fail_run(&state, &run.id, &format!("{error:#}")).await
        };
        if let Err(error) = persisted {
            tracing::error!(%error, "persisting evaluation result");
        }
    }
    if let Err(error) = finish_evaluation(&state, &run.id, active).await {
        tracing::error!(%error, "cleaning up evaluation");
    }
}

async fn finish_evaluation(state: &AppState, id: &str, active: EvaluationGuard) -> Result<()> {
    let _control = state.run_control.lock().await;
    let result = async {
        let parent = run::Entity::find_by_id(id).one(&state.db).await?;
        if parent.is_none()
            || (parent.is_some_and(|run| run.status != "building")
                && job::Entity::find()
                    .filter(job::Column::RunId.eq(id))
                    .filter(job::Column::Status.eq("building"))
                    .one(&state.db)
                    .await?
                    .is_none())
        {
            crate::server::roots::cleanup_run(state, id).await?;
        }
        Ok(())
    }
    .await;
    drop(active);
    result
}

async fn safe_nix_options(state: &AppState) -> Result<(Vec<String>, Vec<String>)> {
    let mut command = Command::new("nix");
    command.args([
        "--extra-experimental-features",
        "nix-command",
        "config",
        "show",
        "--json",
    ]);
    let output =
        crate::server::core::process::output(&mut command, Duration::from_secs(30), 1024 * 1024)
            .await?;
    ensure!(output.status.success(), "cannot read Nix configuration");
    let config: Value = serde_json::from_slice(&output.stdout)?;
    let strings = |name: &str| -> Vec<String> {
        config[name]["value"]
            .as_array()
            .map(|array| {
                array
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut substituters = strings("substituters");
    substituters.extend(state.config.build.extra_substituters.clone());
    substituters.sort();
    substituters.dedup();
    Ok((substituters, strings("trusted-public-keys")))
}

async fn evaluate(
    state: &AppState,
    run: &run::Model,
    cgroups: Option<&CgroupRoot>,
    stopped: &mut watch::Receiver<bool>,
) -> Result<()> {
    let changed = run::Entity::update_many()
        .col_expr(run::Column::Status, Expr::value("evaluating"))
        .col_expr(run::Column::StartedAt, Expr::value(database::now()))
        .filter(run::Column::Id.eq(&run.id))
        .filter(run::Column::Status.eq("queued"))
        .exec(&state.db)
        .await?;
    if changed.rows_affected == 0 {
        return Ok(());
    }
    let _ = crate::server::feed::append_run(state, &run.id).await;
    let repository = repo::Entity::find_by_id(&run.repo_id)
        .one(&state.db)
        .await?
        .context("repository removed")?;
    if repository.id != crate::server::api::exec::ADHOC_REPO_ID {
        crate::server::webhooks::dispatch(
            state,
            "run.started",
            Some((repository.owner.clone(), repository.name.clone())),
            json!({
                "run_id": run.id,
                "repo": format!("{}/{}", repository.owner, repository.name),
                "branch": run.branch,
                "commit": run.commit,
                "status": "evaluating",
            }),
        );
    }
    let worktree = worktree_path(state, run);
    let roots = state.config.state.path.join("gcroots").join(&run.id);
    let result = evaluate_inner(state, run, &repository, &worktree, &roots, cgroups, stopped).await;
    let _ = tokio::fs::remove_dir_all(&worktree).await;
    if result.is_err()
        && run::Entity::find_by_id(&run.id)
            .one(&state.db)
            .await?
            .is_none_or(|current| current.status != "building")
    {
        let _ = tokio::fs::remove_dir_all(&roots).await;
    }
    result
}

struct EvaluationGuard {
    active: Arc<std::sync::Mutex<HashSet<String>>>,
    id: String,
}
impl EvaluationGuard {
    fn new(state: &AppState, id: &str) -> Result<Self> {
        state
            .evaluating
            .lock()
            .map_err(|_| anyhow::anyhow!("evaluation registry panicked"))?
            .insert(id.into());
        Ok(Self {
            active: state.evaluating.clone(),
            id: id.into(),
        })
    }
}
impl Drop for EvaluationGuard {
    fn drop(&mut self) {
        if let Ok(mut active) = self.active.lock() {
            active.remove(&self.id);
        }
    }
}

async fn evaluate_inner(
    state: &AppState,
    run: &run::Model,
    repository: &repo::Model,
    worktree: &Path,
    roots: &Path,
    cgroups: Option<&CgroupRoot>,
    stopped: &mut watch::Receiver<bool>,
) -> Result<()> {
    let restarting = job_restart::Entity::find().all(&state.db).await?;
    let selected = job::Entity::find()
        .filter(job::Column::RunId.eq(&run.id))
        .filter(job::Column::Id.is_in(restarting.into_iter().map(|row| row.id)))
        .all(&state.db)
        .await?;
    let mut selected = (!selected.is_empty()).then(|| {
        selected
            .into_iter()
            .map(|row| (row.attr, row.id))
            .collect::<HashMap<_, _>>()
    });
    let adhoc = crate::server::database::entities::adhoc_run::Entity::find_by_id(&run.id)
        .one(&state.db)
        .await?;
    let (tree, eval_revision) = if let Some(adhoc_row) = &adhoc {
        let manifest = crate::server::cas::load_run_manifest(&state.config.state.path, &run.id)?;
        crate::server::cas::hydrate_manifest_from_s3(state, &manifest).await?;
        let synth_commit = crate::server::cas::materialize_worktree(
            state.config.state.path.clone(),
            manifest,
            worktree.to_path_buf(),
        )
        .await?;
        (adhoc_row.manifest_hash.clone(), synth_commit)
    } else {
        let fetcher = fetcher(repository)?;
        let checkout = fetcher.checkout(&repository.url, &run.commit, worktree);
        let tree = tokio::select! {
            result = checkout => result?,
            _ = stopped.changed() => anyhow::bail!("server stopped during checkout"),
        };
        (tree, run.commit.clone())
    };
    let log_id = uuid::Uuid::new_v4().to_string();
    let log_path = state.config.state.path.join("logs").join(&log_id);
    let capture = state
        .logs
        .create(
            &log_id,
            log_path.clone(),
            state.config.log_cap_bytes()?.try_into()?,
        )
        .await?;
    log::ActiveModel {
        id: Set(log_id.clone()),
        path: Set(log_path.to_string_lossy().into_owned()),
        size: Set(0),
        truncated: Set(false),
    }
    .insert(&state.db)
    .await?;
    run::Entity::update_many()
        .col_expr(run::Column::EvalLogId, Expr::value(log_id.clone()))
        .filter(run::Column::Id.eq(&run.id))
        .exec(&state.db)
        .await?;
    let mut group = None;
    let result = async {
    let config = if let Some(adhoc_row) = &adhoc {
        let parsed = crate::server::api::exec::parse_adhoc_payload(&adhoc_row.targets_json)?;
        if parsed.inline.is_some() {
            let sys = adhoc_row
                .system_override
                .clone()
                .unwrap_or_else(crate::server::core::recipes::native_system);
            let secret_names: Vec<String> = state
                .ephemeral_secrets
                .lock()
                .ok()
                .and_then(|map| map.get(&run.id).map(|m| m.keys().cloned().collect()))
                .unwrap_or_default();
            let env_desc = match parsed.inline.as_ref() {
                Some(spec) if spec.shell.is_some() => {
                    format!("shell {}", spec.shell.as_deref().unwrap_or_default())
                }
                Some(spec) if !spec.packages.is_empty() => {
                    format!("packages [{}]", spec.packages.join(", "))
                }
                _ if worktree.join("flake.nix").is_file() => {
                    "auto flake devShell (fallback to base)".into()
                }
                _ => "base Nix environment".into(),
            };
            capture
                .append(format!("[cast: inline exec on {sys} using {env_desc}]\n").into_bytes())
                .await?;
            crate::server::api::exec::build_inline_config(
                &parsed,
                &sys,
                &secret_names,
                &adhoc_row.project_key,
            )?
        } else {
            let mut config =
                recipe_plan::load(state, run, repository, worktree, stopped, &capture).await?;
            crate::server::api::exec::filter_config_for_targets(
                &mut config,
                &parsed.targets,
                parsed.only,
                adhoc_row.system_override.as_deref(),
            )?;
            config
        }
    } else {
        recipe_plan::load(state, run, repository, worktree, stopped, &capture).await?
    };
    if state.config.publish.bank_endpoint.is_some() {
        for cache in crate::server::publishing::disallowed_caches(state, &repository.id, &config).await? {
            capture
                .append(format!("[cast: cache {cache} is not allowed for this repository; its publications will fail]\n").into_bytes())
                .await?;
        }
    }
    let input_locks = crate::server::manifests::input_locks(worktree, &config)?;
    run::Entity::update_many()
        .col_expr(run::Column::TreeHash, Expr::value(tree))
        .col_expr(run::Column::Config, Expr::value(config.snapshot()?))
        .filter(run::Column::Id.eq(&run.id))
        .exec(&state.db)
        .await?;
    tokio::fs::create_dir_all(roots).await?;
    let (substituters, trusted_public_keys) = safe_nix_options(state).await?;
    let eval_timeout = repository
        .eval_timeout_secs
        .and_then(|secs| u64::try_from(secs).ok())
        .map(Duration::from_secs)
        .unwrap_or(state.config.eval.timeout);
    let settings = EvalSettings {
        revision: eval_revision,
        workers: state.config.eval.workers,
        max_memory_size: state.config.eval.max_memory_size,
        sandbox: state.config.eval.sandbox,
        procfs: state.config.eval.procfs,
        timeout: eval_timeout,
        gc_roots: roots.into(),
        netrc_file: None,
        substituters,
        trusted_public_keys,
        lock_override: None,
    };
    group = if settings.sandbox {
        Some(
            cgroups
                .context("evaluation requires the delegated cast.service memory cgroup")?
                .create(&run.id, state.config.eval.memory_limit)?,
        )
    } else {
        None
    };
    let locks = crate::server::locks::resolve(state, run, &config, worktree, &settings, group.as_ref(), &capture).await?;
    let input_locks = generated_locks(input_locks, &locks.digests);
    let attr_filter: HashSet<String> = crate::server::rules::event(state, &run.id)
        .await?
        .map(|ev| ev.attributes.into_iter().collect())
        .unwrap_or_default();
        let (sender, mut receiver) = mpsc::channel(2);
        let evaluation = recipe_plan::evaluate(worktree, &config, &settings, group.as_ref(), selected.clone(), &locks.overrides, sender);
        tokio::pin!(evaluation);
        let mut done = None;
        let mut errors = 0;
        let mut job_count = 0;
        let mut cancellation_tick = tokio::time::interval(Duration::from_millis(200));
        let mut flush = tokio::time::interval(Duration::from_secs(1));
        let stream_result = loop {
            tokio::select! {
                result = &mut evaluation, if done.is_none() => { done = Some(result); }
                event = receiver.recv() => {
                    match event {
                        Some(recipe_plan::Event::Job { recipe, evaluated }) => {
                            if !attr_filter.is_empty() && !attr_filter.contains(&evaluated.attr) {
                                continue;
                            }
                            let replacement = if let Some(selected) = &mut selected {
                                let Some(id) = selected.remove(&evaluated.attr) else { continue; };
                                Some(id)
                            } else { None };
                            errors += usize::from(evaluated.error.is_some());
                            if job_count >= state.config.eval.max_jobs {
                                break Err(anyhow::anyhow!("evaluation produced more than {} jobs; narrow the selection or raise eval.max-jobs", state.config.eval.max_jobs));
                            }
                            let ordinal = job_count as i64;
                            job_count += 1;
                            if let Err(error) = store_job_at(state, &run.id, evaluated, replacement.as_deref(), recipe.as_deref(), ordinal).await { break Err(error); }
                        }
                        Some(recipe_plan::Event::Diagnostic(bytes)) => {
                            if let Err(error) = capture.append(bytes).await { break Err(error); }
                        }
                        None => { if let Some(result) = done.take() { break result; } }
                    }
                }
                _ = stopped.changed() => break Err(anyhow::anyhow!("server stopped during evaluation")),
                _ = flush.tick() => { if let Err(error) = capture.flush().await { break Err(error); } }
                _ = cancellation_tick.tick() => {
                    let current = run::Entity::find_by_id(&run.id).one(&state.db).await?;
                    if current.is_none_or(|run| run.status == "cancelled") { break Err(anyhow::anyhow!("evaluation cancelled")); }
                }
            }
        };
        let stream_result = match (stream_result, config.jobs.as_ref().filter(|jobs| !jobs.is_empty() && selected.is_none())) {
            (Ok(()), Some(jobs)) => {
                let environments = jobs::evaluate(state, run, &config, worktree, &settings, group.as_ref(), &locks, jobs, &capture, job_count).await;
                environments.map(|stored| { job_count += stored; })
            }
            (result, _) => result,
        };
        crate::server::manifests::record(state, run, &config, input_locks, stream_result.as_ref().err().map(|e| format!("{e:#}"))).await?;
        stream_result?;
        ensure!(job_count > 0 || config.recipes.as_ref().is_some_and(Vec::is_empty), "selection contains no buildable derivations");
        if job_count == 0 {
            capture.append(b"[cast: Lua configuration registered no recipes; no build requested]\n".to_vec()).await?;
        }
        ensure!(errors == 0, "{errors} attribute(s) failed evaluation");
        ensure!(selected.as_ref().is_none_or(HashMap::is_empty), "requested attribute missing from restarted evaluation");
        let updated = run::Entity::update_many().col_expr(run::Column::Status, Expr::value("building"))
            .filter(run::Column::Id.eq(&run.id)).filter(run::Column::Status.eq("evaluating")).exec(&state.db).await?;
        ensure!(updated.rows_affected == 1, "evaluation cancelled before job handoff");
        if let Err(error) = crate::server::feed::append_run(state, &run.id).await {
            tracing::warn!(run = %run.id, %error, "recording the planned run in the feed");
            let _ = capture.append(format!("[cast: warning: the event feed missed this run's plan: {error:#}]\n").into_bytes()).await;
        }
        state.dispatch.notify_one();
        Ok(())
    }.await;
    if let Err(error) = &result {
        let _ = capture
            .append(format!("\n[cast: {error:#}]\n").into_bytes())
            .await;
    }
    let group_result = if let Some(group) = group {
        group.cleanup().await
    } else {
        Ok(())
    };
    close_evaluation(state, run, result, group_result, &log_id, &capture).await
}

/// Records late cleanup failures in the evaluation log and closes it; only a failure of the
/// evaluation itself is returned, so a run that was handed off keeps building.
async fn close_evaluation(
    state: &AppState,
    run: &run::Model,
    result: Result<()>,
    group_result: Result<()>,
    log_id: &str,
    capture: &Arc<crate::server::logs::LiveLog>,
) -> Result<()> {
    if let (Ok(()), Err(error)) = (&result, &group_result) {
        let _ = capture
            .append(
                format!("[cast: warning: cleaning up the evaluation cgroup failed: {error:#}]\n")
                    .into_bytes(),
            )
            .await;
    }
    let log_result = crate::server::logs::finish(state, log_id, capture).await;
    if let Err(error) = result {
        let bytes = capture.subscribe().await?.0.bytes;
        let tail = &bytes[bytes.len().saturating_sub(4096)..];
        return Err(error.context(format!(
            "evaluator stderr: {}",
            String::from_utf8_lossy(tail)
        )));
    }
    for (what, result) in [
        ("closing evaluation log", log_result),
        ("cleaning up evaluation cgroup", group_result),
    ] {
        if let Err(error) = result {
            tracing::warn!(run = %run.id, %error, "{what} after job handoff");
        }
    }
    Ok(())
}

#[cfg(test)]
async fn store_job(
    state: &AppState,
    run_id: &str,
    evaluated: EvalJob,
    replacement: Option<&str>,
    recipe: Option<&str>,
) -> Result<()> {
    use sea_orm::PaginatorTrait;
    let ordinal = job::Entity::find()
        .filter(job::Column::RunId.eq(run_id))
        .count(&state.db)
        .await? as i64;
    store_job_at(state, run_id, evaluated, replacement, recipe, ordinal).await
}

async fn store_job_at(
    state: &AppState,
    run_id: &str,
    mut evaluated: EvalJob,
    replacement: Option<&str>,
    recipe: Option<&str>,
    ordinal: i64,
) -> Result<()> {
    if let Some(error) = &mut evaluated.error
        && error.len() > ERROR_BYTES
    {
        let mut end = ERROR_BYTES;
        while !error.is_char_boundary(end) {
            end -= 1;
        }
        error.truncate(end);
        error.push_str("\n[cast: evaluation error truncated]");
    }
    let transaction = state.db.begin().await?;
    let status = if evaluated.error.is_some() {
        "failed"
    } else {
        "queued"
    };
    let cache = match evaluated.cache_status {
        Some(CacheStatus::Cached) => "cached",
        Some(CacheStatus::Local) => "local",
        _ => "notBuilt",
    };
    let id = replacement
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let row = job::ActiveModel {
        id: Set(id.clone()),
        run_id: Set(run_id.into()),
        attr: Set(evaluated.attr.clone()),
        system: Set(evaluated.system.clone().unwrap_or_default()),
        drv_path: Set(evaluated.drv_path.clone().unwrap_or_default()),
        outputs: Set(serde_json::to_value(&evaluated.outputs)?),
        cache_status: Set(cache.into()),
        status: Set(status.into()),
        builder: Set(None),
        started_at: Set(None),
        finished_at: Set(evaluated.error.as_ref().map(|_| database::now())),
        log_id: Set(None),
        error: Set(evaluated.error.clone()),
        attempts: Set(0),
    };
    if replacement.is_some() {
        row.update(&transaction).await?;
    } else {
        row.insert(&transaction).await?;
    }
    let mut raw = serde_json::to_value(&evaluated)?;
    if let Some(recipe) = recipe {
        raw["recipe"] = json!(recipe);
        raw["attr"] = json!(
            evaluated
                .attr
                .strip_prefix(&format!("{recipe}::"))
                .context("missing recipe namespace")?
        );
    }
    job_eval::Entity::insert(job_eval::ActiveModel {
        id: Set(id.clone()),
        warnings: Set(serde_json::to_value(&evaluated.warnings)?),
        raw: Set(raw),
    })
    .on_conflict(
        OnConflict::column(job_eval::Column::Id)
            .update_columns([job_eval::Column::Warnings, job_eval::Column::Raw])
            .to_owned(),
    )
    .exec(&transaction)
    .await?;
    if replacement.is_some() {
        job_restart::Entity::delete_by_id(id)
            .exec(&transaction)
            .await?;
    } else {
        job_runtime::ActiveModel {
            id: Set(id),
            ordinal: Set(ordinal),
            cancel_requested: Set(false),
        }
        .insert(&transaction)
        .await?;
    }
    transaction.commit().await?;
    Ok(())
}

fn generated_locks(mut inputs: Value, digests: &HashMap<Option<String>, String>) -> Value {
    if let Some(entries) = inputs.as_array_mut() {
        for entry in entries {
            let recipe = entry["recipe"].as_str().map(str::to_owned);
            if let Some(digest) = digests.get(&recipe) {
                entry["generated_lock_sha256"] = json!(digest);
            }
        }
    }
    inputs
}

async fn requeue_run(state: &AppState, id: &str) -> Result<()> {
    let transaction = state.db.begin().await?;
    let restarting = job_restart::Entity::find().all(&transaction).await?;
    let selected = job::Entity::find()
        .filter(job::Column::RunId.eq(id))
        .filter(job::Column::Id.is_in(restarting.into_iter().map(|row| row.id)))
        .one(&transaction)
        .await?
        .is_some();
    let requeued = run::Entity::update_many()
        .col_expr(run::Column::Status, Expr::value("queued"))
        .col_expr(run::Column::StartedAt, Expr::value(Option::<i64>::None))
        .filter(run::Column::Id.eq(id))
        .filter(run::Column::Status.eq("evaluating"))
        .exec(&transaction)
        .await?;
    if requeued.rows_affected == 1 && !selected {
        job::Entity::delete_many()
            .filter(job::Column::RunId.eq(id))
            .exec(&transaction)
            .await?;
    }
    transaction.commit().await?;
    Ok(())
}

async fn fail_run(state: &AppState, id: &str, error: &str) -> Result<()> {
    let mut end = error.len().min(4096);
    while !error.is_char_boundary(end) {
        end -= 1;
    }
    let error = &error[..end];
    let transaction = state.db.begin().await?;
    let Some(current) = run::Entity::find_by_id(id).one(&transaction).await? else {
        return Ok(());
    };
    if !matches!(
        current.status.as_str(),
        "queued" | "evaluating" | "cancelled"
    ) {
        return Ok(());
    }
    run::Entity::update_many()
        .col_expr(run::Column::Status, Expr::value("failed"))
        .col_expr(run::Column::Error, Expr::value(error))
        .col_expr(run::Column::FinishedAt, Expr::value(database::now()))
        .filter(run::Column::Id.eq(id))
        .filter(run::Column::Status.is_in(["queued", "evaluating"]))
        .exec(&transaction)
        .await?;
    job::Entity::update_many()
        .col_expr(job::Column::Status, Expr::value("skipped"))
        .col_expr(job::Column::Error, Expr::value(error))
        .col_expr(job::Column::FinishedAt, Expr::value(database::now()))
        .filter(job::Column::RunId.eq(id))
        .filter(job::Column::Status.eq("queued"))
        .exec(&transaction)
        .await?;
    crate::server::feed::record_run(&transaction, id).await?;
    transaction.commit().await?;
    if let Ok(mut secrets) = state.ephemeral_secrets.lock() {
        secrets.remove(id);
    }
    state.feed.notify();
    if matches!(current.status.as_str(), "queued" | "evaluating")
        && current.repo_id != crate::server::api::exec::ADHOC_REPO_ID
        && let Ok(Some(repository)) = repo::Entity::find_by_id(&current.repo_id)
            .one(&state.db)
            .await
    {
        crate::server::webhooks::dispatch(
            state,
            "run.failed",
            Some((repository.owner.clone(), repository.name.clone())),
            json!({
                "run_id": current.id,
                "repo": format!("{}/{}", repository.owner, repository.name),
                "branch": current.branch,
                "commit": current.commit,
                "status": "failed",
                "error": error,
            }),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::PaginatorTrait;

    #[tokio::test]
    async fn source_observations_serialize_per_repo_and_release_on_cancellation() -> Result<()> {
        let locks = SourceLocks::default();
        let first = locks.lock("first").await?;
        let second = locks.lock("second").await?;
        assert!(
            tokio::time::timeout(Duration::from_millis(10), locks.lock("first"))
                .await
                .is_err()
        );
        assert_eq!(locks.locks.lock().unwrap().len(), 2);
        drop(first);
        drop(second);
        let next = locks.lock("next").await?;
        assert_eq!(locks.locks.lock().unwrap().len(), 1);
        drop(next);
        let _first = tokio::time::timeout(Duration::from_secs(1), locks.lock("first")).await??;
        Ok(())
    }

    async fn fixture() -> Result<(tempfile::TempDir, AppState, repo::Model)> {
        let root = tempfile::tempdir()?;
        let mut config = crate::server::config::Config::default();
        config.state.path = root.path().into();
        config.build.gc_roots = root.path().join("persistent-roots");
        config.database.url = "sqlite::memory:".into();
        let state = AppState::new(config).await?;
        let repo = database::add_repo(
            &state.db,
            crate::server::core::api::AddRepo {
                url: "https://example.org/team/project".into(),
                owner: "team".into(),
                name: "project".into(),
                default_branch: "main".into(),
                poll_interval: 60,
                credentials_ref: None,
                private: false,
                forge: None,
                description: None,
                default_priority: None,
                build_timeout_secs: None,
                eval_timeout_secs: None,
                max_concurrent_jobs: None,
                retention_run_age_secs: None,
                retention_runs_per_repo: None,
            },
            "test",
        )
        .await?;
        Ok((root, state, repo))
    }

    fn evaluated() -> Result<EvalJob> {
        EvalJob::parse(br#"{"attr":"x86_64-linux.example","system":"x86_64-linux","drvPath":"/nix/store/00000000000000000000000000000000-example.drv","outputs":{"out":"/nix/store/11111111111111111111111111111111-example"},"cacheStatus":"cached","warnings":["example warning"]}"#)
    }

    #[tokio::test]
    async fn manifests_preserve_evaluation_history_aliases_and_selection() -> Result<()> {
        use crate::server::database::entities::run_manifest;
        let (root, state, repository) = fixture().await?;
        let id = enqueue(&state, &repository.id, "main", &"a".repeat(40))
            .await?
            .unwrap();
        let parent = run::Entity::find_by_id(&id).one(&state.db).await?.unwrap();
        let config = crate::server::core::repo_config::RepoConfig::default();
        std::fs::write(
            root.path().join("flake.lock"),
            r#"{"version":7,"root":"root","nodes":{"root":{}}}"#,
        )?;
        let locks = crate::server::manifests::input_locks(root.path(), &config)?;
        for attr in ["packages.x86_64-linux.alias", "checks.x86_64-linux.example"] {
            let mut evaluation = evaluated()?;
            evaluation.attr = attr.into();
            store_job(&state, &id, evaluation, None, None).await?;
        }
        crate::server::manifests::record(&state, &parent, &config, locks.clone(), None).await?;
        let first = run_manifest::Entity::find().one(&state.db).await?.unwrap();
        assert_eq!(first.content["revision"], "a".repeat(40));
        assert_eq!(
            first.content["inputs"][0]["lock_sha256"]
                .as_str()
                .unwrap()
                .len(),
            64
        );
        let entries = first.content["jobs"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1]["alias_of"], entries[0]["job_id"]);
        assert!(
            entries
                .iter()
                .all(|entry| entry["blocked_reason"].is_null())
        );
        job::Entity::update_many()
            .col_expr(job::Column::CacheStatus, Expr::value("notBuilt"))
            .filter(job::Column::RunId.eq(&id))
            .exec(&state.db)
            .await?;
        crate::server::manifests::record(
            &state,
            &parent,
            &config,
            locks,
            Some("second evaluation".into()),
        )
        .await?;
        let rows = run_manifest::Entity::find().all(&state.db).await?;
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows.iter().find(|row| row.id == first.id).unwrap().content,
            first.content
        );
        let latest = rows.iter().find(|row| row.id != first.id).unwrap();
        assert!(
            latest.content["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry["blocked_reason"].is_string())
        );
        let response = tower::ServiceExt::oneshot(
            crate::server::api::router(state.clone()),
            axum::http::Request::builder()
                .uri(format!("/api/v1/runs/{id}/manifests"))
                .header("host", "localhost:8090")
                .body(axum::body::Body::empty())?,
        )
        .await?;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let data = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
        assert_eq!(
            serde_json::from_slice::<Value>(&data)?
                .as_array()
                .unwrap()
                .len(),
            2
        );
        run::Entity::delete_by_id(id).exec(&state.db).await?;
        assert_eq!(run_manifest::Entity::find().count(&state.db).await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn empty_runs_require_an_explicit_lua_no_recipe_plan() -> Result<()> {
        let (_root, state, repository) = fixture().await?;
        for (revision, config, expected) in [
            ('a', json!({}), "failed"),
            ('b', json!({"recipes": []}), "succeeded"),
        ] {
            let id = enqueue(
                &state,
                &repository.id,
                "main",
                &revision.to_string().repeat(40),
            )
            .await?
            .unwrap();
            run::Entity::update_many()
                .col_expr(run::Column::Status, Expr::value("building"))
                .col_expr(run::Column::Config, Expr::value(config))
                .filter(run::Column::Id.eq(&id))
                .exec(&state.db)
                .await?;
            crate::server::scheduler::finish_run(&state, &id).await?;
            assert_eq!(
                run::Entity::find_by_id(id)
                    .one(&state.db)
                    .await?
                    .unwrap()
                    .status,
                expected
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn recipe_jobs_preserve_source_attributes_and_namespaces() -> Result<()> {
        let (_root, state, repo) = fixture().await?;
        let run = enqueue(&state, &repo.id, "main", &"a".repeat(40))
            .await?
            .unwrap();
        for name in ["first", "second"] {
            let mut value = evaluated()?;
            value.attr = format!("{name}::{}", value.attr);
            store_job(&state, &run, value, None, Some(name)).await?;
        }
        let jobs = job::Entity::find()
            .filter(job::Column::RunId.eq(run))
            .all(&state.db)
            .await?;
        assert_eq!(jobs.len(), 2);
        for job in jobs {
            let raw = job_eval::Entity::find_by_id(&job.id)
                .one(&state.db)
                .await?
                .unwrap()
                .raw;
            assert_eq!(raw["attr"], "x86_64-linux.example");
            assert_eq!(
                job.attr,
                format!("{}::x86_64-linux.example", raw["recipe"].as_str().unwrap())
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn new_heads_cancel_only_same_branch_and_commit_keys_are_unique() -> Result<()> {
        let (_root, state, repo) = fixture().await?;
        let first = enqueue(&state, &repo.id, "main", &"a".repeat(40))
            .await?
            .unwrap();
        assert!(
            enqueue(&state, &repo.id, "main", &"a".repeat(40))
                .await?
                .is_none()
        );
        let feature = enqueue(&state, &repo.id, "feature", &"a".repeat(40))
            .await?
            .unwrap();
        store_job(&state, &first, evaluated()?, None, None).await?;
        enqueue(&state, &repo.id, "main", &"b".repeat(40)).await?;
        assert_eq!(
            run::Entity::find_by_id(&first)
                .one(&state.db)
                .await?
                .unwrap()
                .status,
            "cancelled"
        );
        assert_eq!(
            run::Entity::find_by_id(feature)
                .one(&state.db)
                .await?
                .unwrap()
                .status,
            "queued"
        );
        assert_eq!(
            job::Entity::find()
                .filter(job::Column::RunId.eq(first))
                .one(&state.db)
                .await?
                .unwrap()
                .status,
            "skipped"
        );
        Ok(())
    }

    #[tokio::test]
    async fn selected_re_evaluation_preserves_siblings_identity_and_queue_order() -> Result<()> {
        let (_root, state, repo) = fixture().await?;
        let run_id = enqueue(&state, &repo.id, "main", &"a".repeat(40))
            .await?
            .unwrap();
        store_job(&state, &run_id, evaluated()?, None, None).await?;
        let first = job::Entity::find().one(&state.db).await?.unwrap();
        let mut second = evaluated()?;
        second.attr = "x86_64-linux.sibling".into();
        store_job(&state, &run_id, second, None, None).await?;
        let sibling = job::Entity::find()
            .filter(job::Column::Id.ne(&first.id))
            .one(&state.db)
            .await?
            .unwrap();
        let order = job_runtime::Entity::find_by_id(&first.id)
            .one(&state.db)
            .await?
            .unwrap();
        job_restart::ActiveModel {
            id: Set(first.id.clone()),
        }
        .insert(&state.db)
        .await?;
        let mut fresh = evaluated()?;
        fresh.warnings.clear();
        store_job(&state, &run_id, fresh, Some(&first.id), None).await?;
        assert_eq!(job::Entity::find().count(&state.db).await?, 2);
        assert_eq!(
            job::Entity::find_by_id(&sibling.id).one(&state.db).await?,
            Some(sibling)
        );
        assert_eq!(
            job_runtime::Entity::find_by_id(&first.id)
                .one(&state.db)
                .await?,
            Some(order)
        );
        assert!(
            job_restart::Entity::find_by_id(&first.id)
                .one(&state.db)
                .await?
                .is_none()
        );
        assert_eq!(
            job_eval::Entity::find_by_id(&first.id)
                .one(&state.db)
                .await?
                .unwrap()
                .warnings,
            json!([])
        );
        Ok(())
    }

    #[tokio::test]
    async fn deletion_on_either_side_of_evaluation_handoff_releases_roots() -> Result<()> {
        for delete_before_finish in [true, false] {
            let (_root, state, repository) = fixture().await?;
            let id = enqueue(&state, &repository.id, "main", &"a".repeat(40))
                .await?
                .unwrap();
            let active = EvaluationGuard::new(&state, &id)?;
            run::Entity::update_many()
                .col_expr(run::Column::Status, Expr::value("building"))
                .filter(run::Column::Id.eq(&id))
                .exec(&state.db)
                .await?;
            let directory = state.config.state.path.join("gcroots").join(&id);
            tokio::fs::create_dir_all(&directory).await?;
            if delete_before_finish {
                crate::server::roots::delete_repo(&state, &repository.id).await?;
                assert!(directory.exists());
            }
            finish_evaluation(&state, &id, active).await?;
            if !delete_before_finish {
                assert!(directory.exists());
                crate::server::roots::delete_repo(&state, &repository.id).await?;
            }
            assert!(!directory.exists());
            assert!(!state.evaluating.lock().unwrap().contains(&id));
        }
        Ok(())
    }

    #[tokio::test]
    async fn evaluation_cleanup_keeps_roots_for_a_superseded_running_build() -> Result<()> {
        let (_root, state, repository) = fixture().await?;
        let id = enqueue(&state, &repository.id, "main", &"a".repeat(40))
            .await?
            .unwrap();
        let active = EvaluationGuard::new(&state, &id)?;
        store_job(&state, &id, evaluated()?, None, None).await?;
        run::Entity::update_many()
            .col_expr(run::Column::Status, Expr::value("cancelled"))
            .exec(&state.db)
            .await?;
        job::Entity::update_many()
            .col_expr(job::Column::Status, Expr::value("building"))
            .exec(&state.db)
            .await?;
        let directory = state.config.state.path.join("gcroots").join(&id);
        tokio::fs::create_dir_all(&directory).await?;
        finish_evaluation(&state, &id, active).await?;
        assert!(directory.exists());
        job::Entity::update_many()
            .col_expr(job::Column::Status, Expr::value("succeeded"))
            .exec(&state.db)
            .await?;
        crate::server::scheduler::finish_run(&state, &id).await?;
        assert!(!directory.exists());
        Ok(())
    }

    #[tokio::test]
    async fn startup_removes_stale_temporary_directories_only() -> Result<()> {
        let (root, state, _repo) = fixture().await?;
        let stale = root.path().join(".tmpAbC123");
        let kept = root.path().join("logs");
        std::fs::create_dir_all(stale.join("nested"))?;
        std::fs::create_dir_all(&kept)?;
        std::fs::write(root.path().join(".tmpfile"), "file")?;
        recover(&state).await?;
        assert!(!stale.exists());
        assert!(kept.exists() && root.path().join(".tmpfile").exists());
        Ok(())
    }

    #[tokio::test]
    async fn stored_evaluation_errors_and_manifests_are_bounded() -> Result<()> {
        let (_root, state, repo) = fixture().await?;
        let id = enqueue(&state, &repo.id, "main", &"a".repeat(40))
            .await?
            .unwrap();
        let mut failing = evaluated()?;
        failing.error = Some("é".repeat(40_000));
        store_job_at(&state, &id, failing, None, None, 7).await?;
        let job = job::Entity::find().one(&state.db).await?.unwrap();
        let error = job.error.unwrap();
        assert!(
            error.len() < ERROR_BYTES + 64 && error.ends_with("[cast: evaluation error truncated]")
        );
        let raw = job_eval::Entity::find_by_id(&job.id)
            .one(&state.db)
            .await?
            .unwrap()
            .raw;
        assert_eq!(raw["error"].as_str(), Some(error.as_str()));
        assert_eq!(
            job_runtime::Entity::find_by_id(&job.id)
                .one(&state.db)
                .await?
                .unwrap()
                .ordinal,
            7
        );
        let parent = run::Entity::find_by_id(&id).one(&state.db).await?.unwrap();
        crate::server::manifests::record(
            &state,
            &parent,
            &crate::server::core::repo_config::RepoConfig::default(),
            json!([]),
            None,
        )
        .await?;
        let manifest = crate::server::database::entities::run_manifest::Entity::find()
            .one(&state.db)
            .await?
            .unwrap()
            .content;
        assert_eq!(manifest["job_count"], 1);
        assert_eq!(manifest["jobs_truncated"], false);
        assert!(manifest["jobs"][0].get("evaluation").is_none());
        assert_eq!(
            manifest["jobs"][0]["error_sha256"].as_str().map(str::len),
            Some(64)
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_cleanup_after_handoff_is_logged_and_keeps_the_run() -> Result<()> {
        let (root, state, repo) = fixture().await?;
        let id = enqueue(&state, &repo.id, "main", &"a".repeat(40))
            .await?
            .unwrap();
        run::Entity::update_many()
            .col_expr(run::Column::Status, Expr::value("building"))
            .filter(run::Column::Id.eq(&id))
            .exec(&state.db)
            .await?;
        let parent = run::Entity::find_by_id(&id).one(&state.db).await?.unwrap();
        let path = root.path().join("logs").join("cleanup");
        let capture = state.logs.create("cleanup", path.clone(), 1 << 20).await?;
        crate::server::database::entities::log::ActiveModel {
            id: Set("cleanup".into()),
            path: Set(path.display().to_string()),
            size: Set(0),
            truncated: Set(false),
        }
        .insert(&state.db)
        .await?;
        let failed = Err(anyhow::anyhow!("cgroup is still busy"));
        close_evaluation(&state, &parent, Ok(()), failed, "cleanup", &capture).await?;
        let (_, bytes) = crate::server::core::logstore::read(&path)?;
        let text = String::from_utf8(bytes)?;
        assert!(
            text.contains("cleaning up the evaluation cgroup failed: cgroup is still busy"),
            "{text}"
        );
        let current = run::Entity::find_by_id(&id).one(&state.db).await?.unwrap();
        assert_eq!(
            current.status, "building",
            "the handed-off run keeps building"
        );
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_evaluations_never_take_two_runs_of_one_repository() -> Result<()> {
        let (_root, state, first) = fixture().await?;
        let second = database::add_repo(
            &state.db,
            serde_json::from_value(
                json!({"url":"https://example.org/team/other", "owner":"team", "name":"other"}),
            )?,
            "test",
        )
        .await?;
        let older = enqueue(&state, &first.id, "main", &"a".repeat(40))
            .await?
            .unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
        enqueue(&state, &first.id, "feature", &"b".repeat(40))
            .await?
            .unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
        let other = enqueue(&state, &second.id, "main", &"c".repeat(40))
            .await?
            .unwrap();
        let next = next_evaluation(&state, Vec::new()).await?.unwrap();
        assert_eq!(next.id, older, "the oldest queued run goes first");
        let next = next_evaluation(&state, vec![first.id.clone()])
            .await?
            .unwrap();
        assert_eq!(next.id, other, "a busy repository's next run waits");
        assert!(
            next_evaluation(&state, vec![first.id.clone(), second.id.clone()])
                .await?
                .is_none()
        );

        let adhoc_repo = repo::ActiveModel {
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
        let mut adhoc_ids = Vec::new();
        for idx in 0..2 {
            let id = format!("adhoc-run-{idx}");
            let r = run::ActiveModel {
                id: Set(id.clone()),
                repo_id: Set(adhoc_repo.id.clone()),
                branch: Set(format!("adhoc/{id}")),
                commit: Set("d".repeat(40)),
                tree_hash: Set(Some("d".repeat(40))),
                status: Set("queued".into()),
                priority: Set(10),
                created_at: Set(database::now() + idx),
                started_at: Set(None),
                finished_at: Set(None),
                eval_log_id: Set(None),
                config: Set(json!({})),
                error: Set(None),
                ..Default::default()
            }
            .insert(&state.db)
            .await?;
            assert!(worktree_path(&state, &r).ends_with(&id));
            adhoc_ids.push(id);
        }
        let first_adhoc = next_evaluation_excluding(
            &state,
            vec![
                first.id.clone(),
                second.id.clone(),
                crate::server::api::exec::ADHOC_REPO_ID.into(),
            ],
            Vec::new(),
        )
        .await?
        .unwrap();
        assert_eq!(first_adhoc.id, adhoc_ids[0]);
        let second_adhoc = next_evaluation_excluding(
            &state,
            vec![
                first.id.clone(),
                second.id.clone(),
                crate::server::api::exec::ADHOC_REPO_ID.into(),
            ],
            vec![first_adhoc.id.clone()],
        )
        .await?
        .unwrap();
        assert_eq!(second_adhoc.id, adhoc_ids[1]);
        Ok(())
    }

    #[tokio::test]
    async fn failures_after_job_handoff_leave_the_run_building() -> Result<()> {
        let (_root, state, repo) = fixture().await?;
        let id = enqueue(&state, &repo.id, "main", &"a".repeat(40))
            .await?
            .unwrap();
        store_job(&state, &id, evaluated()?, None, None).await?;
        for (status, run_after, job_after) in [
            ("building", "building", "queued"),
            ("cancelled", "cancelled", "skipped"),
        ] {
            run::Entity::update_many()
                .col_expr(run::Column::Status, Expr::value(status))
                .filter(run::Column::Id.eq(&id))
                .exec(&state.db)
                .await?;
            job::Entity::update_many()
                .col_expr(job::Column::Status, Expr::value("queued"))
                .filter(job::Column::RunId.eq(&id))
                .exec(&state.db)
                .await?;
            fail_run(&state, &id, &"x".repeat(10_000)).await?;
            let current = run::Entity::find_by_id(&id).one(&state.db).await?.unwrap();
            assert_eq!(current.status, run_after);
            assert!(current.error.is_none());
            let job = job::Entity::find().one(&state.db).await?.unwrap();
            assert_eq!(job.status, job_after);
        }
        run::Entity::update_many()
            .col_expr(run::Column::Status, Expr::value("evaluating"))
            .filter(run::Column::Id.eq(&id))
            .exec(&state.db)
            .await?;
        fail_run(&state, &id, &format!("x{}", "é".repeat(5_000))).await?;
        let current = run::Entity::find_by_id(&id).one(&state.db).await?.unwrap();
        assert_eq!(current.status, "failed");
        assert_eq!(
            current.error.unwrap().len(),
            4095,
            "4 KiB, cut on a character boundary"
        );
        Ok(())
    }

    #[tokio::test]
    async fn persists_warnings_and_recovery_requeues_evaluations() -> Result<()> {
        let (root, state, repo) = fixture().await?;
        let id = enqueue(&state, &repo.id, "main", &"a".repeat(40))
            .await?
            .unwrap();
        store_job(&state, &id, evaluated()?, None, None).await?;
        let job = job::Entity::find().one(&state.db).await?.unwrap();
        assert_eq!(job.cache_status, "cached");
        assert_eq!(
            job_eval::Entity::find_by_id(job.id)
                .one(&state.db)
                .await?
                .unwrap()
                .warnings,
            json!(["example warning"])
        );
        run::Entity::update_many()
            .col_expr(run::Column::Status, Expr::value("evaluating"))
            .exec(&state.db)
            .await?;
        let checkout = root
            .path()
            .join("worktrees")
            .join(&repo.id)
            .join("a".repeat(40));
        let roots = root.path().join("gcroots").join(&id);
        tokio::fs::create_dir_all(&checkout).await?;
        tokio::fs::create_dir_all(&roots).await?;
        recover(&state).await?;
        let requeued = run::Entity::find_by_id(&id).one(&state.db).await?.unwrap();
        assert_eq!(requeued.status, "queued");
        assert!(requeued.error.is_none() && requeued.finished_at.is_none());
        assert!(job::Entity::find().all(&state.db).await?.is_empty());
        let events = crate::server::database::entities::feed::Entity::find()
            .all(&state.db)
            .await?;
        assert!(events.iter().any(
            |event| event.kind == "run.created" && event.run_id.as_deref() == Some(id.as_str())
        ));
        assert!(!checkout.exists() && !roots.exists());
        assert!(
            enqueue(&state, &repo.id, "main", &"a".repeat(40))
                .await?
                .is_none()
        );
        Ok(())
    }
}
