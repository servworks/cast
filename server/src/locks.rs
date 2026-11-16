use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use muros::{cgroup::Cgroup, eval::EvalSettings, repo_config::RepoConfig};
use sea_orm::{EntityTrait, Set, sea_query::OnConflict};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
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
    match &config.recipes {
        Some(recipes) => recipes
            .iter()
            .map(|recipe| (Some(recipe.name.clone()), recipe.config()))
            .collect(),
        None => vec![(None, config.clone())],
    }
}

fn committed(worktree: &Path, plan: &RepoConfig) -> Result<Option<Value>> {
    let path = crate::manifests::flake_directory(worktree, &plan.flake_dir)?.join(&plan.lock_file);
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
        let key = name.clone().unwrap_or_default();
        let output = directory.path().join(format!("{index}.lock"));
        let lock = if let Some(lock) = stored.get(&key) {
            Some(lock.clone())
        } else {
            let mut command = muros::eval::lock_command(worktree, &plan, settings, group, &output)?;
            let result = muros::process::output(&mut command, settings.timeout, LOCK_BYTES).await?;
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
