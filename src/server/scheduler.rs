use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use crate::server::core::build::BuildSettings;
use anyhow::{Context, Result, ensure};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set,
    TransactionTrait, sea_query::Expr,
};
use serde_json::Value;
use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
};

use crate::server::{
    AppState, builders,
    database::{
        self,
        entities::{job, job_eval, job_reuse, job_runtime, log, repo, run},
    },
    logs::LiveLog,
    reuse, roots, routing,
};

#[derive(Default)]
struct Rotation {
    last: Option<String>,
}

impl Rotation {
    fn next<'a>(
        &mut self,
        runs: &'a [run::Model],
        jobs: &'a [job::Model],
        active_drvs: &HashSet<String>,
    ) -> Option<&'a job::Model> {
        let mut tiers: Vec<i32> = runs.iter().map(|run| run.priority).collect();
        tiers.sort_unstable_by(|a, b| b.cmp(a));
        tiers.dedup();
        for tier in tiers {
            let group: Vec<&run::Model> = runs.iter().filter(|run| run.priority == tier).collect();
            let start = self
                .last
                .as_ref()
                .and_then(|last| group.iter().position(|run| &run.id == last))
                .map_or(0, |index| (index + 1) % group.len().max(1));
            for offset in 0..group.len() {
                let run = group[(start + offset) % group.len()];
                if let Some(job) = jobs
                    .iter()
                    .find(|job| job.run_id == run.id && !active_drvs.contains(&job.drv_path))
                {
                    self.last = Some(run.id.clone());
                    return Some(job);
                }
            }
        }
        None
    }
}

struct Active {
    run: String,
    drv: String,
    cancel: watch::Sender<bool>,
    task: tokio::task::Id,
}

pub async fn recover(state: &AppState) -> Result<()> {
    crate::server::attempts::recover(state).await?;
    for row in job::Entity::find()
        .filter(job::Column::Status.eq("building"))
        .all(&state.db)
        .await?
    {
        if crate::server::publishing::owns_attempt(state, &row).await? {
            continue;
        }
        if let Some(id) = &row.log_id {
            crate::server::logs::recover(state, id).await?;
        }
        if crate::server::ci::interrupt_uncancellable(state, &row).await? {
            continue;
        }
        requeue(state, &row.id, "build interrupted by server restart").await?;
    }
    let metadata: HashSet<_> = job_runtime::Entity::find()
        .all(&state.db)
        .await?
        .into_iter()
        .map(|row| row.id)
        .collect();
    for (ordinal, row) in job::Entity::find()
        .order_by_asc(job::Column::Attr)
        .all(&state.db)
        .await?
        .into_iter()
        .enumerate()
    {
        if !metadata.contains(&row.id) {
            job_runtime::ActiveModel {
                id: Set(row.id),
                ordinal: Set(ordinal as i64),
                cancel_requested: Set(false),
            }
            .insert(&state.db)
            .await?;
        }
    }
    for run in run::Entity::find()
        .filter(run::Column::Status.is_in(["succeeded", "failed", "cancelled"]))
        .all(&state.db)
        .await?
    {
        roots::cleanup_run(state, &run.id).await?;
    }
    Ok(())
}

pub async fn run_loop(state: AppState, mut stopped: watch::Receiver<bool>) {
    let mut tasks = JoinSet::<(String, Result<()>)>::new();
    let mut active = HashMap::<String, Active>::new();
    let mut rotation = Rotation::default();
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    let (interrupt, interrupted) = watch::channel(false);
    loop {
        let sweep = tokio::select! {
            _ = stopped.changed() => break,
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                complete(&state, &mut active, result, false).await;
                false
            }
            _ = state.dispatch.notified() => false,
            _ = tick.tick() => true,
        };
        if let Err(error) = dispatch(
            &state,
            &mut rotation,
            &mut active,
            &mut tasks,
            &interrupted,
            sweep,
        )
        .await
        {
            tracing::error!(%error, "scheduling jobs");
        }
    }
    let grace = tokio::time::sleep(state.config.build.shutdown_grace);
    tokio::pin!(grace);
    while !tasks.is_empty() {
        tokio::select! {
            _ = &mut grace => break,
            Some(result) = tasks.join_next() => complete(&state, &mut active, result, false).await,
        }
    }
    let _ = interrupt.send(true);
    for entry in active.values() {
        let _ = entry.cancel.send(true);
    }
    while let Some(result) = tasks.join_next().await {
        complete(&state, &mut active, result, true).await;
    }
}

async fn requeue(state: &AppState, id: &str, reason: &str) -> Result<()> {
    if crate::server::attempts::interruptions(state, id).await? >= 3 {
        return terminal(
            state,
            id,
            "failed",
            Some(&format!(
                "{reason}; interrupted 3 times, so it is no longer requeued"
            )),
            None,
        )
        .await;
    }
    job::Entity::update_many()
        .col_expr(job::Column::Status, Expr::value("queued"))
        .col_expr(job::Column::StartedAt, Expr::value(Option::<i64>::None))
        .col_expr(job::Column::Builder, Expr::value(Option::<String>::None))
        .col_expr(job::Column::Error, Expr::value(Option::<String>::None))
        .filter(job::Column::Id.eq(id))
        .filter(job::Column::Status.eq("building"))
        .exec(&state.db)
        .await?;
    Ok(())
}

async fn complete(
    state: &AppState,
    active: &mut HashMap<String, Active>,
    result: std::result::Result<(String, Result<()>), tokio::task::JoinError>,
    shutting_down: bool,
) {
    let (id, result) = match result {
        Ok(result) => result,
        Err(error) => {
            let Some(id) = active
                .iter()
                .find_map(|(id, entry)| (entry.task == error.id()).then(|| id.clone()))
            else {
                tracing::error!(%error, "unregistered build worker stopped");
                return;
            };
            (id, Err(anyhow::anyhow!("build worker stopped: {error}")))
        }
    };
    let Some(entry) = active.remove(&id) else {
        return;
    };
    if let Err(error) = result {
        tracing::error!(job = %id, %error, "build task failed");
        let cleanup = async {
            if let Some(job) = job::Entity::find_by_id(&id).one(&state.db).await?
                && let Some(log) = &job.log_id
            {
                crate::server::logs::recover(state, log).await?;
            }
            if shutting_down {
                requeue(state, &id, "build interrupted by server shutdown").await
            } else {
                terminal(state, &id, "failed", Some(&format!("{error:#}")), None).await
            }
        }
        .await;
        if let Err(error) = cleanup {
            tracing::error!(job = %id, %error, "persisting worker failure");
        }
    }
    if let Err(error) = finish_run(state, &entry.run).await {
        tracing::error!(%error, "finishing run");
    }
}

/// Queued builds a run offers per dispatch, lowest ordinal first.
const WINDOW: u64 = 256;

async fn window(state: &AppState, run: &str) -> Result<Vec<job::Model>> {
    use sea_orm::sea_query::{Order, Query};
    let queued = Query::select()
        .column(job::Column::Id)
        .from(job::Entity)
        .and_where(job::Column::RunId.eq(run))
        .and_where(job::Column::Status.eq("queued"))
        .and_where(job::Column::Attr.not_like(format!("{}::%", crate::server::pipeline::jobs::JOB)))
        .to_owned();
    let first = Query::select()
        .column(job_runtime::Column::Id)
        .from(job_runtime::Entity)
        .and_where(job_runtime::Column::Id.in_subquery(queued))
        .order_by(job_runtime::Column::Ordinal, Order::Asc)
        .order_by(job_runtime::Column::Id, Order::Asc)
        .limit(WINDOW)
        .to_owned();
    Ok(job::Entity::find()
        .filter(job::Column::Id.in_subquery(first))
        .all(&state.db)
        .await?)
}

async fn dispatch(
    state: &AppState,
    rotation: &mut Rotation,
    active: &mut HashMap<String, Active>,
    tasks: &mut JoinSet<(String, Result<()>)>,
    interrupted: &watch::Receiver<bool>,
    sweep: bool,
) -> Result<()> {
    if !active.is_empty() {
        let parents: HashMap<String, run::Model> = run::Entity::find()
            .filter(run::Column::Id.is_in(active.values().map(|entry| entry.run.clone())))
            .all(&state.db)
            .await?
            .into_iter()
            .map(|run| (run.id.clone(), run))
            .collect();
        let requested: HashSet<String> = job_runtime::Entity::find()
            .filter(job_runtime::Column::Id.is_in(active.keys().cloned()))
            .filter(job_runtime::Column::CancelRequested.eq(true))
            .all(&state.db)
            .await?
            .into_iter()
            .map(|runtime| runtime.id)
            .collect();
        for (id, entry) in active.iter() {
            let parent = parents.get(&entry.run);
            if parent
                .is_none_or(|run| run.status == "cancelled" && state.config.build.cancel_running)
                || requested.contains(id)
            {
                let _ = entry.cancel.send(true);
            }
        }
    }
    let runs = run::Entity::find()
        .filter(run::Column::Status.eq("building"))
        .order_by_desc(run::Column::Priority)
        .order_by_asc(run::Column::CreatedAt)
        .order_by_asc(run::Column::Id)
        .all(&state.db)
        .await?;
    if sweep {
        let unfinished: HashSet<String> = job::Entity::find()
            .select_only()
            .column(job::Column::RunId)
            .filter(job::Column::RunId.is_in(runs.iter().map(|run| run.id.clone())))
            .filter(job::Column::Status.is_in(["queued", "building", "interrupted"]))
            .distinct()
            .into_tuple::<String>()
            .all(&state.db)
            .await?
            .into_iter()
            .collect();
        for run in runs.iter().filter(|run| !unfinished.contains(&run.id)) {
            finish_run(state, &run.id).await?;
        }
    }
    if active.len() >= state.config.build.max_concurrent {
        return Ok(());
    }
    let mut jobs = Vec::new();
    for run in &runs {
        jobs.extend(window(state, &run.id).await?);
    }
    let order: HashMap<_, _> = job_runtime::Entity::find()
        .filter(job_runtime::Column::Id.is_in(jobs.iter().map(|job| job.id.clone())))
        .all(&state.db)
        .await?
        .into_iter()
        .map(|row| (row.id, row.ordinal))
        .collect();
    jobs.sort_by_key(|job| (order.get(&job.id).copied().unwrap_or(0), job.id.clone()));
    let repo_limits: HashMap<String, usize> = repo::Entity::find()
        .filter(repo::Column::Id.is_in(runs.iter().map(|run| run.repo_id.clone())))
        .all(&state.db)
        .await?
        .into_iter()
        .filter_map(|row| {
            row.max_concurrent_jobs
                .and_then(|limit| usize::try_from(limit).ok())
                .map(|limit| (row.id, limit))
        })
        .collect();
    let run_repos: HashMap<String, String> = runs
        .iter()
        .map(|run| (run.id.clone(), run.repo_id.clone()))
        .collect();
    let mut repo_active: HashMap<String, usize> = HashMap::new();
    for entry in active.values() {
        if let Some(repo_id) = run_repos.get(&entry.run) {
            *repo_active.entry(repo_id.clone()).or_default() += 1;
        }
    }
    while active.len() < state.config.build.max_concurrent {
        let drvs = active.values().map(|entry| entry.drv.clone()).collect();
        let eligible_jobs: Vec<job::Model> = jobs
            .iter()
            .filter(|job| {
                let Some(repo_id) = run_repos.get(&job.run_id) else {
                    return true;
                };
                repo_limits
                    .get(repo_id)
                    .is_none_or(|limit| repo_active.get(repo_id).copied().unwrap_or(0) < *limit)
            })
            .cloned()
            .collect();
        let Some(next) = rotation.next(&runs, &eligible_jobs, &drvs).cloned() else {
            break;
        };
        jobs.retain(|job| job.id != next.id);
        if !claim(state, &next).await? {
            continue;
        }
        if let Some(repo_id) = run_repos.get(&next.run_id) {
            *repo_active.entry(repo_id.clone()).or_default() += 1;
        }
        if let Err(error) = crate::server::feed::append_recipe_started(state, &next).await {
            tracing::warn!(%error, "recording a started recipe");
        }
        let (cancel, cancelled) = watch::channel(false);
        let id = next.id.clone();
        let parent = next.run_id.clone();
        let drv = next.drv_path.clone();
        let state = state.clone();
        let shutdown = interrupted.clone();
        let task = tasks.spawn(async move {
            let result = execute(&state, &next, cancelled, shutdown).await;
            (next.id, result)
        });
        active.insert(
            id,
            Active {
                run: parent,
                drv,
                cancel,
                task: task.id(),
            },
        );
    }
    Ok(())
}

async fn claim(state: &AppState, job: &job::Model) -> Result<bool> {
    let tx = state.db.begin().await?;
    if run::Entity::find_by_id(&job.run_id)
        .one(&tx)
        .await?
        .is_none_or(|run| run.status != "building")
    {
        return Ok(false);
    }
    let result = job::Entity::update_many()
        .col_expr(job::Column::Status, Expr::value("building"))
        .col_expr(job::Column::StartedAt, Expr::value(database::now()))
        .filter(job::Column::Id.eq(&job.id))
        .filter(job::Column::Status.eq("queued"))
        .exec(&tx)
        .await?;
    tx.commit().await?;
    Ok(result.rows_affected == 1)
}

pub fn output_paths(outputs: &Value) -> Vec<String> {
    if let Some(map) = outputs.as_object() {
        map.values()
            .filter_map(|path| path.as_str().map(str::to_owned))
            .collect()
    } else {
        outputs
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|path| path.as_str().map(str::to_owned))
            .collect()
    }
}

enum Outcome {
    Built(
        Vec<String>,
        std::collections::BTreeMap<String, String>,
        bool,
        bool,
    ),
    ReusedFailure(Box<job_reuse::Model>),
}

async fn execute(
    state: &AppState,
    job: &job::Model,
    mut cancelled: watch::Receiver<bool>,
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let parent = run::Entity::find_by_id(&job.run_id)
        .one(&state.db)
        .await?
        .context("run removed")?;
    let id = uuid::Uuid::new_v4().to_string();
    let path = state.config.state.path.join("logs").join(&id);
    let capture = state
        .logs
        .create(&id, path.clone(), state.config.log_cap_bytes()?.try_into()?)
        .await?;
    log::ActiveModel {
        id: Set(id.clone()),
        path: Set(path.to_string_lossy().into_owned()),
        size: Set(0),
        truncated: Set(false),
    }
    .insert(&state.db)
    .await?;
    job::Entity::update_many()
        .col_expr(job::Column::LogId, Expr::value(id.clone()))
        .filter(job::Column::Id.eq(&job.id))
        .exec(&state.db)
        .await?;
    let result = async {
        ensure!(!*cancelled.borrow(), "build cancelled");
        let reuse = match reuse::lookup(state, &parent, job).await? {
            reuse::Candidate::None => false,
            reuse::Candidate::Success => true,
            reuse::Candidate::Failure(source) => {
                reuse::replay_log(state, &source, &capture).await?;
                return Ok(Outcome::ReusedFailure(source));
            }
        };
        let mut cached = job.cache_status != "notBuilt" || reuse;
        let out_link = roots::temporary(state, &job.run_id, &job.id)?;
        tokio::fs::create_dir_all(out_link.parent().unwrap()).await?;
        let mut avoid = None;
        for attempt in 1..=2 {
            ensure!(!*cancelled.borrow(), "build cancelled");
            job::Entity::update_many().col_expr(job::Column::Attempts, Expr::value(attempt)).filter(job::Column::Id.eq(&job.id)).exec(&state.db).await?;
            let attempt_id = crate::server::attempts::begin(state, &job.id, &id, attempt, cached).await?;
            let started = tokio::time::Instant::now();
            let result = async {
                let Prepared { directory: _directory, mut settings, allowed, builder, note } = prepare_build(state, job, cached, out_link.clone(), cancelled.clone(), &attempt_id, avoid.as_deref()).await?;
                avoid = builder;
                if let Some(note) = note {
                    capture.append(format!("[cast: {note}]\n").into_bytes()).await?;
                }
                settings.timeout = settings.timeout.checked_sub(started.elapsed()).context("build timed out during preparation")?;
                attempt_build(job, &settings, cached, &capture, cancelled.clone(), crate::server::attempts::Recorder::new(state, &attempt_id, &allowed)).await
            }.await;
            if result.is_err() && *shutdown.borrow() {
                crate::server::attempts::interrupt(state, &attempt_id).await?;
            } else {
                crate::server::attempts::finish(state, &attempt_id, &result).await?;
            }
            if let Ok(result) = &result
                && result.status.success()
                && parent.repo_id != crate::server::api::exec::ADHOC_REPO_ID
            {
                roots::promote(state, &parent, job, &result.outputs).await?;
            }
            let retryable = match &result {
                Ok(result) => result.retryable(),
                Err(error) => crate::server::workers::profile_retryable(error),
            };
            // A cached output that cannot be downloaded is built on a builder instead.
            let downloaded = matches!(&result, Ok(result) if result.status.success());
            if attempt == 1 && cached && !downloaded && !*cancelled.borrow() {
                capture.append(b"\n[cast: the cached output could not be downloaded; building it on a builder]\n".to_vec()).await?;
                cached = false;
                continue;
            }
            if attempt == 1 && retryable {
                capture.append(b"\n[cast: infrastructure error; retrying once]\n".to_vec()).await?;
                tokio::select! { _ = cancelled.changed() => anyhow::bail!("build cancelled before retry"), _ = tokio::time::sleep(Duration::from_secs(1)) => {} }
            } else {
                let result = result?;
                ensure!(result.status.success(), "nix build exited with {}: {}", result.status, result.diagnostic);
                return Ok(Outcome::Built(result.outputs, result.named_outputs, cached, reuse));
            }
        }
        unreachable!()
    }.await;
    if let Err(error) = &result {
        let error = format!("{error:#}");
        let _ = capture
            .append(format!("\n[cast: {error}]\n").into_bytes())
            .await;
    }
    if let Err(error) = crate::server::logs::finish(state, &id, &capture).await {
        tracing::error!(job = %job.id, %error, "closing build log");
    }
    match result {
        Ok(Outcome::Built(outputs, named_outputs, cached, reuse)) => {
            if reuse {
                job::Entity::update_many()
                    .col_expr(job::Column::CacheStatus, Expr::value("local"))
                    .filter(job::Column::Id.eq(&job.id))
                    .exec(&state.db)
                    .await?;
            }
            if state.mldsa65_signer.is_some()
                && let Err(err) = crate::server::provenance::record_job_provenance(
                    state,
                    &parent,
                    job,
                    &named_outputs,
                    None,
                )
                .await
            {
                tracing::warn!(job = %job.id, %err, "recording SLSA provenance failed");
            }
            if crate::server::publishing::enqueue(state, &parent, job, &id, named_outputs, cached)
                .await?
            {
                return Ok(());
            }
            terminal(
                state,
                &job.id,
                if cached { "cached" } else { "succeeded" },
                None,
                Some(outputs),
            )
            .await?;
        }
        Ok(Outcome::ReusedFailure(source)) => {
            let cancelled = *cancelled.borrow();
            reuse::finish_failure(state, *source, &id, cancelled).await?;
        }
        Err(_) if *shutdown.borrow() => {
            requeue(state, &job.id, "build interrupted by server shutdown").await?
        }
        Err(error) => {
            terminal(
                state,
                &job.id,
                if *cancelled.borrow() {
                    "skipped"
                } else {
                    "failed"
                },
                Some(&format!("{error:#}")),
                None,
            )
            .await?
        }
    }
    Ok(())
}

struct Prepared {
    directory: tempfile::TempDir,
    settings: BuildSettings,
    allowed: std::collections::BTreeSet<String>,
    builder: Option<String>,
    note: Option<String>,
}

/// Picks the builder of a job: the best ranked one whose worker profile checks out.
async fn choose_builder(
    state: &AppState,
    job: &job::Model,
    cancelled: &watch::Receiver<bool>,
    avoid: Option<&str>,
) -> Result<crate::server::workers::VerifiedBuilder> {
    let required_builder =
        crate::server::database::entities::adhoc_run::Entity::find_by_id(&job.run_id)
            .one(&state.db)
            .await?
            .and_then(|row| crate::server::api::exec::parse_adhoc_payload(&row.targets_json).ok())
            .and_then(|payload| payload.builder);
    let requirements = job_eval::Entity::find_by_id(&job.id)
        .one(&state.db)
        .await?
        .map(|row| serde_json::from_value::<crate::server::core::eval::EvalJob>(row.raw))
        .transpose()?
        .map(|job| job.extra_value.required_system_features)
        .unwrap_or_default();
    let mut candidates = crate::server::workers::bindings(state).await?;
    candidates.retain(|binding| {
        binding.machine.systems.contains(&job.system)
            && requirements.is_subset(&binding.machine.features)
    });
    if let Some(ref pinned) = required_builder {
        candidates.retain(|binding| binding.machine.name == *pinned);
    } else if candidates
        .iter()
        .any(|binding| Some(binding.machine.name.as_str()) != avoid)
    {
        candidates.retain(|binding| Some(binding.machine.name.as_str()) != avoid);
    }
    let mut failure = None;
    loop {
        let guard = state.builders_lock.lock().await;
        let ranked = if required_builder.is_some() {
            candidates.clone()
        } else {
            routing::rank(state, &job.system, &job.id, candidates.clone()).await?
        };
        let Some(binding) = ranked.into_iter().next() else {
            break;
        };
        let name = binding.machine.name.clone();
        job::Entity::update_many()
            .col_expr(job::Column::Builder, Expr::value(name.clone()))
            .filter(job::Column::Id.eq(&job.id))
            .exec(&state.db)
            .await?;
        drop(guard);
        let checked = crate::server::workers::verify_profile(state, &binding, cancelled.clone())
            .await
            .with_context(|| format!("checking enrolled worker {name}"));
        match checked {
            Ok(()) => return Ok(binding),
            Err(error) if *cancelled.borrow() => return Err(error),
            Err(error) => {
                tracing::warn!(job = %job.id, builder = %name, error = format!("{error:#}"), "skipping a builder");
                failure.get_or_insert(error);
                candidates.retain(|candidate| candidate.machine.name != name);
            }
        }
    }
    Err(failure.unwrap_or_else(|| anyhow::anyhow!("no enabled, execution-verified builder for {} with required features {:?}; register and probe a worker", job.system, requirements)))
}

async fn prepare_build(
    state: &AppState,
    job: &job::Model,
    cached: bool,
    out_link: std::path::PathBuf,
    cancelled: watch::Receiver<bool>,
    attempt: &str,
    avoid: Option<&str>,
) -> Result<Prepared> {
    let expected = if cached {
        None
    } else {
        Some(choose_builder(state, job, &cancelled, avoid).await?)
    };
    let _guard = state.builders_lock.lock().await;
    ensure!(!*cancelled.borrow(), "build cancelled before dispatch");
    let directory = tempfile::tempdir_in(&state.config.state.path)?;
    let machines = directory.path().join("machines");
    let mut text = String::new();
    let mut allowed = std::collections::BTreeSet::new();
    let mut dispatch = crate::server::attempts::evidence(&[], None)?;
    let mut builder = None;
    let mut note = None;
    if let Some(expected) = expected {
        let bindings = crate::server::workers::bindings(state).await?;
        let name = bindings
            .iter()
            .find(|binding| {
                binding.machine.name == expected.machine.name
                    && binding.profile == expected.profile
                    && binding.machine.systems.contains(&job.system)
                    && crate::server::workers::fingerprint(&binding.machine, &job.system).ok()
                        == crate::server::workers::fingerprint(&expected.machine, &job.system).ok()
            })
            .context("worker enrollment changed during profile check; dispatch refused")?
            .machine
            .name
            .clone();
        let routes = routing::load(&state.db).await?;
        if let Some(first) = routes.get(&job.system).and_then(|choices| choices.first())
            && first.name != name
        {
            note = Some(format!(
                "building on fallback builder {name}; first choice {} was passed over",
                first.name
            ));
        }
        let bindings = routing::narrow(
            &routes,
            &routing::unreachable(&state.db).await?,
            bindings,
            Some((&job.system, &name)),
        );
        let key = builders::prepare_key(state)
            .await?
            .context("builder SSH key is not configured")?;
        for binding in &bindings {
            if let Some(line) = binding
                .machine
                .machine_line_for(&key, Some(&binding.profile.program(false)?))?
            {
                allowed.insert(line.split_whitespace().next().unwrap().to_owned());
                text.push_str(&line);
            }
        }
        dispatch = crate::server::attempts::evidence(&bindings, Some(&name))?;
        job::Entity::update_many()
            .col_expr(job::Column::Builder, Expr::value(name.clone()))
            .filter(job::Column::Id.eq(&job.id))
            .exec(&state.db)
            .await?;
        builder = Some(name);
    }
    builders::atomic_write(&machines, text.as_bytes()).await?;
    crate::server::attempts::prepared(state, attempt, dispatch).await?;
    let build_timeout = match run::Entity::find_by_id(&job.run_id).one(&state.db).await? {
        Some(parent) => repo::Entity::find_by_id(&parent.repo_id)
            .one(&state.db)
            .await?
            .and_then(|row| row.build_timeout_secs)
            .and_then(|secs| u64::try_from(secs).ok())
            .map(Duration::from_secs)
            .unwrap_or(state.config.build.timeout),
        None => state.config.build.timeout,
    };
    Ok(Prepared {
        directory,
        settings: BuildSettings {
            machines,
            out_link: Some(out_link),
            timeout: build_timeout,
            max_silent_time: state.config.build.max_silent_time,
            extra_substituters: state.config.build.extra_substituters.clone(),
        },
        allowed,
        builder,
        note,
    })
}

async fn attempt_build(
    job: &job::Model,
    settings: &BuildSettings,
    cached: bool,
    log: &Arc<LiveLog>,
    cancelled: watch::Receiver<bool>,
    mut recorder: crate::server::attempts::Recorder<'_>,
) -> Result<crate::server::core::build::BuildResult> {
    let command = crate::server::core::build::command(&job.drv_path, settings, cached)?;
    let (sender, mut receiver) = mpsc::channel(4);
    let (observations, mut observed) = mpsc::channel(4);
    let build = crate::server::core::build::run_observed(
        command,
        settings,
        sender,
        cancelled,
        observations,
    );
    tokio::pin!(build);
    let mut done = None;
    let mut logs_open = true;
    let mut observations_open = true;
    let mut flush = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            result = &mut build, if done.is_none() => { done = Some(result); }
            bytes = receiver.recv(), if logs_open => match bytes { Some(bytes) => log.append(bytes).await?, None => logs_open = false },
            observation = observed.recv(), if observations_open => match observation { Some(event) => recorder.record(event).await?, None => observations_open = false },
            _ = flush.tick() => log.flush().await?,
        }
        if !logs_open
            && !observations_open
            && let Some(result) = done.take()
        {
            return result;
        }
    }
}

async fn terminal(
    state: &AppState,
    id: &str,
    status: &str,
    error: Option<&str>,
    outputs: Option<Vec<String>>,
) -> Result<()> {
    let mut update = job::Entity::update_many()
        .col_expr(job::Column::Status, Expr::value(status))
        .col_expr(job::Column::Error, Expr::value(error))
        .col_expr(job::Column::FinishedAt, Expr::value(database::now()));
    if let Some(outputs) = outputs {
        update = update.col_expr(
            job::Column::Outputs,
            Expr::value(serde_json::to_value(outputs)?),
        );
    }
    let updated = update
        .filter(job::Column::Id.eq(id))
        .filter(job::Column::Status.eq("building"))
        .exec(&state.db)
        .await?;
    if updated.rows_affected == 1
        && status == "failed"
        && let Ok(Some(job_row)) = job::Entity::find_by_id(id).one(&state.db).await
        && let Ok(Some(run_row)) = run::Entity::find_by_id(&job_row.run_id)
            .one(&state.db)
            .await
        && run_row.repo_id != crate::server::api::exec::ADHOC_REPO_ID
        && let Ok(Some(repository)) = repo::Entity::find_by_id(&run_row.repo_id)
            .one(&state.db)
            .await
    {
        crate::server::webhooks::dispatch(
            state,
            "job.failed",
            Some((repository.owner.clone(), repository.name.clone())),
            serde_json::json!({
                "job_id": job_row.id,
                "run_id": run_row.id,
                "repo": format!("{}/{}", repository.owner, repository.name),
                "attr": job_row.attr,
                "system": job_row.system,
                "builder": job_row.builder,
                "error": error,
            }),
        );
    }
    Ok(())
}

pub async fn finish_run(state: &AppState, id: &str) -> Result<()> {
    let _guard = state.run_control.lock().await;
    let Some(parent) = run::Entity::find_by_id(id).one(&state.db).await? else {
        return roots::cleanup_run(state, id).await;
    };
    if !matches!(parent.status.as_str(), "building" | "cancelled") {
        return Ok(());
    }
    let jobs = job::Entity::find()
        .filter(job::Column::RunId.eq(id))
        .all(&state.db)
        .await?;
    if jobs
        .iter()
        .any(|job| matches!(job.status.as_str(), "queued" | "building" | "interrupted"))
    {
        return crate::server::feed::append_finished(state, id).await;
    }
    if parent.status == "building" {
        let explicit_empty = parent
            .config
            .get("recipes")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty);
        let optional: std::collections::HashSet<String> =
            crate::server::core::repo_config::RepoConfig::from_snapshot(parent.config.clone())
                .ok()
                .and_then(|config| config.jobs)
                .unwrap_or_default()
                .into_iter()
                .filter(|spec| spec.optional)
                .flat_map(|spec| {
                    [
                        format!("{}::{}", crate::server::pipeline::jobs::JOB, spec.name),
                        format!("{}::{}", crate::server::pipeline::jobs::ENV, spec.name),
                    ]
                })
                .collect();
        let status = if (!jobs.is_empty() || explicit_empty)
            && jobs.iter().all(|job| {
                matches!(job.status.as_str(), "succeeded" | "cached" | "unneeded")
                    || optional.contains(&job.attr)
            }) {
            "succeeded"
        } else {
            "failed"
        };
        let tx = state.db.begin().await?;
        let updated_run = run::Entity::update_many()
            .col_expr(run::Column::Status, Expr::value(status))
            .col_expr(run::Column::FinishedAt, Expr::value(database::now()))
            .filter(run::Column::Id.eq(id))
            .filter(run::Column::Status.eq("building"))
            .exec(&tx)
            .await?;
        crate::server::feed::record_run(&tx, id).await?;
        tx.commit().await?;
        state.feed.notify();
        if updated_run.rows_affected == 1
            && parent.repo_id != crate::server::api::exec::ADHOC_REPO_ID
            && let Ok(Some(repository)) = repo::Entity::find_by_id(&parent.repo_id)
                .one(&state.db)
                .await
        {
            let event = if status == "succeeded" {
                "run.succeeded"
            } else {
                "run.failed"
            };
            crate::server::webhooks::dispatch(
                state,
                event,
                Some((repository.owner.clone(), repository.name.clone())),
                serde_json::json!({
                    "run_id": parent.id,
                    "repo": format!("{}/{}", repository.owner, repository.name),
                    "branch": parent.branch,
                    "commit": parent.commit,
                    "status": status,
                }),
            );
        }
    }
    if let Ok(mut secrets) = state.ephemeral_secrets.lock() {
        secrets.remove(id);
    }
    roots::cleanup_run(state, id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dispatch_loads_a_bounded_window_of_the_lowest_ordinals() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut config = crate::server::config::Config::default();
        config.state.path = directory.path().join("state");
        config.build.gc_roots = directory.path().join("roots");
        config.database.url = "sqlite::memory:".into();
        if let Ok(base) = std::env::var("CAST_TEST_FORGE_POSTGRES") {
            use sea_orm::{ConnectionTrait, Database, Statement};
            let admin = Database::connect(&base).await?;
            let schema = format!("window_test_{}", uuid::Uuid::new_v4().simple());
            admin
                .execute(Statement::from_string(
                    admin.get_database_backend(),
                    format!("CREATE SCHEMA {schema}"),
                ))
                .await?;
            let mut url = url::Url::parse(&base)?;
            url.query_pairs_mut()
                .append_pair("options", &format!("-c search_path={schema}"));
            config.database.url = url.into();
        }
        let state = AppState::new(config).await?;
        let repo = database::add_repo(&state.db, serde_json::from_value(serde_json::json!({"url":"https://example.org/team/project", "owner":"team", "name":"project"}))?, "test").await?;
        let parent = crate::server::pipeline::enqueue(&state, &repo.id, "main", &"a".repeat(40))
            .await?
            .unwrap();
        for index in 0..300i64 {
            let id = format!("build-{index:03}");
            let attr = if index == 0 {
                "@job::deploy".to_owned()
            } else {
                format!("checks::x86_64-linux.{index}")
            };
            job::ActiveModel {
                id: Set(id.clone()),
                run_id: Set(parent.clone()),
                attr: Set(attr),
                system: Set("x86_64-linux".into()),
                drv_path: Set(String::new()),
                outputs: Set(Value::Null),
                cache_status: Set("notBuilt".into()),
                status: Set(if index == 1 { "succeeded" } else { "queued" }.into()),
                builder: Set(None),
                started_at: Set(None),
                finished_at: Set(None),
                log_id: Set(None),
                error: Set(None),
                attempts: Set(0),
            }
            .insert(&state.db)
            .await?;
            job_runtime::ActiveModel {
                id: Set(id),
                ordinal: Set(1000 - index),
                cancel_requested: Set(false),
            }
            .insert(&state.db)
            .await?;
        }
        let loaded = window(&state, &parent).await?;
        assert_eq!(loaded.len(), WINDOW as usize);
        let mut ids: Vec<_> = loaded.iter().map(|job| job.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(
            ids.first(),
            Some(&"build-044"),
            "the highest indexes have the lowest ordinals"
        );
        assert_eq!(ids.last(), Some(&"build-299"));
        assert!(
            loaded
                .iter()
                .all(|job| job.status == "queued" && !job.attr.starts_with("@job::"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_crash_interrupts_started_uncancellable_jobs_and_requeues_the_rest() -> Result<()> {
        use crate::server::core::jobs::JobSpec;
        let directory = tempfile::tempdir()?;
        let mut config = crate::server::config::Config::default();
        config.state.path = directory.path().join("state");
        config.build.gc_roots = directory.path().join("roots");
        config.database.url = "sqlite::memory:".into();
        let state = AppState::new(config).await?;
        let repo = database::add_repo(&state.db, serde_json::from_value(serde_json::json!({"url":"https://example.org/team/project", "owner":"team", "name":"project"}))?, "test").await?;
        let parent = crate::server::pipeline::enqueue(&state, &repo.id, "main", &"a".repeat(40))
            .await?
            .unwrap();
        let spec = |fields: Value| JobSpec::from_lua(&Value::Null, &fields, "x86_64-linux");
        let plan = crate::server::core::repo_config::RepoConfig {
            jobs: Some(vec![
                spec(serde_json::json!({"name": "deploy", "run": "true", "cancel": false}))?,
                spec(serde_json::json!({"name": "test", "run": "true"}))?,
            ]),
            ..Default::default()
        };
        run::Entity::update_many()
            .col_expr(run::Column::Status, Expr::value("building"))
            .col_expr(run::Column::Config, Expr::value(plan.snapshot()?))
            .exec(&state.db)
            .await?;
        for name in ["deploy", "test"] {
            job::ActiveModel {
                id: Set(name.into()),
                run_id: Set(parent.clone()),
                attr: Set(format!("@job::{name}")),
                system: Set("x86_64-linux".into()),
                drv_path: Set(String::new()),
                outputs: Set(Value::Null),
                cache_status: Set("notBuilt".into()),
                status: Set("building".into()),
                builder: Set(Some("worker".into())),
                started_at: Set(Some(database::now())),
                finished_at: Set(None),
                log_id: Set(None),
                error: Set(None),
                attempts: Set(0),
            }
            .insert(&state.db)
            .await?;
        }
        recover(&state).await?;
        let status = |id: &'static str| {
            let db = state.db.clone();
            async move {
                job::Entity::find_by_id(id)
                    .one(&db)
                    .await
                    .map(|row| row.unwrap())
            }
        };
        let deploy = status("deploy").await?;
        assert_eq!(deploy.status, "interrupted");
        assert!(deploy.error.unwrap().contains("check its effects"));
        assert_eq!(status("test").await?.status, "queued");
        let run = run::Entity::find_by_id(&parent)
            .one(&state.db)
            .await?
            .unwrap();
        assert_eq!(run.status, "building");
        Ok(())
    }

    #[tokio::test]
    async fn interrupted_builds_requeue_until_the_crash_loop_guard() -> Result<()> {
        use crate::server::database::entities::build_attempt;
        let directory = tempfile::tempdir()?;
        let mut config = crate::server::config::Config::default();
        config.state.path = directory.path().join("state");
        config.build.gc_roots = directory.path().join("roots");
        config.database.url = "sqlite::memory:".into();
        let state = AppState::new(config).await?;
        let repo = database::add_repo(&state.db, serde_json::from_value(serde_json::json!({"url":"https://example.org/team/project", "owner":"team", "name":"project"}))?, "test").await?;
        let parent = crate::server::pipeline::enqueue(&state, &repo.id, "main", &"a".repeat(40))
            .await?
            .unwrap();
        run::Entity::update_many()
            .col_expr(run::Column::Status, Expr::value("building"))
            .exec(&state.db)
            .await?;
        job::ActiveModel {
            id: Set("job".into()),
            run_id: Set(parent.clone()),
            attr: Set("job".into()),
            system: Set("x86_64-linux".into()),
            drv_path: Set(format!("/nix/store/{}-job.drv", "0".repeat(32))),
            outputs: Set(Value::Null),
            cache_status: Set("notBuilt".into()),
            status: Set("building".into()),
            builder: Set(Some("worker".into())),
            started_at: Set(Some(database::now())),
            finished_at: Set(None),
            log_id: Set(None),
            error: Set(None),
            attempts: Set(1),
        }
        .insert(&state.db)
        .await?;
        for round in 1..=3 {
            build_attempt::ActiveModel {
                id: Set(format!("attempt-{round}")),
                job_id: Set("job".into()),
                log_id: Set("log".into()),
                ordinal: Set(round),
                mode: Set("build".into()),
                status: Set("running".into()),
                started_at: Set(database::now()),
                finished_at: Set(None),
                dispatch: Set(Value::Null),
                observations_complete: Set(false),
                error: Set(None),
            }
            .insert(&state.db)
            .await?;
            recover(&state).await?;
            let job = job::Entity::find_by_id("job")
                .one(&state.db)
                .await?
                .unwrap();
            if round < 3 {
                assert_eq!(job.status, "queued", "round {round}");
                assert!(job.builder.is_none() && job.started_at.is_none());
                job::Entity::update_many()
                    .col_expr(job::Column::Status, Expr::value("building"))
                    .exec(&state.db)
                    .await?;
            } else {
                assert_eq!(job.status, "failed");
                assert!(job.error.unwrap().contains("interrupted 3 times"));
            }
        }
        let run = run::Entity::find_by_id(&parent)
            .one(&state.db)
            .await?
            .unwrap();
        assert_eq!(run.status, "building");
        Ok(())
    }

    #[tokio::test]
    async fn panicked_workers_release_slots_close_logs_and_do_not_lose_other_completions()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut config = crate::server::config::Config::default();
        config.state.path = directory.path().join("state");
        config.build.gc_roots = directory.path().join("roots");
        config.database.url = "sqlite::memory:".into();
        let state = AppState::new(config).await?;
        let repo = database::add_repo(&state.db, serde_json::from_value(serde_json::json!({"url":"https://example.org/team/project", "owner":"team", "name":"project"}))?, "test").await?;
        let parent = crate::server::pipeline::enqueue(&state, &repo.id, "main", &"a".repeat(40))
            .await?
            .unwrap();
        run::Entity::update_many()
            .col_expr(run::Column::Status, Expr::value("building"))
            .filter(run::Column::Id.eq(&parent))
            .exec(&state.db)
            .await?;
        let path = directory.path().join("state/logs/panic");
        let live = state.logs.create("panic", path.clone(), 1024).await?;
        live.append(b"before panic".to_vec()).await?;
        log::ActiveModel {
            id: Set("panic".into()),
            path: Set(path.to_string_lossy().into_owned()),
            size: Set(0),
            truncated: Set(false),
        }
        .insert(&state.db)
        .await?;
        let (_, mut subscriber) = live.subscribe().await?;
        let mut tasks = JoinSet::new();
        let mut active = HashMap::new();
        for id in ["panic", "other"] {
            job::ActiveModel {
                id: Set(id.into()),
                run_id: Set(parent.clone()),
                attr: Set(id.into()),
                system: Set("x86_64-linux".into()),
                drv_path: Set(format!("/nix/store/{}-{id}.drv", "0".repeat(32))),
                outputs: Set(Value::Null),
                cache_status: Set("notBuilt".into()),
                status: Set("building".into()),
                builder: Set(None),
                started_at: Set(Some(database::now())),
                finished_at: Set(None),
                log_id: Set((id == "panic").then(|| "panic".into())),
                error: Set(None),
                attempts: Set(1),
            }
            .insert(&state.db)
            .await?;
            let task = if id == "panic" {
                tasks.spawn(async { panic!("fixture worker panic") })
            } else {
                tasks.spawn(async { ("other".into(), Err(anyhow::anyhow!("controlled failure"))) })
            };
            let (cancel, _) = watch::channel(false);
            active.insert(
                id.into(),
                Active {
                    run: parent.clone(),
                    drv: id.into(),
                    cancel,
                    task: task.id(),
                },
            );
        }
        while let Some(result) = tasks.join_next().await {
            complete(&state, &mut active, result, false).await;
        }
        assert!(active.is_empty());
        for id in ["panic", "other"] {
            let job = job::Entity::find_by_id(id).one(&state.db).await?.unwrap();
            assert_eq!(job.status, "failed");
            assert!(job.error.unwrap().contains(if id == "panic" {
                "fixture worker panic"
            } else {
                "controlled failure"
            }));
        }
        assert!(matches!(
            subscriber.recv().await?,
            crate::server::logs::Event::Closed
        ));
        assert!(state.logs.snapshot("panic", &path).await?.metadata.closed);
        assert_eq!(
            run::Entity::find_by_id(parent)
                .one(&state.db)
                .await?
                .unwrap()
                .status,
            "failed"
        );
        Ok(())
    }

    #[test]
    fn rotates_runs_without_reordering_jobs_or_duplicating_active_derivations() {
        fn run_with_priority(id: &str, priority: i32) -> run::Model {
            run::Model {
                id: id.into(),
                repo_id: "r".into(),
                branch: "main".into(),
                commit: "a".repeat(40),
                tree_hash: None,
                status: "building".into(),
                priority,
                created_at: 0,
                started_at: None,
                finished_at: None,
                eval_log_id: None,
                config: Value::Null,
                error: None,
                parent_run_id: None,
                run_number: None,
                attempt: 1,
                pr_number: None,
            }
        }
        fn run(id: &str) -> run::Model {
            run_with_priority(id, 0)
        }
        fn job(run: &str, id: &str) -> job::Model {
            job::Model {
                id: id.into(),
                run_id: run.into(),
                attr: id.into(),
                system: "x86_64-linux".into(),
                drv_path: id.into(),
                outputs: Value::Null,
                cache_status: "notBuilt".into(),
                status: "queued".into(),
                builder: None,
                started_at: None,
                finished_at: None,
                log_id: None,
                error: None,
                attempts: 0,
            }
        }
        let runs = vec![run("a"), run("b")];
        let mut jobs = vec![
            job("a", "a1"),
            job("a", "a2"),
            job("b", "b1"),
            job("b", "b2"),
        ];
        let mut rotation = Rotation::default();
        let mut order = Vec::new();
        while let Some(next) = rotation.next(&runs, &jobs, &HashSet::new()) {
            let id = next.id.clone();
            jobs.retain(|job| job.id != id);
            order.push(id);
        }
        assert_eq!(order, ["a1", "b1", "a2", "b2"]);
        assert!(
            rotation
                .next(
                    &runs,
                    &[job("a", "blocked")],
                    &HashSet::from(["blocked".into()])
                )
                .is_none()
        );
        // A job already building elsewhere does not hold back the rest of its run.
        assert_eq!(
            rotation
                .next(
                    &runs,
                    &[job("a", "blocked"), job("a", "later")],
                    &HashSet::from(["blocked".into()])
                )
                .map(|job| job.id.as_str()),
            Some("later")
        );

        let prioritized = vec![
            run_with_priority("high", 10),
            run_with_priority("norm-a", 0),
            run_with_priority("norm-b", 0),
            run_with_priority("low", -10),
        ];
        let mut pjobs = vec![
            job("low", "l1"),
            job("norm-a", "na1"),
            job("norm-b", "nb1"),
            job("high", "h1"),
            job("high", "h2"),
            job("norm-a", "na2"),
        ];
        let mut prio_rotation = Rotation::default();
        let mut prio_order = Vec::new();
        while let Some(next) = prio_rotation.next(&prioritized, &pjobs, &HashSet::new()) {
            let id = next.id.clone();
            pjobs.retain(|job| job.id != id);
            prio_order.push(id);
        }
        assert_eq!(prio_order, ["h1", "h2", "na1", "nb1", "na2", "l1"]);
    }
}
