use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use crate::server::core::{
    artifacts::Artifact,
    job_protocol::{self, Frame, LuaJob, Need},
    jobs::JobSpec,
    repo_config::RepoConfig,
};
use anyhow::{Context, Result, bail, ensure};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, Set, sea_query::Expr,
};

use tokio::{io::AsyncReadExt, process::Command, sync::watch, task::JoinSet};

use crate::server::{
    AppState,
    database::{
        self,
        entities::{job, job_runtime, log, run},
    },
    logs::LiveLog,
    pipeline::jobs::{ENV, JOB},
    routing,
};

const SOURCE_CHUNK: usize = 512 * 1024;
const INDEX: &str = "index.json";

pub fn artifacts_directory(state: &AppState, run: &str) -> PathBuf {
    state.config.state.path.join("artifacts").join(run)
}

pub fn job_artifacts(state: &AppState, run: &str, job: &str) -> PathBuf {
    artifacts_directory(state, run).join(job)
}

pub fn artifact_file(state: &AppState, run: &str, job: &str, name: &str) -> PathBuf {
    job_artifacts(state, run, job).join(crate::server::core::artifacts::file_name(name))
}

/// The stored artifacts of a job whose files still exist; empty when there are none.
pub fn artifact_index(state: &AppState, run: &str, job: &str) -> Vec<Artifact> {
    let directory = job_artifacts(state, run, job);
    std::fs::read(directory.join(INDEX))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<Artifact>>(&bytes).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|artifact| {
            directory
                .join(crate::server::core::artifacts::file_name(&artifact.name))
                .is_file()
        })
        .collect()
}

/// Returns a job's stored artifact index from local disk, falling back to S3 when configured.
pub async fn artifact_index_or_s3(state: &AppState, run: &str, job: &str) -> Vec<Artifact> {
    let local = artifact_index(state, run, job);
    if !local.is_empty() {
        return local;
    }
    let Some(s3) = &state.s3 else {
        return Vec::new();
    };
    let key = format!("artifacts/{run}/{job}/{INDEX}");
    match s3.get_object(&key).await {
        Ok(Some(bytes)) => serde_json::from_slice::<Vec<Artifact>>(&bytes).unwrap_or_default(),
        Ok(None) => Vec::new(),
        Err(error) => {
            tracing::warn!(key = %key, %error, "reading artifact index from S3 failed");
            Vec::new()
        }
    }
}

fn write_index(directory: &std::path::Path, artifacts: &[Artifact]) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    std::io::Write::write_all(&mut file, &serde_json::to_vec(artifacts)?)?;
    file.persist(directory.join(INDEX))?;
    Ok(())
}

fn run_artifact_bytes(state: &AppState, run: &str, except: &str) -> u64 {
    let Ok(entries) = std::fs::read_dir(artifacts_directory(state, run)) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| entry.path().is_dir() && entry.file_name() != except)
        .map(|entry| {
            artifact_index(state, run, &entry.file_name().to_string_lossy())
                .iter()
                .map(|artifact| artifact.size)
                .sum::<u64>()
        })
        .sum()
}

struct Upload {
    name: String,
    file: tempfile::NamedTempFile,
    size: u64,
}

struct Uploads {
    run: String,
    job: String,
    directory: PathBuf,
    stored: Vec<Artifact>,
    current: Option<Upload>,
    others: u64,
}

impl Uploads {
    fn new(state: &AppState, run: &str, job: &str) -> Result<Self> {
        let directory = job_artifacts(state, run, job);
        match std::fs::remove_dir_all(&directory) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        Ok(Self {
            run: run.into(),
            job: job.into(),
            directory,
            stored: Vec::new(),
            current: None,
            others: 0,
        })
    }

    /// Appends a chunk; an empty chunk stores the artifact and returns it.
    async fn chunk(
        &mut self,
        state: &AppState,
        name: String,
        bytes: &[u8],
    ) -> Result<Option<Artifact>> {
        use std::io::Write;
        ensure!(
            self.current
                .as_ref()
                .is_none_or(|upload| upload.name == name),
            "artifact {name} interleaves with another upload"
        );
        if bytes.is_empty() {
            let upload = self
                .current
                .take()
                .with_context(|| format!("artifact {name} is empty"))?;
            let path = self
                .directory
                .join(crate::server::core::artifacts::file_name(&name));
            upload.file.persist(&path)?;
            let inspected = path.clone();
            let contents = tokio::task::spawn_blocking(move || {
                crate::server::core::artifacts::inspect(&inspected)
            })
            .await?
            .with_context(|| format!("reading artifact {name}"))?;
            let artifact = Artifact {
                name,
                size: upload.size,
                files: contents.files,
                nix_linked: contents.nix_linked,
            };
            self.stored.push(artifact.clone());
            write_index(&self.directory, &self.stored)?;
            if let Some(s3) = &state.s3 {
                let file_name = crate::server::core::artifacts::file_name(&artifact.name);
                let art_key = format!("artifacts/{}/{}/{file_name}", self.run, self.job);
                if let Err(error) = s3.put_file(&art_key, &path, "application/x-tar").await {
                    tracing::warn!(key = %art_key, %error, "mirroring artifact to S3 failed");
                }
                let index_key = format!("artifacts/{}/{}/{INDEX}", self.run, self.job);
                if let Ok(index_bytes) = serde_json::to_vec(&self.stored)
                    && let Err(error) = s3
                        .put_object(&index_key, index_bytes, "application/json")
                        .await
                {
                    tracing::warn!(key = %index_key, %error, "mirroring artifact index to S3 failed");
                }
            }
            return Ok(Some(artifact));
        }
        if self.current.is_none() {
            if name != self.job {
                crate::server::core::artifacts::validate_name(&name)?;
            }
            ensure!(
                !self.stored.iter().any(|artifact| artifact.name == name),
                "artifact {name} was uploaded twice"
            );
            ensure!(
                self.stored.len() <= crate::server::core::artifacts::COUNT,
                "a job may store at most {} artifacts",
                crate::server::core::artifacts::COUNT + 1
            );
            std::fs::create_dir_all(&self.directory)?;
            self.others = run_artifact_bytes(state, &self.run, &self.job);
            self.current = Some(Upload {
                name: name.clone(),
                file: tempfile::NamedTempFile::new_in(&self.directory)?,
                size: 0,
            });
        }
        let limits = &state.config.artifacts;
        let upload = self.current.as_mut().expect("artifact upload");
        upload.size += bytes.len() as u64;
        ensure!(
            upload.size <= limits.max_bytes()?,
            "artifact {name} exceeds artifacts.max-size ({})",
            limits.max_size
        );
        let stored: u64 = self.stored.iter().map(|artifact| artifact.size).sum();
        ensure!(
            self.others + stored + upload.size <= limits.max_run_bytes()?,
            "the run's artifacts exceed artifacts.max-run-size ({})",
            limits.max_run_size
        );
        upload.file.write_all(bytes)?;
        Ok(None)
    }
}

struct Stop {
    cancelled: watch::Receiver<bool>,
    stopping: Arc<std::sync::atomic::AtomicBool>,
    cancellable: bool,
}

struct Active {
    run: String,
    cancel: watch::Sender<bool>,
    cancellable: bool,
    group: Option<(String, String)>,
    worker: String,
    adhoc: bool,
}

pub fn outputs_path(state: &AppState, run: &str, job: &str) -> PathBuf {
    artifacts_directory(state, run).join(format!("{job}.outputs.json"))
}

async fn read_outputs(state: &AppState, run: &str, job: &str) -> Result<BTreeMap<String, String>> {
    match tokio::fs::read(outputs_path(state, run, job)).await {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error.into()),
    }
}

pub(crate) async fn named_outputs(state: &AppState, row: &job::Model) -> Result<serde_json::Value> {
    let built = crate::server::scheduler::output_paths(&row.outputs);
    let evaluated = crate::server::database::entities::job_eval::Entity::find_by_id(&row.id)
        .one(&state.db)
        .await?
        .map(|metadata| metadata.raw["outputs"].clone())
        .and_then(|outputs| outputs.as_object().cloned())
        .unwrap_or_default();
    let mut named = serde_json::Map::new();
    for (name, path) in &evaluated {
        match path.as_str() {
            Some(path) if built.iter().any(|built| built == path) => {
                named.insert(name.clone(), serde_json::json!(path));
            }
            _ if evaluated.len() == 1 && built.len() == 1 => {
                named.insert(name.clone(), serde_json::json!(built[0]));
            }
            _ => {}
        }
    }
    if named.is_empty() && built.len() == 1 {
        named.insert("out".into(), serde_json::json!(built[0]));
    }
    Ok(serde_json::Value::Object(named))
}

async fn recipe_outputs(
    state: &AppState,
    parent: &run::Model,
    spec: &JobSpec,
) -> Result<(BTreeMap<String, serde_json::Value>, Vec<String>)> {
    let siblings = job::Entity::find()
        .filter(job::Column::RunId.eq(&parent.id))
        .all(&state.db)
        .await?;
    let mut recipes = BTreeMap::new();
    let mut paths = Vec::new();
    for need in &spec.needs {
        let prefix = format!("{need}::");
        let rows: Vec<&job::Model> = siblings
            .iter()
            .filter(|row| row.attr.starts_with(&prefix))
            .filter(|row| matches!(row.status.as_str(), "succeeded" | "cached"))
            .collect();
        if rows.is_empty() {
            continue;
        }
        let mut named = Vec::new();
        for row in &rows {
            paths.extend(
                crate::server::scheduler::output_paths(&row.outputs)
                    .into_iter()
                    .filter(|path| path.starts_with("/nix/store/")),
            );
            named.push((
                row.attr[prefix.len()..].to_owned(),
                named_outputs(state, row).await?,
            ));
        }
        let value = if named.len() == 1 {
            named.remove(0).1
        } else {
            serde_json::Value::Object(named.into_iter().collect())
        };
        recipes.insert(need.clone(), value);
    }
    Ok((recipes, paths))
}

async fn lua_context(
    state: &AppState,
    parent: &run::Model,
    spec: &JobSpec,
    recipes: BTreeMap<String, serde_json::Value>,
) -> Result<Vec<u8>> {
    let context = crate::server::pipeline::recipe_plan::stored_context(state, &parent.id)
        .await?
        .context("the run has no recorded Lua context; restart the run")?;
    let siblings = job::Entity::find()
        .filter(job::Column::RunId.eq(&parent.id))
        .all(&state.db)
        .await?;
    let mut needs = BTreeMap::new();
    for need in &spec.needs {
        let status = match outcome(&siblings, need) {
            Some(true) => "succeeded",
            Some(false) => "failed",
            None => "pending",
        };
        needs.insert(
            need.clone(),
            Need {
                status: status.into(),
                outputs: read_outputs(state, &parent.id, need).await?,
            },
        );
    }
    job_protocol::json_payload(
        &LuaJob {
            source: crate::server::core::recipes::SOURCE_NAME.into(),
            context,
            digest: spec.digest()?,
            system: crate::server::core::recipes::native_system(),
            limits: state.config.lua.clone(),
            needs,
            recipes,
        },
        "the Lua job context",
    )
}

pub fn job_name(attr: &str) -> Option<&str> {
    attr.strip_prefix(JOB)?.strip_prefix("::")
}

/// The `cast` executable for workers whose native system is `system`.
fn step_path(state: &AppState, system: &str) -> Result<PathBuf> {
    let step = if system == crate::server::core::recipes::native_system() {
        std::env::current_exe()?
    } else {
        state
            .config
            .jobs
            .cast_step
            .get(system)
            .cloned()
            .with_context(|| {
                format!("no cast binary for {system} workers; set jobs.cast-step.{system}")
            })?
    };
    ensure!(
        step.starts_with("/nix/store/") && step.is_file(),
        "cast for {system} must be installed from the Nix store to run jobs on workers"
    );
    Ok(step)
}

fn store_directory(path: &std::path::Path) -> Result<PathBuf> {
    let mut components = path.components();
    let root: PathBuf = components.by_ref().take(4).collect();
    ensure!(
        root.starts_with("/nix/store/"),
        "not a store path: {}",
        path.display()
    );
    Ok(root)
}

async fn terminal(state: &AppState, id: &str, status: &str, error: Option<String>) -> Result<()> {
    let error_for_hook = error.clone();
    let updated = job::Entity::update_many()
        .col_expr(job::Column::Status, Expr::value(status))
        .col_expr(job::Column::Error, Expr::value(error))
        .col_expr(job::Column::FinishedAt, Expr::value(database::now()))
        .filter(job::Column::Id.eq(id))
        .filter(job::Column::Status.is_in(["queued", "building"]))
        .exec(&state.db)
        .await?;
    if updated.rows_affected == 1 {
        crate::server::feed::append_job(state, id, "job.finished", Default::default()).await?;
        if status == "failed"
            && let Ok(Some(job_row)) = job::Entity::find_by_id(id).one(&state.db).await
            && let Ok(Some(run_row)) = run::Entity::find_by_id(&job_row.run_id)
                .one(&state.db)
                .await
            && run_row.repo_id != crate::server::api::exec::ADHOC_REPO_ID
            && let Ok(Some(repository)) =
                crate::server::database::entities::repo::Entity::find_by_id(&run_row.repo_id)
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
                    "error": error_for_hook,
                }),
            );
        }
    }
    Ok(())
}

/// Ends a started `cancel = false` CI job that a server crash interrupted, and reports
/// whether it did; other rows are left for the caller to requeue.
pub(crate) async fn interrupt_uncancellable(state: &AppState, row: &job::Model) -> Result<bool> {
    let Some(name) = job_name(&row.attr) else {
        return Ok(false);
    };
    let Some(parent) = run::Entity::find_by_id(&row.run_id).one(&state.db).await? else {
        return Ok(false);
    };
    let cancellable = RepoConfig::from_snapshot(parent.config)?
        .jobs
        .unwrap_or_default()
        .into_iter()
        .find(|spec| spec.name == name)
        .is_none_or(|spec| spec.cancel);
    if cancellable {
        return Ok(false);
    }
    let reason = "the server stopped while this job ran; check its effects, then restart it";
    terminal(state, &row.id, "interrupted", Some(reason.into())).await?;
    Ok(true)
}

/// Ends the queued work of a cancelled run: CI jobs as `cancelled`, builds as `skipped`.
pub async fn cancel_queued<C: sea_orm::ConnectionTrait>(
    db: &C,
    run: &str,
    reason: &str,
) -> Result<()> {
    let now = database::now();
    job::Entity::update_many()
        .col_expr(job::Column::Status, Expr::value("cancelled"))
        .col_expr(job::Column::Error, Expr::value(reason))
        .col_expr(job::Column::FinishedAt, Expr::value(now))
        .filter(job::Column::RunId.eq(run))
        .filter(job::Column::Status.eq("queued"))
        .filter(job::Column::Attr.starts_with(format!("{JOB}::")))
        .exec(db)
        .await?;
    job::Entity::update_many()
        .col_expr(job::Column::Status, Expr::value("skipped"))
        .col_expr(job::Column::FinishedAt, Expr::value(now))
        .filter(job::Column::RunId.eq(run))
        .filter(job::Column::Status.eq("queued"))
        .exec(db)
        .await?;
    Ok(())
}

pub async fn run_loop(state: AppState, mut stopped: watch::Receiver<bool>) {
    let mut tasks = JoinSet::<(String, String)>::new();
    let mut active = HashMap::<String, Active>::new();
    let stopping = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let probing = Probing::default();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut last = None;
    loop {
        tokio::select! {
            _ = stopped.changed() => break,
            Some(done) = tasks.join_next(), if !tasks.is_empty() => {
                if let Ok((id, run)) = done {
                    active.remove(&id);
                    if let Err(error) = crate::server::scheduler::finish_run(&state, &run).await {
                        tracing::error!(%error, "finishing run after job");
                    }
                }
            }
            _ = tick.tick() => {
                if let Err(error) = dispatch(&state, &mut active, &mut tasks, &stopping, &probing, &mut last).await {
                    tracing::error!(%error, "dispatching jobs");
                }
            }
        }
    }
    stopping.store(true, std::sync::atomic::Ordering::SeqCst);
    for entry in active.values() {
        let _ = entry.cancel.send(true);
    }
    while tasks.join_next().await.is_some() {}
    for id in active.keys() {
        let requeued = job::Entity::update_many()
            .col_expr(job::Column::Status, Expr::value("queued"))
            .col_expr(job::Column::StartedAt, Expr::value(Option::<i64>::None))
            .filter(job::Column::Id.eq(id))
            .filter(job::Column::Status.eq("building"))
            .exec(&state.db)
            .await;
        if let Err(error) = requeued {
            tracing::error!(%error, job = %id, "requeueing interrupted job");
        }
    }
}

async fn dispatch(
    state: &AppState,
    active: &mut HashMap<String, Active>,
    tasks: &mut JoinSet<(String, String)>,
    stopping: &Arc<std::sync::atomic::AtomicBool>,
    probing: &Probing,
    last: &mut Option<String>,
) -> Result<()> {
    for (id, entry) in active.iter() {
        let parent = run::Entity::find_by_id(&entry.run).one(&state.db).await?;
        let runtime = job_runtime::Entity::find_by_id(id).one(&state.db).await?;
        let superseded = parent.as_ref().is_some_and(|run| run.status == "cancelled");
        if parent.is_none()
            || (superseded && entry.cancellable)
            || runtime.is_some_and(|runtime| runtime.cancel_requested)
        {
            let _ = entry.cancel.send(true);
        }
    }
    let active_runs = run::Entity::find()
        .filter(run::Column::Status.eq("building"))
        .order_by_desc(run::Column::Priority)
        .order_by_asc(run::Column::CreatedAt)
        .order_by_asc(run::Column::Id)
        .all(&state.db)
        .await?;
    let run_ids: Vec<String> = active_runs.iter().map(|run| run.id.clone()).collect();
    let queued = job::Entity::find()
        .filter(job::Column::Status.eq("queued"))
        .filter(job::Column::RunId.is_in(run_ids))
        .filter(job::Column::Attr.like(format!("{JOB}::%")))
        .order_by_asc(job::Column::Id)
        .all(&state.db)
        .await?;
    let queued = rotate_prioritized(&active_runs, queued, last.as_deref());
    let mut plans = HashMap::<String, (run::Model, Vec<JobSpec>, Vec<job::Model>)>::new();
    for target in queued {
        if active.len() >= state.config.build.max_concurrent {
            break;
        }
        let name = job_name(&target.attr).context("invalid job attribute")?;
        if !plans.contains_key(&target.run_id) {
            let parent = run::Entity::find_by_id(&target.run_id)
                .one(&state.db)
                .await?
                .context("run removed")?;
            let specs = RepoConfig::from_snapshot(parent.config.clone())?
                .jobs
                .unwrap_or_default();
            let siblings = job::Entity::find()
                .filter(job::Column::RunId.eq(&target.run_id))
                .all(&state.db)
                .await?;
            plans.insert(target.run_id.clone(), (parent, specs, siblings));
        }
        let (parent, specs, siblings) = &plans[&target.run_id];
        let Some(spec) = specs.iter().find(|spec| spec.name == name) else {
            terminal(
                state,
                &target.id,
                "failed",
                Some("job is absent from the run plan".into()),
            )
            .await?;
            continue;
        };
        match readiness(spec, siblings) {
            Readiness::Waiting => continue,
            Readiness::Run => {}
            Readiness::Skip(status, reason) => {
                terminal(state, &target.id, status, Some(reason)).await?;
                crate::server::scheduler::finish_run(state, &target.run_id).await?;
                continue;
            }
        }
        let Some(environment) = job::Entity::find()
            .filter(job::Column::RunId.eq(&target.run_id))
            .filter(job::Column::Attr.eq(format!("{ENV}::{name}")))
            .one(&state.db)
            .await?
        else {
            terminal(
                state,
                &target.id,
                "failed",
                Some("job environment is missing".into()),
            )
            .await?;
            crate::server::scheduler::finish_run(state, &target.run_id).await?;
            continue;
        };
        match environment.status.as_str() {
            "succeeded" | "cached" => {}
            "failed" | "skipped" => {
                terminal(
                    state,
                    &target.id,
                    "skipped",
                    Some(format!(
                        "skipped: the environment for job {name} did not build"
                    )),
                )
                .await?;
                crate::server::scheduler::finish_run(state, &target.run_id).await?;
                continue;
            }
            _ => continue,
        }
        let group = spec
            .concurrency
            .as_ref()
            .map(|group| (parent.repo_id.clone(), group.clone()));
        if group.is_some() && active.values().any(|entry| entry.group == group) {
            continue;
        }
        let adhoc =
            crate::server::database::entities::adhoc_run::Entity::find_by_id(&target.run_id)
                .one(&state.db)
                .await?;
        let is_adhoc = adhoc.is_some() || parent.repo_id == crate::server::api::exec::ADHOC_REPO_ID;
        if is_adhoc
            && active.values().filter(|entry| entry.adhoc).count()
                >= state.config.exec.max_concurrent
        {
            continue;
        }
        if spec.is_action_cacheable()
            && !adhoc.as_ref().is_some_and(|row| row.no_cache)
            && let Ok(action_key) = compute_job_action_key(state, parent, &environment, spec).await
            && let Ok(Some(hit)) = crate::server::action_cache::lookup_and_materialize(
                state,
                &action_key,
                &target.run_id,
                &spec.name,
            )
            .await
        {
            let log_id = uuid::Uuid::new_v4().to_string();
            let log_path = state.config.state.path.join("logs").join(&log_id);
            if let Ok(capture) = state
                .logs
                .create(
                    &log_id,
                    log_path.clone(),
                    state.config.log_cap_bytes()?.try_into()?,
                )
                .await
            {
                let _ = log::ActiveModel {
                    id: Set(log_id.clone()),
                    path: Set(log_path.to_string_lossy().into_owned()),
                    size: Set(0),
                    truncated: Set(false),
                }
                .insert(&state.db)
                .await;
                let _ = job::Entity::update_many()
                    .col_expr(job::Column::LogId, Expr::value(log_id.clone()))
                    .filter(job::Column::Id.eq(&target.id))
                    .exec(&state.db)
                    .await;
                let _ = capture
                    .append(
                        format!(
                            "[cast: action cache hit ({}, {} artifact(s))]\n",
                            &hit.action_key[..12],
                            hit.artifacts.len()
                        )
                        .into_bytes(),
                    )
                    .await;
                let _ = crate::server::logs::finish(state, &log_id, &capture).await;
            }
            terminal(state, &target.id, "cached", None).await?;
            crate::server::scheduler::finish_run(state, &target.run_id).await?;
            continue;
        }
        let adhoc_payload = adhoc
            .as_ref()
            .map(|row| crate::server::api::exec::parse_adhoc_payload(&row.targets_json))
            .transpose()?;
        let trusted_run = !is_adhoc && crate::server::rules::trusted(state, &target.run_id).await?;
        let allow_trusted = is_adhoc
            && adhoc_payload
                .as_ref()
                .is_some_and(|payload| payload.allow_trusted);
        let required_builder = adhoc_payload
            .as_ref()
            .and_then(|payload| payload.builder.as_deref());
        let extra_labels = adhoc_payload
            .as_ref()
            .map(|payload| payload.labels.as_slice())
            .unwrap_or(&[]);
        let avoid = (target.attempts > 0)
            .then_some(target.builder.as_deref())
            .flatten();
        let binding = match select_worker(
            state,
            spec,
            trusted_run,
            is_adhoc,
            allow_trusted,
            required_builder,
            extra_labels,
            active,
            probing,
            avoid,
        )
        .await?
        {
            Selection::Found(binding) => *binding,
            Selection::Busy => continue,
            Selection::Missing(reason) => {
                terminal(state, &target.id, "failed", Some(reason)).await?;
                crate::server::scheduler::finish_run(state, &target.run_id).await?;
                continue;
            }
        };
        let claimed = job::Entity::update_many()
            .col_expr(job::Column::Status, Expr::value("building"))
            .col_expr(job::Column::StartedAt, Expr::value(database::now()))
            .filter(job::Column::Id.eq(&target.id))
            .filter(job::Column::Status.eq("queued"))
            .exec(&state.db)
            .await?;
        if claimed.rows_affected != 1 {
            continue;
        }
        *last = Some(target.run_id.clone());
        let (cancel, cancelled) = watch::channel(false);
        active.insert(
            target.id.clone(),
            Active {
                run: target.run_id.clone(),
                cancel,
                cancellable: spec.cancel,
                worker: binding.machine.name.clone(),
                group,
                adhoc: is_adhoc,
            },
        );
        let state = state.clone();
        let stopping = stopping.clone();
        let cancellable = spec.cancel;
        tasks.spawn(async move {
            let id = target.id.clone();
            let run = target.run_id.clone();
            let stop = Stop {
                cancelled,
                stopping,
                cancellable,
            };
            if let Err(error) = execute(&state, &target, &environment, binding, stop).await {
                tracing::warn!(job = %id, %error, "job failed");
            }
            (id, run)
        });
    }
    Ok(())
}

fn rotate_prioritized(
    runs: &[run::Model],
    queued: Vec<job::Model>,
    last: Option<&str>,
) -> Vec<job::Model> {
    let mut tiers: Vec<i32> = runs.iter().map(|run| run.priority).collect();
    tiers.sort_unstable_by(|a, b| b.cmp(a));
    tiers.dedup();
    let mut ordered = Vec::with_capacity(queued.len());
    for tier in tiers {
        let tier_runs: Vec<String> = runs
            .iter()
            .filter(|run| run.priority == tier)
            .map(|run| run.id.clone())
            .collect();
        let tier_jobs: Vec<job::Model> = queued
            .iter()
            .filter(|job| tier_runs.contains(&job.run_id))
            .cloned()
            .collect();
        ordered.extend(rotate(&tier_runs, tier_jobs, last));
    }
    ordered
}

/// Orders queued jobs round-robin across runs, oldest run first, starting with the
/// run after the one that was served last.
fn rotate(runs: &[String], queued: Vec<job::Model>, last: Option<&str>) -> Vec<job::Model> {
    let start = last
        .and_then(|last| runs.iter().position(|run| run == last))
        .map_or(0, |index| index + 1);
    let mut lanes: Vec<std::collections::VecDeque<job::Model>> = runs
        .iter()
        .cycle()
        .skip(start)
        .take(runs.len())
        .map(|run| {
            queued
                .iter()
                .filter(|job| &job.run_id == run)
                .cloned()
                .collect()
        })
        .collect();
    let mut ordered = Vec::with_capacity(queued.len());
    while lanes.iter().any(|lane| !lane.is_empty()) {
        for lane in &mut lanes {
            ordered.extend(lane.pop_front());
        }
    }
    ordered
}

#[derive(Debug, PartialEq, Eq)]
pub enum Readiness {
    Waiting,
    Run,
    Skip(&'static str, String),
}

fn outcome(siblings: &[job::Model], need: &str) -> Option<bool> {
    let job = format!("{JOB}::{need}");
    if let Some(row) = siblings.iter().find(|row| row.attr == job) {
        return match row.status.as_str() {
            "queued" | "building" => None,
            status => Some(matches!(status, "succeeded" | "cached" | "unneeded")),
        };
    }
    let prefix = format!("{need}::");
    let rows: Vec<_> = siblings
        .iter()
        .filter(|row| row.attr.starts_with(&prefix))
        .collect();
    if rows
        .iter()
        .any(|row| matches!(row.status.as_str(), "queued" | "building"))
    {
        return None;
    }
    Some(
        rows.iter()
            .all(|row| matches!(row.status.as_str(), "succeeded" | "cached")),
    )
}

pub fn readiness(spec: &JobSpec, siblings: &[job::Model]) -> Readiness {
    let mut failed = None;
    for need in &spec.needs {
        match outcome(siblings, need) {
            None => return Readiness::Waiting,
            Some(true) => {}
            Some(false) => {
                failed.get_or_insert(need.clone());
            }
        }
    }
    if spec.when.admits(failed.is_none()) {
        return Readiness::Run;
    }
    match failed {
        Some(need) => Readiness::Skip("skipped", format!("skipped: needs {need} failed")),
        None => Readiness::Skip("unneeded", "not run: nothing it needs failed".into()),
    }
}

fn environment_path(environment: &job::Model) -> Result<String> {
    let paths = crate::server::scheduler::output_paths(&environment.outputs);
    paths
        .into_iter()
        .find(|path| path.contains("-cast-env-"))
        .context("the job environment has no output path")
}

async fn execute(
    state: &AppState,
    target: &job::Model,
    environment: &job::Model,
    binding: crate::server::workers::VerifiedBuilder,
    stop: Stop,
) -> Result<()> {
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
        .filter(job::Column::Id.eq(&target.id))
        .exec(&state.db)
        .await?;
    let cancelled = stop.cancelled.clone();
    let result = session(
        state,
        target,
        environment,
        binding,
        &capture,
        cancelled.clone(),
    )
    .await;
    let shutdown = *cancelled.borrow() && stop.stopping.load(std::sync::atomic::Ordering::SeqCst);
    let (status, error) = match &result {
        Ok(Some(0)) => ("succeeded", None),
        Ok(Some(code)) => ("failed", Some(format!("job exited with code {code}"))),
        Ok(None) => ("failed", Some("job ended without an exit code".into())),
        Err(_) if shutdown && stop.cancellable => (
            "building",
            Some("the server stopped; the job will run again".into()),
        ),
        Err(_) if shutdown => (
            "interrupted",
            Some(
                "the server stopped while this job ran; check its effects, then restart it".into(),
            ),
        ),
        Err(_) if *cancelled.borrow() => ("cancelled", Some("job cancelled".into())),
        Err(error) if error.downcast_ref::<Infrastructure>().is_some() && target.attempts < 1 => (
            "retry",
            Some(format!("{error:#}; retrying once on another worker")),
        ),
        Err(error) => ("failed", Some(format!("{error:#}"))),
    };
    if let Some(error) = &error {
        let _ = capture
            .append(format!("\n[cast: {error}]\n").into_bytes())
            .await;
    }
    if let Err(error) = crate::server::logs::finish(state, &id, &capture).await {
        tracing::error!(%error, "closing job log");
    }
    match status {
        "building" => {}
        "retry" => {
            job::Entity::update_many()
                .col_expr(job::Column::Status, Expr::value("queued"))
                .col_expr(job::Column::Attempts, Expr::value(target.attempts + 1))
                .col_expr(job::Column::StartedAt, Expr::value(Option::<i64>::None))
                .filter(job::Column::Id.eq(&target.id))
                .filter(job::Column::Status.eq("building"))
                .exec(&state.db)
                .await?;
            state.dispatch.notify_one();
        }
        _ => terminal(state, &target.id, status, error).await?,
    }
    result.map(|_| ())
}

pub fn cache_scope(repository: &str, reference: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(format!("{repository}\0{reference}").as_bytes());
    hex::encode(digest)[..32].to_owned()
}

async fn cache_scopes(
    state: &AppState,
    parent: &run::Model,
    spec: &JobSpec,
    trusted: bool,
) -> Result<(String, String)> {
    if spec.cache.is_none() {
        return Ok(("-".into(), "-".into()));
    }
    if let Some(adhoc) =
        crate::server::database::entities::adhoc_run::Entity::find_by_id(&parent.id)
            .one(&state.db)
            .await?
    {
        let own = cache_scope(&format!("user:{}", adhoc.owner_sub), &adhoc.project_key);
        let fallback = if let Some(hint_id) = &adhoc.repo_hint_id {
            match crate::server::database::entities::repo::Entity::find_by_id(hint_id)
                .one(&state.db)
                .await?
            {
                Some(repo) => cache_scope(&repo.id, &repo.default_branch),
                None => "-".into(),
            }
        } else {
            "-".into()
        };
        return Ok((own, fallback));
    }
    let repository = crate::server::database::entities::repo::Entity::find_by_id(&parent.repo_id)
        .one(&state.db)
        .await?
        .context("repository removed")?;
    let own = if trusted {
        cache_scope(&parent.repo_id, &parent.branch)
    } else {
        "-".into()
    };
    Ok((
        own,
        cache_scope(&parent.repo_id, &repository.default_branch),
    ))
}

async fn compute_job_action_key(
    state: &AppState,
    parent: &run::Model,
    environment: &job::Model,
    spec: &JobSpec,
) -> Result<String> {
    let adhoc = crate::server::database::entities::adhoc_run::Entity::find_by_id(&parent.id)
        .one(&state.db)
        .await?;
    let tenant = if let Some(adhoc) = &adhoc {
        format!("adhoc:{}", adhoc.owner_sub)
    } else {
        let trusted = crate::server::rules::trusted(state, &parent.id).await?;
        format!("repo:{}:trusted={trusted}", parent.repo_id)
    };
    let manifest = crate::server::cas::load_run_manifest(&state.config.state.path, &parent.id)?;
    let env_path = environment_path(environment)?;
    let mut needs_outputs = BTreeMap::new();
    for need in &spec.needs {
        needs_outputs.insert(need.clone(), read_outputs(state, &parent.id, need).await?);
    }
    let (recipes, _) = recipe_outputs(state, parent, spec).await?;
    let run_context = crate::server::pipeline::recipe_plan::stored_context(state, &parent.id)
        .await?
        .unwrap_or_default();
    crate::server::action_cache::compute_key(
        &tenant,
        &env_path,
        spec,
        &manifest,
        &needs_outputs,
        &recipes,
        &run_context,
    )
}

#[derive(Debug)]
struct Infrastructure(anyhow::Error);

impl std::fmt::Display for Infrastructure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{:#}", self.0)
    }
}

impl std::error::Error for Infrastructure {}

fn infrastructure(error: anyhow::Error) -> anyhow::Error {
    anyhow::Error::new(Infrastructure(error))
}

type Probing = Arc<std::sync::Mutex<std::collections::HashSet<String>>>;

enum Selection {
    Found(Box<crate::server::workers::VerifiedBuilder>),
    Busy,
    Missing(String),
}

const PROBE_RETRY_MS: i64 = 10 * 60 * 1000;

fn job_program(binding: &crate::server::workers::VerifiedBuilder) -> Result<String> {
    Ok(binding
        .profile
        .program(false)?
        .replacen("-v2-build-", "-v3-job-", 1))
}

async fn copy_to(
    binding: &crate::server::workers::VerifiedBuilder,
    key: &std::path::Path,
    paths: &[PathBuf],
) -> Result<()> {
    let mut store = binding.machine.store_url(key)?;
    store
        .query_pairs_mut()
        .append_pair("remote-program", &binding.profile.program(false)?);
    let mut copy = Command::new("nix");
    copy.args([
        "--extra-experimental-features",
        "nix-command",
        "copy",
        "--no-check-sigs",
        "--to",
        store.as_str(),
    ])
    .args(paths)
    .env(
        "NIX_SSHOPTS",
        "-F /dev/null -oBatchMode=yes -oStrictHostKeyChecking=yes -oIdentitiesOnly=yes",
    );
    let copied =
        crate::server::core::process::output(&mut copy, Duration::from_secs(3600), 1024 * 1024)
            .await?;
    ensure!(
        copied.status.success(),
        "nix copy failed: {}",
        String::from_utf8_lossy(&copied.stderr)
    );
    Ok(())
}

async fn worker_jobs(
    state: &AppState,
    name: &str,
) -> Result<
    Option<(
        String,
        crate::server::database::entities::worker_jobs::Model,
    )>,
> {
    use crate::server::database::entities::{builder, worker_jobs};
    let Some(row) = builder::Entity::find()
        .filter(builder::Column::Name.eq(name))
        .one(&state.db)
        .await?
    else {
        return Ok(None);
    };
    let jobs = worker_jobs::Entity::find_by_id(&row.id)
        .one(&state.db)
        .await?;
    Ok(Some((
        row.id.clone(),
        jobs.unwrap_or(worker_jobs::Model {
            id: row.id,
            slots: row.jobs.max(1),
            probe: None,
        }),
    )))
}

pub async fn probe(
    state: &AppState,
    binding: &crate::server::workers::VerifiedBuilder,
) -> Result<serde_json::Value> {
    use crate::server::database::entities::worker_jobs;
    use sea_orm::sea_query::OnConflict;
    let result = async {
        let key = crate::server::builders::prepare_key(state)
            .await?
            .context("builder SSH key is not configured")?;
        let system = &binding.profile.package_system;
        let step = step_path(state, system)?;
        copy_to(binding, &key, &[store_directory(&step)?]).await?;
        let directory = tempfile::tempdir_in(&state.config.state.path)?;
        let operation = format!(
            "{} {} 60 - - probe --stdio",
            job_program(binding)?,
            step.display()
        );
        let mut ssh = crate::server::builders::ssh_command(
            &binding.machine,
            &key,
            directory.path(),
            &operation,
        )
        .await?;
        ssh.stdin(Stdio::null());
        let output =
            crate::server::core::process::output(&mut ssh, Duration::from_secs(120), 64 * 1024)
                .await?;
        ensure!(
            output.status.success(),
            "the job probe failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let report: serde_json::Value =
            serde_json::from_slice(&output.stdout).context("the job probe answered nonsense")?;
        let uid = report["uid"]
            .as_u64()
            .context("the job probe reported no uid")?;
        ensure!(
            (61184..=65519).contains(&uid),
            "the job probe ran as uid {uid}, not as a systemd DynamicUser"
        );
        ensure!(
            report["version"] == env!("CARGO_PKG_VERSION"),
            "the worker ran cast-step {}, not {}",
            report["version"],
            env!("CARGO_PKG_VERSION")
        );
        ensure!(
            report["system"] == system.as_str(),
            "the worker's cast-step runs as {}, not as its native {system}",
            report["system"]
        );
        Ok::<_, anyhow::Error>(report)
    }
    .await;
    let record = match &result {
        Ok(report) => serde_json::json!({"ok": true, "at": database::now(), "report": report}),
        Err(error) => {
            serde_json::json!({"ok": false, "at": database::now(), "error": format!("{error:#}")})
        }
    };
    if let Some((id, current)) = worker_jobs(state, &binding.machine.name).await? {
        worker_jobs::Entity::insert(worker_jobs::ActiveModel {
            id: Set(id),
            slots: Set(current.slots),
            probe: Set(Some(record)),
        })
        .on_conflict(
            OnConflict::column(worker_jobs::Column::Id)
                .update_column(worker_jobs::Column::Probe)
                .to_owned(),
        )
        .exec(&state.db)
        .await?;
    }
    result
}

pub async fn job_settings(
    state: &AppState,
    name: &str,
) -> Result<Option<(i32, Option<serde_json::Value>)>> {
    Ok(worker_jobs(state, name)
        .await?
        .map(|(_, jobs)| (jobs.slots, jobs.probe)))
}

pub async fn set_slots(state: &AppState, name: &str, slots: i32) -> Result<bool> {
    use crate::server::database::entities::worker_jobs;
    use sea_orm::sea_query::OnConflict;
    ensure!((1..=256).contains(&slots), "job slots are 1 to 256");
    let Some((id, current)) = worker_jobs(state, name).await? else {
        return Ok(false);
    };
    worker_jobs::Entity::insert(worker_jobs::ActiveModel {
        id: Set(id),
        slots: Set(slots),
        probe: Set(current.probe),
    })
    .on_conflict(
        OnConflict::column(worker_jobs::Column::Id)
            .update_column(worker_jobs::Column::Slots)
            .to_owned(),
    )
    .exec(&state.db)
    .await?;
    Ok(true)
}

pub async fn probe_by_name(state: &AppState, name: &str) -> Result<Option<serde_json::Value>> {
    let Some(binding) = crate::server::workers::bindings(state)
        .await?
        .into_iter()
        .find(|binding| binding.machine.name == name)
    else {
        return Ok(None);
    };
    Ok(Some(match probe(state, &binding).await {
        Ok(report) => serde_json::json!({"ok": true, "report": report}),
        Err(error) => serde_json::json!({"ok": false, "error": format!("{error:#}")}),
    }))
}

#[allow(clippy::too_many_arguments)]
async fn select_worker(
    state: &AppState,
    spec: &JobSpec,
    trusted_run: bool,
    is_adhoc: bool,
    allow_trusted: bool,
    required_builder: Option<&str>,
    extra_labels: &[String],
    active: &HashMap<String, Active>,
    probing: &Probing,
    avoid: Option<&str>,
) -> Result<Selection> {
    let needs_server_secrets = !is_adhoc && !spec.secrets.is_empty();
    if !trusted_run && needs_server_secrets {
        return Ok(Selection::Missing(
            "secrets are never granted to untrusted changes".into(),
        ));
    }
    let mut required_labels = spec.worker_labels();
    required_labels.extend(extra_labels.iter().cloned());
    required_labels.sort();
    required_labels.dedup();
    let mut busy = false;
    let mut failures = Vec::new();
    let mut eligible = Vec::new();
    for candidate in crate::server::workers::bindings(state).await? {
        if let Some(pinned) = required_builder
            && candidate.machine.name != pinned
        {
            continue;
        }
        if !candidate.machine.enabled
            || !candidate
                .capabilities
                .iter()
                .any(|capability| capability.system == spec.system)
            || !candidate.machine.systems.contains(&spec.system)
        {
            if required_builder.is_some() {
                failures.push(format!(
                    "{}: not enabled or verified for {}",
                    candidate.machine.name, spec.system
                ));
            }
            continue;
        }
        if candidate.profile.package_system != spec.system {
            if required_builder.is_some() {
                failures.push(format!(
                    "{}: native system is {}, not {}",
                    candidate.machine.name, candidate.profile.package_system, spec.system
                ));
            }
            continue;
        }
        let policy = crate::server::secrets::policy(state, &candidate.machine.name).await?;
        let trusted_worker = policy.as_ref().is_some_and(|policy| policy.trusted);
        let labels: Vec<String> = policy
            .as_ref()
            .and_then(|policy| serde_json::from_value(policy.labels.clone()).ok())
            .unwrap_or_default();
        if (needs_server_secrets && !trusted_worker)
            || (!trusted_run && !allow_trusted && trusted_worker)
        {
            if required_builder.is_some() {
                failures.push(format!(
                    "{}: trusted worker requires admin permission for ad-hoc exec",
                    candidate.machine.name
                ));
            }
            continue;
        }
        if !required_labels.iter().all(|label| labels.contains(label)) {
            if required_builder.is_some() {
                failures.push(format!(
                    "{}: missing required labels {:?}",
                    candidate.machine.name, required_labels
                ));
            }
            continue;
        }
        if let Some(ceilings) = &candidate.profile.jobs {
            let resources = spec.resources.as_ref();
            if let Some(reason) = ceilings.refuses(
                resources.and_then(|resources| resources.memory.as_deref()),
                resources.and_then(|resources| resources.cpus),
                spec.timeout_seconds,
                &spec.features,
            ) {
                failures.push(format!("{}: {reason}", candidate.machine.name));
                continue;
            }
        }
        eligible.push(candidate);
    }
    if let Err(error) = step_path(state, &spec.system)
        && !eligible.is_empty()
    {
        return Ok(Selection::Missing(format!("{error:#}")));
    }
    if required_builder.is_none()
        && eligible
            .iter()
            .any(|candidate| Some(candidate.machine.name.as_str()) != avoid)
    {
        eligible.retain(|candidate| Some(candidate.machine.name.as_str()) != avoid);
    }
    let choices = routing::load(&state.db)
        .await?
        .remove(&spec.system)
        .unwrap_or_default();
    let down = routing::unreachable(&state.db).await?;
    let place = |name: &str| choices.iter().position(|choice| choice.name == name);
    eligible.sort_by_key(|candidate| {
        let name = &candidate.machine.name;
        (down.contains(name), place(name))
    });
    let mut waiting = false;
    for candidate in eligible {
        let name = candidate.machine.name.clone();
        if required_builder.is_none()
            && waiting
            && !place(&name).is_some_and(|index| choices[index].overflow)
        {
            continue;
        }
        let Some((_, jobs)) = worker_jobs(state, &name).await? else {
            continue;
        };
        let probed = jobs.probe.unwrap_or_default();
        let probed_at = probed["at"].as_i64().unwrap_or(0);
        if probed["ok"] != serde_json::json!(true) {
            if probed.is_null() || database::now() - probed_at > PROBE_RETRY_MS {
                let started = probing.lock().expect("probe set").insert(name.clone());
                if started {
                    let (state, probing) = (state.clone(), probing.clone());
                    tokio::spawn(async move {
                        if let Err(error) = probe(&state, &candidate).await {
                            tracing::warn!(worker = %candidate.machine.name, %error, "job probe failed");
                        }
                        probing
                            .lock()
                            .expect("probe set")
                            .remove(&candidate.machine.name);
                    });
                }
                busy = true;
                waiting = true;
            } else if probing.lock().expect("probe set").contains(&name) {
                busy = true;
                waiting = true;
            } else {
                failures.push(format!(
                    "{name}: {}",
                    probed["error"].as_str().unwrap_or("job probe failed")
                ));
            }
            continue;
        }
        let running = active.values().filter(|entry| entry.worker == name).count();
        if running >= usize::try_from(jobs.slots.max(1)).unwrap_or(1) {
            busy = true;
            waiting = true;
            continue;
        }
        return Ok(Selection::Found(Box::new(candidate)));
    }
    if busy {
        return Ok(Selection::Busy);
    }
    let reason = if !failures.is_empty() {
        format!(
            "no worker can run job {}: {}",
            spec.name,
            failures.join("; ")
        )
    } else if let Some(pinned) = required_builder {
        format!(
            "pinned builder {pinned} is not enabled or execution-verified for {}",
            spec.system
        )
    } else if !trusted_run && !allow_trusted {
        format!(
            "job {} belongs to an untrusted change, and no untrusted worker for {} is available",
            spec.name, spec.system
        )
    } else if spec.secrets.is_empty() {
        format!(
            "no enabled, execution-verified worker whose native system is {} with labels {:?}",
            spec.system, required_labels
        )
    } else {
        format!(
            "job {} uses secrets, and no trusted worker for {} is available",
            spec.name, spec.system
        )
    };
    Ok(Selection::Missing(reason))
}

async fn archive(
    input: &mut tokio::process::ChildStdin,
    mirror: &std::path::Path,
    commit: &str,
    kind: Frame,
) -> Result<()> {
    let mut archive = Command::new("git");
    archive
        .arg("-C")
        .arg(mirror)
        .args(["archive", "--format=tar", commit])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut archive = archive.spawn()?;
    let mut stdout = archive.stdout.take().context("git archive stdout")?;
    let mut chunk = vec![0; SOURCE_CHUNK];
    loop {
        let count = stdout.read(&mut chunk).await?;
        if count == 0 {
            break;
        }
        job_protocol::write(input, &kind, &chunk[..count]).await?;
    }
    ensure!(
        archive.wait().await?.success(),
        "git archive of {commit} failed"
    );
    job_protocol::write(input, &kind, b"").await
}

/// Asks the worker for its verbs and checks that it speaks every frame this server uses.
async fn handshake(
    input: &mut (impl tokio::io::AsyncWrite + Unpin),
    output: &mut (impl tokio::io::AsyncRead + Unpin),
) -> Result<()> {
    let ask = job_protocol::write(input, &Frame::Verbs { n: 1 }, b"");
    tokio::time::timeout(Duration::from_secs(60), ask)
        .await
        .map_err(|_| infrastructure(anyhow::anyhow!("the worker did not accept the session")))?
        .map_err(infrastructure)?;
    let answer = tokio::time::timeout(Duration::from_secs(60), job_protocol::read(output))
        .await
        .map_err(|_| infrastructure(anyhow::anyhow!("the worker did not answer verbs")))?
        .map_err(infrastructure)?;
    let Some((Frame::Reply { ok, n, result }, _)) = answer else {
        bail!(
            "the worker's cast-step does not speak job protocol {}",
            job_protocol::VERSION
        );
    };
    ensure!(ok && n == 1, "the worker refused the verbs request");
    let verbs: Vec<String> = result
        .first()
        .cloned()
        .map(serde_json::from_value)
        .transpose()?
        .unwrap_or_default();
    let missing: Vec<&str> = job_protocol::VERBS
        .iter()
        .copied()
        .filter(|verb| !verbs.iter().any(|offered| offered == verb))
        .collect();
    ensure!(
        missing.is_empty(),
        "the worker's cast-step lacks {}",
        missing.join(", ")
    );
    Ok(())
}

struct KillOnDrop(Option<std::process::Child>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct StreamChunkWriter {
    tx: tokio::sync::mpsc::Sender<Result<Vec<u8>>>,
    buf: Vec<u8>,
    chunk_size: usize,
}

impl StreamChunkWriter {
    fn new(tx: tokio::sync::mpsc::Sender<Result<Vec<u8>>>, chunk_size: usize) -> Self {
        Self {
            tx,
            buf: Vec::with_capacity(chunk_size),
            chunk_size,
        }
    }

    fn flush_buf(&mut self) -> std::io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(self.chunk_size));
        self.tx
            .blocking_send(Ok(chunk))
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "receiver closed"))
    }
}

impl std::io::Write for StreamChunkWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let mut remaining = data;
        while !remaining.is_empty() {
            let space = self.chunk_size.saturating_sub(self.buf.len());
            if space == 0 {
                self.flush_buf()?;
                continue;
            }
            let take = remaining.len().min(space);
            self.buf.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];
            if self.buf.len() >= self.chunk_size {
                self.flush_buf()?;
            }
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.flush_buf()
    }
}

async fn archive_filtered(
    input: &mut tokio::process::ChildStdin,
    mirror: &std::path::Path,
    commit: &str,
    kind: Frame,
    patterns: &[String],
) -> Result<()> {
    let mirror = mirror.to_path_buf();
    let commit = commit.to_owned();
    let patterns = patterns.to_vec();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>>>(4);
    tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let run = || -> Result<()> {
            let compiled: Vec<glob::Pattern> = patterns
                .iter()
                .map(|p| glob::Pattern::new(p).with_context(|| format!("invalid glob {p:?}")))
                .collect::<Result<_>>()?;
            let opts = glob::MatchOptions {
                case_sensitive: true,
                require_literal_separator: false,
                require_literal_leading_dot: false,
            };
            let child = std::process::Command::new("git")
                .arg("-C")
                .arg(&mirror)
                .args(["archive", "--format=tar", &commit])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?;
            let mut guard = KillOnDrop(Some(child));
            let stdout = guard
                .0
                .as_mut()
                .expect("git child")
                .stdout
                .take()
                .context("git archive stdout")?;
            let mut reader = tar::Archive::new(stdout);
            let mut builder = tar::Builder::new(StreamChunkWriter::new(tx.clone(), SOURCE_CHUNK));
            for entry in reader.entries()? {
                let mut entry = entry?;
                let rel = entry.path()?.into_owned();
                let rel_str = rel.to_string_lossy();
                if !compiled.iter().any(|p| p.matches_with(&rel_str, opts)) {
                    continue;
                }
                let entry_type = entry.header().entry_type();
                if entry_type.is_file() {
                    let mut header = tar::Header::new_gnu();
                    header.set_entry_type(tar::EntryType::Regular);
                    header.set_size(entry.size());
                    header.set_mode(entry.header().mode().unwrap_or(0o644));
                    header.set_mtime(0);
                    header.set_uid(0);
                    header.set_gid(0);
                    header.set_cksum();
                    builder.append_data(&mut header, &rel, &mut entry)?;
                } else if entry_type.is_symlink()
                    && let Some(link) = entry.link_name()?
                {
                    let mut header = tar::Header::new_gnu();
                    header.set_entry_type(tar::EntryType::Symlink);
                    header.set_size(0);
                    header.set_mode(0o777);
                    header.set_mtime(0);
                    header.set_uid(0);
                    header.set_gid(0);
                    builder.append_link(&mut header, &rel, link)?;
                }
            }
            builder.finish()?;
            let mut writer = builder.into_inner()?;
            writer.flush()?;
            let mut child = guard.0.take().expect("git child");
            ensure!(child.wait()?.success(), "git archive of {commit} failed");
            Ok(())
        };
        if let Err(err) = run() {
            let _ = tx.blocking_send(Err(err));
        }
    });
    while let Some(chunk) = rx.recv().await {
        let piece = chunk?;
        job_protocol::write(input, &kind, &piece).await?;
    }
    job_protocol::write(input, &kind, b"").await
}

async fn session(
    state: &AppState,
    target: &job::Model,
    environment_row: &job::Model,
    binding: crate::server::workers::VerifiedBuilder,
    capture: &Arc<LiveLog>,
    mut cancelled: watch::Receiver<bool>,
) -> Result<Option<i32>> {
    let job_id = target.id.clone();
    let parent = run::Entity::find_by_id(&target.run_id)
        .one(&state.db)
        .await?
        .context("run removed")?;
    let name = job_name(&target.attr).context("invalid job attribute")?;
    let spec: JobSpec = RepoConfig::from_snapshot(parent.config.clone())?
        .jobs
        .unwrap_or_default()
        .into_iter()
        .find(|job| job.name == name)
        .with_context(|| format!("job {name} is absent from the run plan"))?;
    let environment = environment_path(environment_row)?;
    let step = step_path(state, &spec.system)?;
    let event = crate::server::rules::event(state, &parent.id).await?;
    let adhoc = crate::server::database::entities::adhoc_run::Entity::find_by_id(&parent.id)
        .one(&state.db)
        .await?;
    let is_adhoc = adhoc.is_some() || parent.repo_id == crate::server::api::exec::ADHOC_REPO_ID;
    let trusted_run = !is_adhoc && event.as_ref().is_none_or(|event| event.trusted());
    ensure!(
        trusted_run || is_adhoc || spec.secrets.is_empty(),
        "secrets are never granted to untrusted changes"
    );
    let base = if trusted_run || is_adhoc || !spec.function {
        None
    } else {
        Some(
            event
                .as_ref()
                .and_then(|event| event.base_commit.clone())
                .context("an untrusted change has no base commit")?,
        )
    };
    let secrets = if is_adhoc {
        let provided = state
            .ephemeral_secrets
            .lock()
            .ok()
            .and_then(|map| map.get(&parent.id).cloned())
            .unwrap_or_default();
        let mut granted = BTreeMap::new();
        for key in &spec.secrets {
            let value = provided
                .get(key)
                .with_context(|| format!("ad-hoc job {} requires --secret {key}=...", spec.name))?;
            granted.insert(key.clone(), value.clone());
        }
        granted
    } else {
        crate::server::secrets::grant(state, &parent, &spec.secrets, true).await?
    };
    let mut masker = crate::server::secrets::Masker::new(&secrets);
    let key = crate::server::builders::prepare_key(state)
        .await?
        .context("builder SSH key is not configured")?;
    job::Entity::update_many()
        .col_expr(
            job::Column::Builder,
            Expr::value(binding.machine.name.clone()),
        )
        .filter(job::Column::Id.eq(&target.id))
        .exec(&state.db)
        .await?;
    crate::server::feed::append_job(state, &target.id, "job.started", Default::default()).await?;
    capture
        .append(
            format!(
                "[cast: copying the job environment to {}]\n",
                binding.machine.name
            )
            .into_bytes(),
        )
        .await?;
    let (recipes, recipe_paths) = recipe_outputs(state, &parent, &spec).await?;
    let mut paths = vec![PathBuf::from(&environment), store_directory(&step)?];
    paths.extend(recipe_paths.iter().map(PathBuf::from));
    copy_to(&binding, &key, &paths)
        .await
        .context("copying the job environment")
        .map_err(infrastructure)?;
    let directory = tempfile::tempdir_in(&state.config.state.path)?;
    let (own, fallback) = cache_scopes(state, &parent, &spec, trusted_run).await?;
    let operation = format!(
        "{} {} {} {own} {fallback} {} --stdio",
        job_program(&binding)?,
        step.display(),
        spec.timeout_seconds,
        spec.worker_flags()
    );
    let mut ssh =
        crate::server::builders::ssh_command(&binding.machine, &key, directory.path(), &operation)
            .await
            .map_err(infrastructure)?;
    ssh.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = ssh.spawn().map_err(|error| infrastructure(error.into()))?;
    let mut input = child.stdin.take().context("ssh stdin")?;
    let mut output = child.stdout.take().context("ssh stdout")?;
    let mut diagnostics = child.stderr.take().context("ssh stderr")?;
    let diagnostics = tokio::spawn(async move {
        let mut bytes = Vec::new();
        let _ = (&mut diagnostics)
            .take(64 * 1024)
            .read_to_end(&mut bytes)
            .await;
        bytes
    });
    handshake(&mut input, &mut output).await?;
    let inputs: Vec<(job_protocol::Input, PathBuf)> = spec
        .needs
        .iter()
        .flat_map(|need| {
            artifact_index(state, &parent.id, need)
                .into_iter()
                .map(|artifact| {
                    let path = artifact_file(state, &parent.id, need, &artifact.name);
                    let input = job_protocol::Input {
                        job: need.clone(),
                        artifact: (artifact.name != *need).then_some(artifact.name),
                    };
                    (input, path)
                })
        })
        .collect();
    let spec_frame = Frame::Spec {
        version: job_protocol::VERSION,
        job: spec.name.clone(),
        environment: environment.clone(),
        timeout_seconds: spec.timeout_seconds,
        inputs: inputs.iter().map(|(input, _)| input.clone()).collect(),
        artifacts: spec.artifacts.clone(),
        lua: spec.function,
        base: base.is_some(),
        cache: spec.cache.clone(),
    };
    let granted = job_protocol::json_payload(&secrets, "the granted secrets")?;
    let lua = if spec.function {
        Some(lua_context(state, &parent, &spec, recipes).await?)
    } else {
        None
    };
    let mirror = state
        .config
        .state
        .path
        .join("sources")
        .join(&parent.repo_id);
    let send = async {
        job_protocol::write(&mut input, &spec_frame, spec.run.as_bytes()).await?;
        job_protocol::write(&mut input, &Frame::Secrets, &granted).await?;
        if let Some(lua) = &lua {
            job_protocol::write(&mut input, &Frame::Context, lua).await?;
        }
        if is_adhoc {
            let manifest =
                crate::server::cas::load_run_manifest(&state.config.state.path, &parent.id)?;
            let manifest = if spec.is_action_cacheable() && !spec.inputs.is_empty() {
                manifest.filter_inputs(&spec.inputs)?
            } else {
                manifest
            };
            crate::server::cas::hydrate_manifest_from_s3(state, &manifest).await?;
            let mut rx = crate::server::cas::stream_source_tar(
                state.config.state.path.clone(),
                manifest,
                SOURCE_CHUNK,
            );
            while let Some(chunk) = rx.recv().await {
                let piece = chunk?;
                job_protocol::write(&mut input, &Frame::Source, &piece).await?;
            }
            job_protocol::write(&mut input, &Frame::Source, b"").await?;
        } else {
            if spec.is_action_cacheable() && !spec.inputs.is_empty() {
                archive_filtered(
                    &mut input,
                    &mirror,
                    &parent.commit,
                    Frame::Source,
                    &spec.inputs,
                )
                .await?;
            } else {
                archive(&mut input, &mirror, &parent.commit, Frame::Source).await?;
            }
            if let Some(base) = &base {
                archive(&mut input, &mirror, base, Frame::Base).await?;
            }
        }
        let mut chunk = vec![0; SOURCE_CHUNK];
        for (_, path) in &inputs {
            let mut file = tokio::fs::File::open(path).await?;
            loop {
                let count = file.read(&mut chunk).await?;
                if count == 0 {
                    break;
                }
                job_protocol::write(&mut input, &Frame::Input, &chunk[..count]).await?;
            }
            job_protocol::write(&mut input, &Frame::Input, b"").await?;
        }
        Ok::<_, anyhow::Error>(input)
    };
    let mut uploads = Uploads::new(state, &parent.id, &spec.name)?;
    let mut outputs = BTreeMap::<String, String>::new();
    let mut output_bytes = 0;
    let mut emits = Vec::<(String, serde_json::Value)>::new();
    let mut input = tokio::select! {
        sent = send => sent?,
        _ = cancelled.changed() => bail!("job cancelled"),
    };
    let mut frames = job_protocol::Reader::new(&mut output);
    let flush = tokio::time::interval(Duration::from_secs(1));
    tokio::pin!(flush);
    let result = loop {
        tokio::select! {
            frame = frames.next() => match frame? {
                Some((Frame::Log, bytes)) => {
                    let masked = masker.push(&bytes);
                    if !masked.is_empty() {
                        capture.append(masked).await?;
                    }
                }
                Some((Frame::Event { name, phase, millis }, _)) => {
                    ensure!(name.len() <= 256 && !name.contains(['\n', '\r']), "invalid step.group name");
                    let mut line = masker.finish();
                    line.extend(masker.text(&job_protocol::marker(&name, phase, millis)).into_bytes());
                    capture.append(line).await?;
                }
                Some((Frame::Output { key }, value)) => {
                    job_protocol::validate_output(&key)?;
                    output_bytes += key.len() + value.len();
                    ensure!(output_bytes <= job_protocol::OUTPUT_BYTES, "job outputs exceed 64 KiB");
                    outputs.insert(key, String::from_utf8(value).context("job output is not UTF-8")?);
                }
                Some((Frame::Emit { event }, data)) => {
                    job_protocol::validate_event(&event)?;
                    ensure!(emits.len() < job_protocol::EMIT_COUNT && data.len() <= job_protocol::EMIT_BYTES, "job emits exceed their bounds");
                    ensure!(
                        secrets.values().all(|value| value.len() < 4 || !data.windows(value.len()).any(|window| window == value.as_bytes())),
                        "step.emit data contains a secret value"
                    );
                    let data: serde_json::Value = serde_json::from_slice(&data).context("emit data is not JSON")?;
                    emits.push((event, data));
                }
                Some((Frame::Artifact { name }, bytes)) => {
                    if let Some(artifact) = uploads.chunk(state, name, &bytes).await? {
                        let mut note = format!("[cast: stored artifact {} ({} files, {} bytes)]\n", artifact.name, artifact.files, artifact.size);
                        if let Some(first) = artifact.nix_linked.first() {
                            note += &format!("[cast: warning: {} file(s) of artifact {} need /nix/store on the target host, such as {first}]\n", artifact.nix_linked.len(), artifact.name);
                        }
                        capture.append(note.into_bytes()).await?;
                    }
                }
                Some((Frame::Result { code, error }, _)) => {
                    let rest = masker.finish();
                    if !rest.is_empty() {
                        capture.append(rest).await?;
                    }
                    break match error {
                        Some(error) => Err(anyhow::anyhow!("{}", masker.text(&error))),
                        None => Ok(code),
                    };
                }
                Some((other, _)) => bail!("unexpected frame from the worker: {other:?}"),
                None => {
                    let stderr = diagnostics.await.unwrap_or_default();
                    let stderr = masker.text(String::from_utf8_lossy(&stderr).trim());
                    return Err(infrastructure(anyhow::anyhow!("the worker closed the job session: {stderr}")));
                }
            },
            _ = cancelled.changed() => {
                let _ = job_protocol::write(&mut input, &Frame::Cancel, b"").await;
                tokio::time::sleep(Duration::from_secs(2)).await;
                let _ = child.start_kill();
                bail!("job cancelled");
            }
            _ = flush.tick() => capture.flush().await?,
        }
    };
    drop(input);
    let _ = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
    if result.is_ok() && !outputs.is_empty() {
        let path = outputs_path(state, &parent.id, &spec.name);
        tokio::fs::create_dir_all(artifacts_directory(state, &parent.id)).await?;
        tokio::fs::write(&path, serde_json::to_vec(&outputs)?).await?;
    }
    if matches!(result, Ok(Some(0))) {
        if spec.is_action_cacheable()
            && !adhoc.as_ref().is_some_and(|row| row.no_cache)
            && let Ok(action_key) =
                compute_job_action_key(state, &parent, environment_row, &spec).await
            && let Err(error) = crate::server::action_cache::record(
                state,
                &action_key,
                &environment,
                &spec.system,
                &parent.id,
                &spec.name,
                &outputs,
            )
            .await
        {
            tracing::warn!(%error, "recording action cache entry");
        }
        if spec.publish.is_some()
            && adhoc.is_none()
            && let Err(error) =
                crate::server::publishing::publish_job_artifacts(state, &parent, &spec).await
        {
            let _ = capture
                .append(format!("\n[cast: bank artifact publish failed: {error:#}]\n").into_bytes())
                .await;
            return Err(error);
        }
        for (event, data) in emits {
            let mut fields = serde_json::Map::new();
            fields.insert("job".into(), serde_json::json!(spec.name));
            fields.insert("job_id".into(), serde_json::json!(job_id));
            fields.insert("event".into(), serde_json::json!(event));
            fields.insert("data".into(), data);
            fields.insert("artifacts".into(), serde_json::to_value(&uploads.stored)?);
            crate::server::feed::append(state, &parent, "emit", fields).await?;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(attr: &str, status: &str) -> job::Model {
        job::Model {
            id: attr.into(),
            run_id: "run".into(),
            attr: attr.into(),
            system: "x86_64-linux".into(),
            drv_path: String::new(),
            outputs: serde_json::Value::Null,
            cache_status: "notBuilt".into(),
            status: status.into(),
            builder: None,
            started_at: None,
            finished_at: None,
            log_id: None,
            error: None,
            attempts: 0,
        }
    }

    #[test]
    fn queued_jobs_rotate_across_runs_after_the_last_served() {
        let job = |run: &str, name: &str| job::Model {
            run_id: run.into(),
            ..row(&format!("{JOB}::{run}-{name}"), "queued")
        };
        let runs = ["a".to_owned(), "b".to_owned(), "c".to_owned()];
        let queued = vec![
            job("a", "1"),
            job("a", "2"),
            job("a", "3"),
            job("b", "1"),
            job("c", "1"),
        ];
        let names = |ordered: Vec<job::Model>| -> Vec<String> {
            ordered
                .into_iter()
                .map(|job| job.id[6..].to_owned())
                .collect()
        };
        assert_eq!(
            names(rotate(&runs, queued.clone(), None)),
            ["a-1", "b-1", "c-1", "a-2", "a-3"]
        );
        assert_eq!(
            names(rotate(&runs, queued.clone(), Some("a"))),
            ["b-1", "c-1", "a-1", "a-2", "a-3"]
        );
        assert_eq!(
            names(rotate(&runs, queued, Some("gone"))),
            ["a-1", "b-1", "c-1", "a-2", "a-3"]
        );
    }

    fn spec(needs: &[&str], when: crate::server::core::jobs::When) -> JobSpec {
        JobSpec {
            name: "dependent".into(),
            desc: None,
            run: "true".into(),
            shell: None,
            auto_shell: false,
            packages: Vec::new(),
            system: "x86_64-linux".into(),
            timeout_seconds: 60,
            needs: needs.iter().map(|need| (*need).to_owned()).collect(),
            when,
            optional: false,
            inputs: Vec::new(),
            cacheable: None,
            artifacts: Vec::new(),
            secrets: Vec::new(),
            function: false,
            cache: None,
            cancel: true,
            concurrency: None,
            labels: Vec::new(),
            features: Vec::new(),
            network: true,
            resources: None,
            publish: None,
        }
    }

    #[test]
    fn infrastructure_errors_stay_recognisable_through_context() {
        let error = infrastructure(anyhow::anyhow!("ssh dropped")).context("running the job");
        assert!(error.downcast_ref::<Infrastructure>().is_some());
        assert!(format!("{error:#}").contains("ssh dropped"));
        let own = anyhow::anyhow!("job exited with code 3");
        assert!(own.downcast_ref::<Infrastructure>().is_none());
    }

    #[test]
    fn dependents_wait_run_or_skip_by_their_needs_and_when() {
        use crate::server::core::jobs::When;
        let running = [
            row("@job::build", "building"),
            row("static::pkg", "succeeded"),
        ];
        assert_eq!(
            readiness(&spec(&["build", "static"], When::Success), &running),
            Readiness::Waiting
        );
        let passed = [
            row("@job::build", "succeeded"),
            row("static::pkg", "cached"),
        ];
        assert_eq!(
            readiness(&spec(&["build", "static"], When::Success), &passed),
            Readiness::Run
        );
        let cached_job = [row("@job::build", "cached")];
        assert_eq!(
            readiness(&spec(&["build"], When::Success), &cached_job),
            Readiness::Run
        );
        assert!(matches!(
            readiness(&spec(&["build"], When::Failure), &cached_job),
            Readiness::Skip("unneeded", _)
        ));
        let failed = [
            row("@job::build", "failed"),
            row("static::pkg", "succeeded"),
        ];
        assert!(matches!(
            readiness(&spec(&["build", "static"], When::Success), &failed),
            Readiness::Skip("skipped", reason) if reason.contains("needs build failed")
        ));
        assert_eq!(
            readiness(&spec(&["build"], When::Failure), &failed),
            Readiness::Run
        );
        assert!(matches!(
            readiness(&spec(&["build"], When::Failure), &passed),
            Readiness::Skip("unneeded", _)
        ));
        assert_eq!(
            readiness(&spec(&["build"], When::Always), &failed),
            Readiness::Run
        );
        let broken_recipe = [row("static::pkg", "failed")];
        assert!(matches!(
            readiness(&spec(&["static"], When::Success), &broken_recipe),
            Readiness::Skip("skipped", _)
        ));
        assert_eq!(readiness(&spec(&[], When::Success), &[]), Readiness::Run);
    }

    #[tokio::test]
    async fn adhoc_runs_are_untrusted_and_never_select_trusted_workers() -> Result<()> {
        use crate::server::core::{
            builder::Builder,
            worker::{ExecutionMode, ProbeRequest, WorkerProfile},
        };
        use crate::server::database::entities::{adhoc_run, repo, worker_jobs, worker_policy};
        use sea_orm::IntoActiveModel;

        let dir = tempfile::tempdir()?;
        let mut config = crate::server::config::Config::default();
        config.state.path = dir.path().join("state");
        config.build.gc_roots = dir.path().join("roots");
        config.build.ssh_key_runtime_dir = dir.path().join("ssh");
        config.build.ssh_key_file = Some(dir.path().join("key"));
        config.build.probe_expression = Some(dir.path().join("probe.nix"));
        std::fs::write(dir.path().join("key"), "fixture credential")?;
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
            created_at: Set(0),
            ..Default::default()
        }
        .insert(&state.db)
        .await?;
        run::ActiveModel {
            id: Set("adhoc-untrusted".into()),
            repo_id: Set(crate::server::api::exec::ADHOC_REPO_ID.into()),
            branch: Set("adhoc/adhoc-untrusted".into()),
            commit: Set("a".repeat(40)),
            tree_hash: Set(None),
            status: Set("building".into()),
            priority: Set(10),
            created_at: Set(0),
            started_at: Set(None),
            finished_at: Set(None),
            eval_log_id: Set(None),
            config: Set(serde_json::json!({})),
            error: Set(None),
            ..Default::default()
        }
        .insert(&state.db)
        .await?;
        adhoc_run::ActiveModel {
            id: Set("adhoc-untrusted".into()),
            owner_sub: Set("alice".into()),
            project_key: Set("demo".into()),
            repo_hint_id: Set(None),
            targets_json: Set(r#"{"targets":["build"],"only":false}"#.into()),
            manifest_hash: Set("a".repeat(64)),
            system_override: Set(None),
            no_cache: Set(false),
            expires_at: Set(database::now() + 3_600_000),
        }
        .insert(&state.db)
        .await?;

        assert!(!crate::server::rules::trusted(&state, "adhoc-untrusted").await?);

        const HOST_KEY: &str =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let add_verified_worker =
            |state: AppState, name: &'static str, addr: &'static str, trusted: bool| async move {
                let machine: Builder = serde_json::from_value(serde_json::json!({
                    "name": name,
                    "address": addr,
                    "systems": ["x86_64-linux"],
                    "host_key": HOST_KEY,
                    "enabled": true,
                }))?;
                crate::server::builders::save(&state, machine).await?;
                let row = crate::server::workers::enqueue(
                    &state,
                    name,
                    ProbeRequest {
                        system: "x86_64-linux".into(),
                        native_system: "x86_64-linux".into(),
                        mode: ExecutionMode::Native,
                    },
                )
                .await?;
                let mut profile: WorkerProfile = serde_json::from_value(serde_json::json!({
                    "protocol": "cast-worker-v2",
                    "policy": "local-only",
                    "package_system": "x86_64-linux",
                    "nix_version": "2.31.4",
                    "cores": 1,
                    "max_jobs": 2,
                    "profile_id": ""
                }))?;
                profile.profile_id = profile.identity()?;
                let proof = serde_json::json!({
                    "probe_schema": 4,
                    "execution_verified": true,
                    "report": {
                        "schema_version": 1,
                        "nonce": row.generation,
                        "system": "x86_64-linux",
                        "bash_hosttype": "x86_64",
                        "build_cores": 1
                    },
                    "profile": profile
                });
                let builder_id = row.builder_id.clone();
                let mut active = row.into_active_model();
                active.status = Set("verified".into());
                active.verified_at = Set(Some(1));
                active.proof = Set(proof);
                active.update(&state.db).await?;
                worker_policy::ActiveModel {
                    id: Set(builder_id.clone()),
                    trusted: Set(trusted),
                    labels: Set(serde_json::json!([])),
                }
                .insert(&state.db)
                .await?;
                worker_jobs::ActiveModel {
                    id: Set(builder_id),
                    slots: Set(4),
                    probe: Set(Some(serde_json::json!({"ok": true, "at": database::now()}))),
                }
                .insert(&state.db)
                .await?;
                Ok::<_, anyhow::Error>(())
            };

        add_verified_worker(state.clone(), "trusted-w", "10.0.0.1", true).await?;

        let mut job_spec = spec(&[], crate::server::core::jobs::When::Success);
        job_spec.system = "x86_64-linux".into();
        job_spec.secrets = vec!["USER_SECRET".into()];
        let active = HashMap::new();
        let probing = Probing::default();

        let sel = select_worker(
            &state,
            &job_spec,
            false,
            true,
            false,
            None,
            &[],
            &active,
            &probing,
            None,
        )
        .await?;
        assert!(matches!(sel, Selection::Missing(_)));

        let sel = select_worker(
            &state,
            &job_spec,
            false,
            false,
            false,
            None,
            &[],
            &active,
            &probing,
            None,
        )
        .await?;
        assert!(
            matches!(sel, Selection::Missing(msg) if msg.contains("secrets are never granted"))
        );

        let sel = select_worker(
            &state,
            &job_spec,
            false,
            true,
            true,
            Some("trusted-w"),
            &[],
            &active,
            &probing,
            None,
        )
        .await?;
        match sel {
            Selection::Found(b) => assert_eq!(b.machine.name, "trusted-w"),
            Selection::Missing(msg) => {
                assert!(
                    msg.contains("installed from the Nix store"),
                    "unexpected missing reason: {msg}"
                );
            }
            Selection::Busy => panic!("unexpected Busy"),
        }

        add_verified_worker(state.clone(), "untrusted-w", "10.0.0.2", false).await?;
        let sel = select_worker(
            &state,
            &job_spec,
            false,
            true,
            false,
            None,
            &[],
            &active,
            &probing,
            None,
        )
        .await?;
        match sel {
            Selection::Found(b) => assert_eq!(b.machine.name, "untrusted-w"),
            Selection::Missing(msg) => {
                assert!(
                    msg.contains("installed from the Nix store"),
                    "unexpected missing reason: {msg}"
                );
            }
            Selection::Busy => panic!("unexpected Busy"),
        }

        let sel = select_worker(
            &state,
            &job_spec,
            false,
            true,
            false,
            Some("trusted-w"),
            &[],
            &active,
            &probing,
            None,
        )
        .await?;
        assert!(matches!(sel, Selection::Missing(msg) if msg.contains("trusted worker")));

        let sel = select_worker(
            &state,
            &job_spec,
            false,
            true,
            false,
            Some("untrusted-w"),
            &[],
            &active,
            &probing,
            None,
        )
        .await?;
        match sel {
            Selection::Found(b) => assert_eq!(b.machine.name, "untrusted-w"),
            Selection::Missing(msg) => {
                assert!(
                    msg.contains("installed from the Nix store"),
                    "unexpected missing reason: {msg}"
                );
            }
            Selection::Busy => panic!("unexpected Busy"),
        }

        let sel = select_worker(
            &state,
            &job_spec,
            false,
            true,
            false,
            Some("untrusted-w"),
            &["gpu".into()],
            &active,
            &probing,
            None,
        )
        .await?;
        assert!(matches!(sel, Selection::Missing(msg) if msg.contains("missing required labels")));
        Ok(())
    }
}
