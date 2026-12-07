use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::server::core::{cgroup::Cgroup, eval::EvalSettings, repo_config::RepoConfig};
use anyhow::{Context, Result, ensure};
use sea_orm::{EntityTrait, Set, sea_query::OnConflict};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::server::{
    AppState,
    database::entities::{run, run_lock},
    logs::LiveLog,
};

const LOCK_BYTES: usize = 16 * 1024 * 1024;

pub struct Locks {
    _directory: tempfile::TempDir,
    pub overrides: HashMap<Option<String>, PathBuf>,
    pub digests: HashMap<Option<String>, String>,
}

fn plans(config: &RepoConfig) -> Vec<(Option<String>, RepoConfig)> {
    let mut plans: Vec<_> = match &config.recipes {
        Some(recipes) => recipes
            .iter()
            .map(|recipe| (Some(recipe.name.clone()), recipe.config()))
            .collect(),
        None => vec![(None, config.clone())],
    };
    if config.recipes.is_some() && config.jobs.as_ref().is_some_and(|jobs| !jobs.is_empty()) {
        let mut root = config.clone();
        root.recipes = None;
        root.jobs = None;
        plans.push((None, root));
    }
    plans
}

pub fn has_flake(worktree: &Path, config: &RepoConfig) -> bool {
    crate::server::manifests::flake_directory(worktree, &config.flake_dir)
        .is_ok_and(|directory| directory.join("flake.nix").is_file())
}

fn committed(worktree: &Path, plan: &RepoConfig) -> Result<Option<Value>> {
    let path =
        crate::server::manifests::flake_directory(worktree, &plan.flake_dir)?.join(&plan.lock_file);
    match std::fs::read(&path) {
        Ok(bytes) => Ok(Some(
            serde_json::from_slice(&bytes).context("invalid committed lock file")?,
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub async fn resolve(
    state: &AppState,
    parent: &run::Model,
    config: &RepoConfig,
    worktree: &Path,
    settings: &EvalSettings,
    group: Option<&Cgroup>,
    capture: &Arc<LiveLog>,
) -> Result<Locks> {
    let directory = tempfile::tempdir_in(&state.config.state.path)?;
    let mut stored: BTreeMap<String, Value> = match run_lock::Entity::find_by_id(&parent.id)
        .one(&state.db)
        .await?
    {
        Some(row) => serde_json::from_value(row.locks)?,
        None => BTreeMap::new(),
    };
    let mut overrides = HashMap::new();
    let mut digests = HashMap::new();
    let mut changed = false;
    for (index, (name, plan)) in plans(config).into_iter().enumerate() {
        if !has_flake(worktree, &plan) {
            continue;
        }
        let key = name.clone().unwrap_or_default();
        let output = directory.path().join(format!("{index}.lock"));
        let lock = if let Some(lock) = stored.get(&key) {
            Some(lock.clone())
        } else {
            let mut command =
                crate::server::core::eval::lock_command(worktree, &plan, settings, group, &output)?;
            let result =
                crate::server::core::process::output(&mut command, settings.timeout, LOCK_BYTES)
                    .await?;
            ensure!(
                result.status.success()
                    || !group.map(Cgroup::oom_killed).transpose()?.unwrap_or(false),
                "locking flake inputs exhausted the evaluation memory cgroup (permanent failure)"
            );
            ensure!(
                result.status.success(),
                "locking flake inputs failed: {}",
                String::from_utf8_lossy(&result.stderr[result.stderr.len().saturating_sub(4096)..])
            );
            let generated: Value = serde_json::from_slice(
                &std::fs::read(&output).context("nix flake lock wrote no lock file")?,
            )?;
            let root = generated["root"].as_str().unwrap_or("root");
            let inputs = generated["nodes"][root]["inputs"]
                .as_object()
                .is_some_and(|inputs| !inputs.is_empty());
            if !inputs || committed(worktree, &plan)?.as_ref() == Some(&generated) {
                None
            } else {
                capture
                    .append(
                        format!(
                            "[muros: {}inputs not locked by the repository were locked to their newest revisions for this run]\n",
                            name.as_ref().map(|name| format!("recipe {name}: ")).unwrap_or_default()
                        )
                        .into_bytes(),
                    )
                    .await?;
                stored.insert(key, generated.clone());
                changed = true;
                Some(generated)
            }
        };
        if let Some(lock) = lock {
            let bytes = serde_json::to_vec(&lock)?;
            std::fs::write(&output, &bytes)?;
            digests.insert(name.clone(), format!("{:x}", Sha256::digest(&bytes)));
            overrides.insert(name, output);
        }
    }
    if changed {
        run_lock::Entity::insert(run_lock::ActiveModel {
            id: Set(parent.id.clone()),
            locks: Set(serde_json::to_value(&stored)?),
        })
        .on_conflict(
            OnConflict::column(run_lock::Column::Id)
                .update_column(run_lock::Column::Locks)
                .to_owned(),
        )
        .exec(&state.db)
        .await?;
    }
    Ok(Locks {
        _directory: directory,
        overrides,
        digests,
    })
}

pub async fn locked_reference(
    state: &AppState,
    parent: &run::Model,
    reference: &str,
    worktree: &Path,
    config: &RepoConfig,
    settings: &EvalSettings,
    group: Option<&Cgroup>,
) -> Result<String> {
    let key = format!("ref:{reference}");
    let mut stored: BTreeMap<String, Value> = match run_lock::Entity::find_by_id(&parent.id)
        .one(&state.db)
        .await?
    {
        Some(row) => serde_json::from_value(row.locks)?,
        None => BTreeMap::new(),
    };
    if let Some(url) = stored.get(&key).and_then(Value::as_str) {
        return Ok(url.to_owned());
    }
    let mut command =
        crate::server::core::eval::metadata_command(worktree, config, settings, group, reference)?;
    let result =
        crate::server::core::process::output(&mut command, settings.timeout, LOCK_BYTES).await?;
    ensure!(
        result.status.success(),
        "locking flake reference {reference} failed: {}",
        String::from_utf8_lossy(&result.stderr[result.stderr.len().saturating_sub(4096)..])
    );
    let metadata: Value = serde_json::from_slice(&result.stdout)?;
    let url = metadata["url"]
        .as_str()
        .with_context(|| format!("nix reported no locked URL for {reference}"))?
        .to_owned();
    stored.insert(key, Value::String(url.clone()));
    run_lock::Entity::insert(run_lock::ActiveModel {
        id: Set(parent.id.clone()),
        locks: Set(serde_json::to_value(&stored)?),
    })
    .on_conflict(
        OnConflict::column(run_lock::Column::Id)
            .update_column(run_lock::Column::Locks)
            .to_owned(),
    )
    .exec(&state.db)
    .await?;
    Ok(url)
}

pub fn has_input(worktree: &Path, config: &RepoConfig, locks: &Locks, name: &str) -> bool {
    let lock = locks
        .overrides
        .get(&None)
        .and_then(|path| std::fs::read(path).ok())
        .or_else(|| {
            crate::server::manifests::flake_directory(worktree, &config.flake_dir)
                .ok()
                .and_then(|directory| std::fs::read(directory.join(&config.lock_file)).ok())
        })
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    lock.is_some_and(|lock| {
        let root = lock["root"].as_str().unwrap_or("root").to_owned();
        lock["nodes"][root]["inputs"].get(name).is_some()
    })
}
