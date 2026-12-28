use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    io::Write,
    path::{Component, Path, PathBuf},
    process::Stdio,
};

use anyhow::{Context, Result, bail, ensure};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path as ApiPath, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest;
use tokio::sync::mpsc;

use super::ApiError;
use crate::server::{
    AppState, access,
    access::Identity,
    cas::{self, TreeManifest},
    core::{
        jobs::{Cache, DEFAULT_TIMEOUT_SECONDS, JobSpec, Resources, When},
        recipes::RunContext,
        repo_config::RepoConfig,
    },
    database::{
        self,
        entities::{adhoc_run, builder, job, repo, run, run_context},
    },
    token::Permission,
};

pub const ADHOC_REPO_ID: &str = "_adhoc";
pub const ADHOC_REPO_OWNER: &str = "_adhoc";
pub const ADHOC_REPO_NAME: &str = "exec";

pub fn routes(max_upload_bytes: usize) -> Router<AppState> {
    let upload = Router::new()
        .route("/api/v1/cas/upload", post(cas_upload))
        .layer(DefaultBodyLimit::max(max_upload_bytes));

    Router::new()
        .route("/api/v1/cas/missing", post(cas_missing))
        .route("/api/v1/exec", post(submit_exec))
        .route("/api/v1/jobs/{id}/nar", get(job_nar))
        .merge(upload)
}

#[derive(Deserialize)]
struct MissingRequest {
    hashes: Vec<String>,
}

#[derive(Serialize)]
struct MissingResponse {
    missing: Vec<String>,
}

async fn cas_missing(
    State(state): State<AppState>,
    identity: Identity,
    Json(body): Json<MissingRequest>,
) -> Result<Json<MissingResponse>, ApiError> {
    if !state.config.exec.enabled {
        return Err(ApiError::Forbidden);
    }
    access::require_cas(&identity).await?;
    if body.hashes.len() > cas::MAX_MANIFEST_ENTRIES {
        return Err(ApiError::BadRequest("too many hashes in request".into()));
    }
    let missing = cas::find_missing_with_s3(
        &state.db,
        &state.config.state.path,
        state.s3.as_deref(),
        &body.hashes,
    )
    .await
    .map_err(|e| ApiError::BadRequest(format!("{e:#}")))?;
    Ok(Json(MissingResponse { missing }))
}

async fn cas_upload(
    State(state): State<AppState>,
    identity: Identity,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    if !state.config.exec.enabled {
        return Err(ApiError::Forbidden);
    }
    access::require_cas(&identity).await?;
    let _permit = state
        .cas_uploads
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::TooManyRequests)?;
    let (stored, bytes) = cas::store_batch(&state, body)
        .await
        .map_err(|e| ApiError::BadRequest(format!("{e:#}")))?;
    Ok(Json(json!({ "stored": stored, "bytes": bytes })))
}

fn default_network() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InlineExecSpec {
    pub run: String,
    #[serde(default)]
    pub shell: Option<String>,
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub cache_key: Option<String>,
    #[serde(default)]
    pub cache_paths: Vec<String>,
    #[serde(default)]
    pub artifacts: Vec<String>,
    #[serde(default = "default_network")]
    pub network: bool,
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
    #[serde(default)]
    pub resources: Option<Resources>,
}

impl InlineExecSpec {
    pub fn to_job_spec(
        &self,
        system: &str,
        labels: &[String],
        secrets: &[String],
        project_key: &str,
    ) -> Result<JobSpec> {
        let cache = if self.cache_paths.is_empty() {
            None
        } else {
            let key = match &self.cache_key {
                Some(key) if !key.trim().is_empty() => key.clone(),
                _ => {
                    let digest = sha2::Sha256::digest(
                        format!("{project_key}\0{system}\0{}", self.cache_paths.join("\0"))
                            .as_bytes(),
                    );
                    format!("exec-{}", &hex::encode(digest)[..16])
                }
            };
            Some(Cache {
                key,
                paths: self.cache_paths.clone(),
            })
        };
        let auto_shell = self.shell.is_none() && self.packages.is_empty();
        let spec = JobSpec {
            name: "exec".into(),
            desc: None,
            run: self.run.clone(),
            shell: self.shell.clone(),
            auto_shell,
            packages: self.packages.clone(),
            system: system.to_owned(),
            timeout_seconds: self.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT_SECONDS),
            needs: Vec::new(),
            when: When::Success,
            optional: false,
            inputs: Vec::new(),
            cacheable: Some(false),
            artifacts: self.artifacts.clone(),
            secrets: secrets.to_vec(),
            function: false,
            cache,
            cancel: true,
            concurrency: None,
            labels: labels.to_vec(),
            features: Vec::new(),
            network: self.network,
            resources: self.resources.clone(),
            publish: None,
        };
        spec.validate()?;
        Ok(spec)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct AdhocPayload {
    #[serde(default)]
    pub targets: Vec<String>,
    #[serde(default)]
    pub only: bool,
    #[serde(default)]
    pub builder: Option<String>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub allow_trusted: bool,
    #[serde(default)]
    pub inline: Option<InlineExecSpec>,
}

pub(crate) fn parse_adhoc_payload(raw: &str) -> Result<AdhocPayload> {
    serde_json::from_str(raw).context("parsing ad-hoc exec payload")
}

pub(crate) fn build_inline_config(
    payload: &AdhocPayload,
    system: &str,
    secret_names: &[String],
    project_key: &str,
) -> Result<RepoConfig> {
    let inline = payload
        .inline
        .as_ref()
        .context("ad-hoc payload has no inline job")?;
    let job = inline.to_job_spec(system, &payload.labels, secret_names, project_key)?;
    Ok(RepoConfig {
        recipes: Some(Vec::new()),
        jobs: Some(vec![job]),
        ..Default::default()
    })
}

#[derive(Deserialize)]
pub struct ExecRequest {
    pub manifest: TreeManifest,
    #[serde(default)]
    pub targets: Vec<String>,
    #[serde(default)]
    pub system: Option<String>,
    #[serde(default)]
    pub builder: Option<String>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub inline: Option<InlineExecSpec>,
    #[serde(default)]
    pub repo_hint: Option<String>,
    #[serde(default)]
    pub project_key: Option<String>,
    #[serde(default)]
    pub inputs: BTreeMap<String, String>,
    #[serde(default)]
    pub secrets: BTreeMap<String, String>,
    #[serde(default)]
    pub only: bool,
    #[serde(default)]
    pub no_cache: bool,
}

async fn ensure_adhoc_repo(state: &AppState) -> Result<String, ApiError> {
    if repo::Entity::find_by_id(ADHOC_REPO_ID)
        .one(&state.db)
        .await?
        .is_some()
    {
        return Ok(ADHOC_REPO_ID.to_owned());
    }
    let _ = repo::ActiveModel {
        id: Set(ADHOC_REPO_ID.to_owned()),
        url: Set("adhoc://local".into()),
        owner: Set(ADHOC_REPO_OWNER.to_owned()),
        name: Set(ADHOC_REPO_NAME.to_owned()),
        default_branch: Set("adhoc".into()),
        enabled: Set(false),
        poll_interval: Set(0),
        credentials_ref: Set(None),
        added_by: Set("system".into()),
        created_at: Set(database::now()),
        ..Default::default()
    }
    .insert(&state.db)
    .await;
    Ok(ADHOC_REPO_ID.to_owned())
}

async fn submit_exec(
    State(state): State<AppState>,
    identity: Identity,
    Json(mut body): Json<ExecRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    if !state.config.exec.enabled {
        return Err(ApiError::Forbidden);
    }
    access::require_exec(&identity, body.repo_hint.as_deref()).await?;

    let has_targets = !body.targets.is_empty();
    let has_inline = body.inline.is_some();
    if has_targets == has_inline {
        return Err(ApiError::BadRequest(
            "exec requires either 1 to 64 targets or an inline command, not both".into(),
        ));
    }
    if body.targets.len() > 64 {
        return Err(ApiError::BadRequest("exec requires 1 to 64 targets".into()));
    }
    for target in &body.targets {
        crate::server::core::repo_config::validate_recipe_name(target)
            .map_err(|e| ApiError::BadRequest(format!("invalid target {target:?}: {e:#}")))?;
    }
    if body.labels.len() > 16 {
        return Err(ApiError::BadRequest(
            "at most 16 worker labels are allowed".into(),
        ));
    }
    for label in &body.labels {
        crate::server::core::builder::validate_word(label)
            .map_err(|e| ApiError::BadRequest(format!("invalid label {label:?}: {e:#}")))?;
    }
    if let Some(sys) = &body.system {
        crate::server::core::builder::validate_word(sys)
            .map_err(|e| ApiError::BadRequest(format!("invalid system {sys:?}: {e:#}")))?;
    }
    if body.secrets.len() > 32 {
        return Err(ApiError::BadRequest(
            "at most 32 ephemeral secrets are allowed".into(),
        ));
    }
    for (name, value) in &body.secrets {
        crate::server::secrets::validate_name(name)
            .map_err(|e| ApiError::BadRequest(format!("invalid secret name {name:?}: {e:#}")))?;
        if value.len() > 64 * 1024 {
            return Err(ApiError::BadRequest(format!(
                "secret {name} exceeds 64 KiB"
            )));
        }
    }

    let mut resolved_system = body.system.clone();
    if let Some(ref builder_name) = body.builder {
        crate::server::core::builder::validate_word(builder_name).map_err(|e| {
            ApiError::BadRequest(format!("invalid builder {builder_name:?}: {e:#}"))
        })?;
        let Some(row) = builder::Entity::find()
            .filter(builder::Column::Name.eq(builder_name))
            .one(&state.db)
            .await?
        else {
            return Err(ApiError::NotFound);
        };
        if !row.enabled {
            return Err(ApiError::BadRequest(format!(
                "builder {builder_name} is disabled"
            )));
        }
        if row.draining {
            return Err(ApiError::BadRequest(format!(
                "builder {builder_name} is draining"
            )));
        }
        let policy = crate::server::secrets::policy(&state, builder_name).await?;
        let trusted_worker = policy.as_ref().is_some_and(|p| p.trusted);
        if trusted_worker && !identity.admin {
            return Err(ApiError::Forbidden);
        }
        let bindings = crate::server::workers::bindings(&state).await?;
        let Some(binding) = bindings
            .into_iter()
            .find(|b| b.machine.name == *builder_name)
        else {
            return Err(ApiError::BadRequest(format!(
                "builder {builder_name} has no verified execution capability; probe it first"
            )));
        };
        if has_inline && binding.profile.jobs.is_none() {
            return Err(ApiError::BadRequest(format!(
                "builder {builder_name} does not have jobs enabled"
            )));
        }
        match &resolved_system {
            None => {
                resolved_system = Some(binding.profile.package_system.clone());
            }
            Some(sys) if has_inline && sys != &binding.profile.package_system => {
                return Err(ApiError::BadRequest(format!(
                    "builder {builder_name} runs jobs on {}, not {sys}",
                    binding.profile.package_system
                )));
            }
            Some(sys) if !binding.machine.systems.contains(sys) => {
                return Err(ApiError::BadRequest(format!(
                    "builder {builder_name} does not serve system {sys}"
                )));
            }
            Some(_) => {}
        }
    }

    let project_key = body
        .project_key
        .as_deref()
        .filter(|k| !k.is_empty() && k.len() <= 128 && !k.chars().any(char::is_control))
        .unwrap_or("default")
        .to_owned();

    if let Some(ref inline) = body.inline {
        let sys = resolved_system
            .clone()
            .unwrap_or_else(crate::server::core::recipes::native_system);
        let secret_names: Vec<String> = body.secrets.keys().cloned().collect();
        inline
            .to_job_spec(&sys, &body.labels, &secret_names, &project_key)
            .map_err(|e| ApiError::BadRequest(format!("invalid inline job: {e:#}")))?;
    }

    body.manifest
        .normalize_and_validate()
        .map_err(|e| ApiError::BadRequest(format!("{e:#}")))?;
    cas::verify_manifest_blobs_with_s3(
        &state.db,
        &state.config.state.path,
        state.s3.as_deref(),
        &body.manifest,
    )
    .await
    .map_err(|e| ApiError::BadRequest(format!("{e:#}")))?;

    let manifest_hash = body
        .manifest
        .manifest_hash()
        .map_err(|e| ApiError::BadRequest(format!("{e:#}")))?;

    let (repo_id, repo_hint_id) = if let Some(hint) = &body.repo_hint {
        let Some((owner, name)) = hint.rsplit_once('/') else {
            return Err(ApiError::BadRequest("repo_hint must be OWNER/NAME".into()));
        };
        if crate::server::core::api::validate_repo_owner(owner).is_err()
            || crate::server::core::api::validate_repo_component(name).is_err()
        {
            return Err(ApiError::BadRequest("invalid repo_hint".into()));
        }
        if !identity.allows(Some(hint), Permission::Read)
            && !identity.allows(Some(hint), Permission::Exec)
        {
            return Err(ApiError::Forbidden);
        }
        if owner == ADHOC_REPO_OWNER || owner.starts_with(&format!("{ADHOC_REPO_OWNER}/")) {
            return Err(ApiError::NotFound);
        }
        let found = database::find_repo(&state.db, owner, name)
            .await?
            .ok_or(ApiError::NotFound)?;
        if found.id == ADHOC_REPO_ID {
            return Err(ApiError::NotFound);
        }
        let hint_id = found.id.clone();
        (ensure_adhoc_repo(&state).await?, Some(hint_id))
    } else {
        (ensure_adhoc_repo(&state).await?, None)
    };

    let run_id = uuid::Uuid::new_v4().to_string();
    cas::save_run_manifest(&state.config.state.path, &run_id, &body.manifest)
        .map_err(ApiError::Internal)?;

    let now = database::now();
    let expires_at = now
        .saturating_add(i64::try_from(state.config.exec.adhoc_age.as_millis()).unwrap_or(i64::MAX));
    let payload = AdhocPayload {
        targets: body.targets,
        only: body.only,
        builder: body.builder,
        labels: body.labels,
        allow_trusted: identity.admin,
        inline: body.inline,
    };
    let targets_json = serde_json::to_string(&payload).map_err(|e| ApiError::Internal(e.into()))?;

    run::ActiveModel {
        id: Set(run_id.clone()),
        repo_id: Set(repo_id),
        branch: Set(format!("adhoc/{run_id}")),
        commit: Set(manifest_hash.clone()),
        tree_hash: Set(Some(manifest_hash.clone())),
        status: Set("queued".into()),
        priority: Set(state.config.exec.priority),
        created_at: Set(now),
        started_at: Set(None),
        finished_at: Set(None),
        eval_log_id: Set(None),
        config: Set(json!({})),
        error: Set(None),
        ..Default::default()
    }
    .insert(&state.db)
    .await?;

    adhoc_run::ActiveModel {
        id: Set(run_id.clone()),
        owner_sub: Set(identity.sub.clone()),
        project_key: Set(project_key),
        repo_hint_id: Set(repo_hint_id),
        targets_json: Set(targets_json),
        manifest_hash: Set(manifest_hash.clone()),
        system_override: Set(resolved_system),
        no_cache: Set(body.no_cache),
        expires_at: Set(expires_at),
    }
    .insert(&state.db)
    .await?;

    let context = RunContext {
        branch: "adhoc".into(),
        commit: manifest_hash.clone(),
        default_branch: "main".into(),
        event: "exec".into(),
        inputs: body.inputs,
        ..Default::default()
    };
    run_context::ActiveModel {
        id: Set(run_id.clone()),
        context: Set(serde_json::to_value(&context).map_err(|e| ApiError::Internal(e.into()))?),
    }
    .insert(&state.db)
    .await?;

    if !body.secrets.is_empty()
        && let Ok(mut map) = state.ephemeral_secrets.lock()
    {
        map.insert(run_id.clone(), body.secrets);
    }

    state.dispatch.notify_one();

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "run_id": run_id,
            "status": "queued",
            "manifest_hash": manifest_hash,
        })),
    ))
}

/// Checks whether `identity` may access `run_id` when it is an ad-hoc run.
pub(crate) async fn check_adhoc_access(
    state: &AppState,
    identity: &Identity,
    run_id: &str,
) -> Result<bool, ApiError> {
    let Some(adhoc) = adhoc_run::Entity::find_by_id(run_id)
        .one(&state.reader)
        .await?
    else {
        return Ok(false);
    };
    if !identity.signed_in() {
        return Err(ApiError::NotFound);
    }
    if identity.admin || identity.sub == adhoc.owner_sub {
        return Ok(true);
    }
    Err(ApiError::NotFound)
}

#[derive(Deserialize)]
struct NarQuery {
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    output: Option<String>,
}

struct ChannelWriter {
    tx: mpsc::Sender<Result<Vec<u8>, std::io::Error>>,
    buf: Vec<u8>,
}

impl ChannelWriter {
    fn new(tx: mpsc::Sender<Result<Vec<u8>, std::io::Error>>) -> Self {
        Self {
            tx,
            buf: Vec::with_capacity(64 * 1024),
        }
    }

    fn flush_buf(&mut self) -> std::io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(64 * 1024));
        self.tx
            .blocking_send(Ok(chunk))
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "client disconnected"))
    }
}

impl Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= 64 * 1024 {
            self.flush_buf()?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.flush_buf()
    }
}

const MAX_SYMLINK_HOPS: usize = 40;
const MAX_STORE_WALK_DEPTH: usize = 256;
const MAX_STORE_WALK_ENTRIES: usize = 200_000;

fn validate_store_symlink(canonical_root: &Path, rel: &Path, target: &Path) -> Result<()> {
    ensure!(
        !target.is_absolute(),
        "refusing symlink pointing outside store path: {} -> {}",
        rel.display(),
        target.display()
    );
    let mut current = canonical_root.to_path_buf();
    if let Some(parent) = rel.parent() {
        current.push(parent);
    }
    let mut pending: VecDeque<PathBuf> = target
        .components()
        .map(|c| PathBuf::from(c.as_os_str()))
        .collect();
    let mut hops = 0usize;
    while let Some(part) = pending.pop_front() {
        let Some(comp) = part.components().next() else {
            continue;
        };
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                ensure!(
                    current != canonical_root && current.pop(),
                    "refusing symlink escaping store path: {} -> {}",
                    rel.display(),
                    target.display()
                );
                ensure!(
                    current.starts_with(canonical_root),
                    "refusing symlink escaping store path: {} -> {}",
                    rel.display(),
                    target.display()
                );
            }
            Component::Normal(name) => {
                current.push(name);
                if let Ok(meta) = std::fs::symlink_metadata(&current)
                    && meta.file_type().is_symlink()
                {
                    hops += 1;
                    ensure!(
                        hops <= MAX_SYMLINK_HOPS,
                        "refusing symlink cycle while validating {} -> {}",
                        rel.display(),
                        target.display()
                    );
                    let next_target = std::fs::read_link(&current)?;
                    ensure!(
                        !next_target.is_absolute(),
                        "refusing chained absolute symlink target {} -> {}",
                        rel.display(),
                        next_target.display()
                    );
                    current.pop();
                    let next_parts: Vec<PathBuf> = next_target
                        .components()
                        .map(|c| PathBuf::from(c.as_os_str()))
                        .collect();
                    for item in next_parts.into_iter().rev() {
                        pending.push_front(item);
                    }
                }
            }
            _ => bail!("refusing unsafe symlink target {}", target.display()),
        }
    }
    ensure!(
        current.starts_with(canonical_root),
        "refusing symlink escaping store path: {} -> {}",
        rel.display(),
        target.display()
    );
    if let Ok(real) = std::fs::canonicalize(&current) {
        ensure!(
            real.starts_with(canonical_root),
            "refusing symlink resolving outside store path: {} -> {}",
            rel.display(),
            target.display()
        );
    }
    Ok(())
}

fn walk_store_dir<F>(canonical_root: &Path, dir: &Path, visit: &mut F) -> Result<()>
where
    F: FnMut(&Path, &Path, &std::fs::Metadata) -> Result<()>,
{
    walk_store_dir_with_limits(
        canonical_root,
        dir,
        MAX_STORE_WALK_DEPTH,
        MAX_STORE_WALK_ENTRIES,
        visit,
    )
}

fn walk_store_dir_with_limits<F>(
    canonical_root: &Path,
    dir: &Path,
    max_depth: usize,
    max_entries: usize,
    visit: &mut F,
) -> Result<()>
where
    F: FnMut(&Path, &Path, &std::fs::Metadata) -> Result<()>,
{
    let mut stack: Vec<(PathBuf, usize)> = Vec::new();
    let mut root_entries: Vec<PathBuf> = std::fs::read_dir(dir)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<_>>()?;
    root_entries.sort();
    for path in root_entries.into_iter().rev() {
        stack.push((path, 1));
    }

    let mut visited = 0usize;
    while let Some((path, depth)) = stack.pop() {
        ensure!(
            depth <= max_depth,
            "store path exceeds maximum directory depth ({max_depth})"
        );
        visited += 1;
        ensure!(
            visited <= max_entries,
            "store path exceeds maximum entry count ({max_entries})"
        );
        let rel = path.strip_prefix(canonical_root)?;
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            let target = std::fs::read_link(&path)?;
            validate_store_symlink(canonical_root, rel, &target)?;
            visit(&path, rel, &meta)?;
        } else if meta.is_dir() {
            visit(&path, rel, &meta)?;
            let mut children: Vec<PathBuf> = std::fs::read_dir(&path)?
                .map(|entry| entry.map(|e| e.path()))
                .collect::<std::io::Result<_>>()?;
            if !children.is_empty() {
                ensure!(
                    depth < max_depth,
                    "store path exceeds maximum directory depth ({max_depth})"
                );
                children.sort();
                for child in children.into_iter().rev() {
                    stack.push((child, depth + 1));
                }
            }
        } else if meta.is_file() {
            visit(&path, rel, &meta)?;
        } else {
            bail!("refusing special file in store path: {}", rel.display());
        }
    }
    Ok(())
}

/// Validates that `store_path` contains no symlinks escaping itself and no special files.
pub fn verify_store_tree_safely(store_path: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(store_path)?;
    ensure!(
        !meta.file_type().is_symlink(),
        "refusing symlink store root"
    );
    let canonical_root = std::fs::canonicalize(store_path)?;
    if meta.is_dir() {
        walk_store_dir(&canonical_root, &canonical_root, &mut |_, _, _| Ok(()))?;
    } else if !meta.is_file() {
        bail!("refusing non-regular store path");
    }
    Ok(())
}

/// Writes `store_path` as a tar stream without dereferencing symlinks or allowing escapes.
pub fn write_store_tar_safely<W: Write>(store_path: &Path, writer: W) -> Result<()> {
    let meta = std::fs::symlink_metadata(store_path)?;
    ensure!(
        !meta.file_type().is_symlink(),
        "refusing symlink store root"
    );
    let canonical_root = std::fs::canonicalize(store_path)?;
    let mut builder = tar::Builder::new(writer);
    builder.follow_symlinks(false);
    if meta.is_dir() {
        walk_store_dir(&canonical_root, &canonical_root, &mut |path, rel, m| {
            if m.is_dir() {
                builder.append_dir(rel, path)?;
            } else {
                builder.append_path_with_name(path, rel)?;
            }
            Ok(())
        })?;
    } else if meta.is_file() {
        let name = store_path.file_name().context("store file name")?;
        builder.append_path_with_name(&canonical_root, name)?;
    } else {
        bail!("refusing non-regular store path");
    }
    builder.finish()?;
    Ok(())
}

async fn resolve_job_output(
    state: &AppState,
    row: &job::Model,
    requested: Option<&str>,
    output_name: &str,
) -> Result<Option<String>, ApiError> {
    if let Some(map) = row.outputs.as_object() {
        let found = map
            .get(output_name)
            .and_then(Value::as_str)
            .or_else(|| {
                requested
                    .is_none()
                    .then(|| map.values().next().and_then(Value::as_str))
                    .flatten()
            })
            .map(str::to_owned);
        return Ok(found);
    }
    let named = crate::server::ci::named_outputs(state, row)
        .await
        .map_err(ApiError::Internal)?;
    let found = named
        .get(output_name)
        .and_then(Value::as_str)
        .or_else(|| {
            requested
                .is_none()
                .then(|| {
                    named
                        .as_object()
                        .and_then(|map| map.values().next())
                        .and_then(Value::as_str)
                })
                .flatten()
        })
        .map(str::to_owned)
        .or_else(|| {
            requested
                .is_none()
                .then(|| {
                    crate::server::scheduler::output_paths(&row.outputs)
                        .into_iter()
                        .next()
                })
                .flatten()
        });
    Ok(found)
}

async fn job_nar(
    State(state): State<AppState>,
    identity: Identity,
    ApiPath(id): ApiPath<String>,
    Query(query): Query<NarQuery>,
) -> Result<Response, ApiError> {
    let row = job::Entity::find_by_id(&id)
        .one(&state.reader)
        .await?
        .ok_or(ApiError::NotFound)?;

    let is_adhoc = check_adhoc_access(&state, &identity, &row.run_id).await?;
    if !is_adhoc {
        let parent = run::Entity::find_by_id(&row.run_id)
            .one(&state.reader)
            .await?
            .ok_or(ApiError::NotFound)?;
        let repository = repo::Entity::find_by_id(&parent.repo_id)
            .one(&state.reader)
            .await?
            .ok_or(ApiError::NotFound)?;
        let repo_slug = format!("{}/{}", repository.owner, repository.name);
        access::require(&identity, &state, Some(&repo_slug), Permission::Read).await?;
    }

    if !matches!(row.status.as_str(), "succeeded" | "cached") {
        return Err(ApiError::BadRequest(
            "job has no built output available".into(),
        ));
    }

    let output_name = query.output.as_deref().unwrap_or("out");
    let store_path = resolve_job_output(&state, &row, query.output.as_deref(), output_name)
        .await?
        .ok_or(ApiError::NotFound)?;

    crate::server::core::eval::validate_store_path(&store_path).map_err(|_| ApiError::NotFound)?;
    let meta = tokio::fs::symlink_metadata(&store_path)
        .await
        .map_err(|_| ApiError::NotFound)?;
    if meta.file_type().is_symlink() {
        return Err(ApiError::NotFound);
    }

    let permit = super::logs::permit(&state, &identity)?;
    let format = query.format.as_deref().unwrap_or("tar");
    match format {
        "tar" => {
            let check_path = PathBuf::from(&store_path);
            tokio::task::spawn_blocking(move || verify_store_tree_safely(&check_path))
                .await
                .map_err(|e| ApiError::Internal(e.into()))?
                .map_err(|e| ApiError::BadRequest(format!("{e:#}")))?;

            let (tx, mut rx) = mpsc::channel::<Result<Vec<u8>, std::io::Error>>(8);
            let path = PathBuf::from(store_path);
            tokio::task::spawn_blocking(move || {
                let mut writer = ChannelWriter::new(tx.clone());
                let res = write_store_tar_safely(&path, &mut writer).and_then(|()| {
                    writer.flush()?;
                    Ok(())
                });
                if let Err(err) = res {
                    let _ = tx.blocking_send(Err(std::io::Error::other(format!("{err:#}"))));
                }
            });

            let stream = async_stream::stream! {
                let _permit = permit;
                while let Some(chunk) = rx.recv().await {
                    yield chunk;
                }
            };
            Ok((
                [
                    (header::CONTENT_TYPE, "application/x-tar"),
                    (header::CACHE_CONTROL, "no-store"),
                ],
                Body::from_stream(stream),
            )
                .into_response())
        }
        "nar" => {
            let (tx, mut rx) = mpsc::channel::<Result<Vec<u8>, std::io::Error>>(8);
            let path = store_path.clone();
            tokio::task::spawn_blocking(move || {
                let run = || -> Result<()> {
                    let mut child = std::process::Command::new("nix-store")
                        .args(["--dump", &path])
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .spawn()
                        .context("spawning nix-store --dump")?;
                    let mut stdout = child.stdout.take().context("nix-store stdout")?;
                    let mut stderr = child.stderr.take().context("nix-store stderr")?;
                    let stderr_reader = std::thread::spawn(move || -> Vec<u8> {
                        use std::io::Read;
                        let mut buf = Vec::new();
                        let _ = (&mut stderr).take(64 * 1024).read_to_end(&mut buf);
                        let _ = std::io::copy(&mut stderr, &mut std::io::sink());
                        buf
                    });
                    let mut encoder = zstd::stream::Encoder::new(ChannelWriter::new(tx.clone()), 3)
                        .context("initializing zstd encoder")?;
                    let copy_res = std::io::copy(&mut stdout, &mut encoder);
                    let finish_res = encoder.finish().and_then(|mut w| w.flush());
                    if copy_res.is_err() || finish_res.is_err() {
                        let _ = child.kill();
                    }
                    let status = child.wait()?;
                    let stderr_bytes = stderr_reader.join().unwrap_or_default();
                    copy_res?;
                    finish_res?;
                    ensure!(
                        status.success(),
                        "nix-store --dump failed: {}",
                        String::from_utf8_lossy(&stderr_bytes).trim()
                    );
                    Ok(())
                };
                if let Err(err) = run() {
                    let _ = tx.blocking_send(Err(std::io::Error::other(format!("{err:#}"))));
                }
            });

            let stream = async_stream::stream! {
                let _permit = permit;
                while let Some(chunk) = rx.recv().await {
                    yield chunk;
                }
            };
            Ok((
                [
                    (header::CONTENT_TYPE, "application/x-nix-nar+zstd"),
                    (header::CACHE_CONTROL, "no-store"),
                ],
                Body::from_stream(stream),
            )
                .into_response())
        }
        other => Err(ApiError::BadRequest(format!(
            "unsupported format {other:?}; expected 'tar' or 'nar'"
        ))),
    }
}

/// Filters `config.jobs` and `config.recipes` down to the transitive `needs` closure of `targets`.
pub(crate) fn filter_config_for_targets(
    config: &mut RepoConfig,
    targets: &[String],
    only: bool,
    system_override: Option<&str>,
) -> Result<()> {
    let all_jobs = config.jobs.clone().unwrap_or_default();
    let all_recipes = config.recipes.clone().unwrap_or_default();
    let job_names: HashSet<&str> = all_jobs.iter().map(|j| j.name.as_str()).collect();
    let recipe_names: HashSet<&str> = all_recipes.iter().map(|r| r.name.as_str()).collect();

    let mut needed_jobs = HashSet::<String>::new();
    let mut needed_recipes = HashSet::<String>::new();

    fn visit<'a>(
        name: &'a str,
        only: bool,
        all_jobs: &'a [crate::server::core::jobs::JobSpec],
        job_names: &HashSet<&str>,
        recipe_names: &HashSet<&str>,
        needed_jobs: &mut HashSet<String>,
        needed_recipes: &mut HashSet<String>,
    ) -> Result<()> {
        if job_names.contains(name) {
            if !needed_jobs.insert(name.to_owned()) {
                return Ok(());
            }
            if !only && let Some(spec) = all_jobs.iter().find(|j| j.name == name) {
                for dep in &spec.needs {
                    visit(
                        dep,
                        false,
                        all_jobs,
                        job_names,
                        recipe_names,
                        needed_jobs,
                        needed_recipes,
                    )?;
                }
            }
            return Ok(());
        }
        if recipe_names.contains(name) {
            needed_recipes.insert(name.to_owned());
            return Ok(());
        }
        anyhow::bail!("no job or recipe named {name:?} in .cast.lua");
    }

    for target in targets {
        visit(
            target,
            only,
            &all_jobs,
            &job_names,
            &recipe_names,
            &mut needed_jobs,
            &mut needed_recipes,
        )?;
    }

    let mut filtered_jobs: Vec<_> = all_jobs
        .into_iter()
        .filter(|j| needed_jobs.contains(&j.name))
        .collect();
    if let Some(sys) = system_override {
        for job in &mut filtered_jobs {
            job.system = sys.to_owned();
        }
    }
    let filtered_recipes: Vec<_> = all_recipes
        .into_iter()
        .filter(|r| needed_recipes.contains(&r.name))
        .collect();

    config.jobs = (!filtered_jobs.is_empty()).then_some(filtered_jobs);
    config.recipes = Some(filtered_recipes);
    ensure!(
        config.jobs.is_some() || config.recipes.as_ref().is_some_and(|r| !r.is_empty()),
        "selected targets resolved to no jobs or recipes"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_tar_rejects_escaping_symlinks_and_preserves_internal_symlinks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir_all(dir.path().join("bin"))?;
        std::fs::create_dir_all(dir.path().join("lib"))?;
        std::fs::write(dir.path().join("lib/data.txt"), b"hello")?;
        std::os::unix::fs::symlink("../lib/data.txt", dir.path().join("bin/link"))?;

        verify_store_tree_safely(dir.path())?;
        let mut out = Vec::new();
        write_store_tar_safely(dir.path(), &mut out)?;
        let mut archive = tar::Archive::new(out.as_slice());
        let mut saw_symlink = false;
        for entry in archive.entries()? {
            let entry = entry?;
            if entry.path()? == Path::new("bin/link") {
                assert_eq!(entry.header().entry_type(), tar::EntryType::Symlink);
                saw_symlink = true;
            }
        }
        assert!(
            saw_symlink,
            "internal symlink should be archived as symlink"
        );

        let escape_dir = tempfile::tempdir()?;
        std::os::unix::fs::symlink("../../../etc/passwd", escape_dir.path().join("escape"))?;
        assert!(verify_store_tree_safely(escape_dir.path()).is_err());
        assert!(write_store_tar_safely(escape_dir.path(), &mut Vec::new()).is_err());

        let abs_dir = tempfile::tempdir()?;
        std::os::unix::fs::symlink("/etc/passwd", abs_dir.path().join("abs"))?;
        assert!(verify_store_tree_safely(abs_dir.path()).is_err());

        let chained_dir = tempfile::tempdir()?;
        std::fs::create_dir_all(chained_dir.path().join("a/b/c"))?;
        std::os::unix::fs::symlink("../../..", chained_dir.path().join("a/b/c/d"))?;
        std::os::unix::fs::symlink(
            "a/b/c/d/../../../../etc/passwd",
            chained_dir.path().join("escape"),
        )?;
        assert!(verify_store_tree_safely(chained_dir.path()).is_err());
        assert!(write_store_tar_safely(chained_dir.path(), &mut Vec::new()).is_err());

        let cycle_dir = tempfile::tempdir()?;
        std::os::unix::fs::symlink("b", cycle_dir.path().join("a"))?;
        std::os::unix::fs::symlink("a", cycle_dir.path().join("b"))?;
        assert!(verify_store_tree_safely(cycle_dir.path()).is_err());

        let deep_dir = tempfile::tempdir()?;
        std::fs::create_dir_all(deep_dir.path().join("d1/d2/d3"))?;
        std::fs::write(deep_dir.path().join("d1/d2/d3/f.txt"), b"x")?;
        let canonical = std::fs::canonicalize(deep_dir.path())?;
        assert!(
            walk_store_dir_with_limits(&canonical, &canonical, 2, 100, &mut |_, _, _| Ok(()))
                .is_err()
        );
        assert!(
            walk_store_dir_with_limits(&canonical, &canonical, 10, 2, &mut |_, _, _| Ok(()))
                .is_err()
        );
        Ok(())
    }
}
