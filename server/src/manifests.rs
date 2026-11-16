use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result, ensure};
use muros::repo_config::{DiscoveryRoot, RepoConfig};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, QueryTrait,
    Set,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    AppState,
    database::{
        self,
        entities::{job, job_eval, run, run_manifest},
    },
};

pub(crate) fn flake_directory(worktree: &Path, flake_dir: &Path) -> Result<std::path::PathBuf> {
    let root = worktree.canonicalize()?;
    let directory = root
        .join(flake_dir)
        .canonicalize()
        .context("configured flake directory does not exist in the repository")?;
    ensure!(
        directory.starts_with(&root) && directory.is_dir(),
        "configured flake directory must remain inside the repository"
    );
    Ok(directory)
}

pub fn input_locks(worktree: &Path, config: &RepoConfig) -> Result<Value> {
    let plans = match &config.recipes {
        Some(recipes) => recipes
            .iter()
            .map(|r| (Some(r.name.clone()), r.config()))
            .collect(),
        None => vec![(None, config.clone())],
    };
    let root = worktree.canonicalize()?;
    let mut locks = Vec::new();
    for (recipe, plan) in plans {
        let path = flake_directory(&root, &plan.flake_dir)?.join(&plan.lock_file);
        let lock = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_file() && path.canonicalize()?.starts_with(&root),
                    "lock file must be a regular file inside the checkout"
                );
                ensure!(
                    metadata.len() <= 16 * 1024 * 1024,
                    "lock file exceeds 16 MiB"
                );
                let bytes = std::fs::read(&path)?;
                serde_json::from_slice::<Value>(&bytes).context("invalid input lock file")?;
                Some(format!("{:x}", Sha256::digest(&bytes)))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let excluded = if plan.attribute.is_some() {
            Vec::new()
        } else {
            [
                DiscoveryRoot::Packages,
                DiscoveryRoot::Checks,
                DiscoveryRoot::HydraJobs,
                DiscoveryRoot::NixosConfigurations,
                DiscoveryRoot::DarwinConfigurations,
                DiscoveryRoot::Formatter,
                DiscoveryRoot::DevShells,
            ]
            .into_iter()
            .filter(|r| !plan.discovery.contains(r))
            .map(DiscoveryRoot::name)
            .collect()
        };
        locks.push(
            json!({"recipe": recipe, "flake_dir": plan.flake_dir, "lock_file": plan.lock_file,
            "lock_sha256": lock, "selection": plan.selection(), "unselected_roots": excluded}),
        );
    }
    Ok(json!(locks))
}

pub async fn record(
    state: &AppState,
    parent: &run::Model,
    config: &RepoConfig,
    locks: Value,
    error: Option<String>,
) -> Result<()> {
    let machines = crate::workers::eligible(state).await?;
    let jobs = job::Entity::find()
        .filter(job::Column::RunId.eq(&parent.id))
        .order_by_asc(job::Column::Attr)
        .all(&state.db)
        .await?;
    let selected_ids = job::Entity::find()
        .filter(job::Column::RunId.eq(&parent.id))
        .select_only()
        .column(job::Column::Id)
        .into_query();
    let mut metadata = job_eval::Entity::find()
        .filter(job_eval::Column::Id.in_subquery(selected_ids))
        .all(&state.db)
        .await?
        .into_iter()
        .map(|row| (row.id, row.raw))
        .collect::<BTreeMap<_, _>>();
    let mut derivations = BTreeMap::new();
    let mut entries = Vec::new();
    for job in jobs {
        let raw = metadata
            .remove(&job.id)
            .context("job evaluation metadata missing")?;
        let evaluated: muros::eval::EvalJob = serde_json::from_value(raw.clone())?;
        let requirements = &evaluated.extra_value.required_system_features;
        let candidates = machines.iter().filter(|machine|
            machine.enabled && machine.systems.contains(&job.system)
                && requirements.is_subset(&machine.features))
            .map(|machine| Ok(json!({"name": machine.name, "endpoint": machine.url()?.as_str(), "capability": "execution_verified", "features_source": "declared"})))
            .collect::<Result<Vec<_>>>()?;
        let blocked = job.error.clone().or_else(|| {
            (job.cache_status == "notBuilt" && candidates.is_empty()).then(|| {
                format!(
                    "no enabled, execution-verified builder for {} with required features {:?}",
                    job.system, requirements
                )
            })
        });
        let alias = if job.drv_path.is_empty() {
            None
        } else {
            let first = derivations
                .entry(job.drv_path.clone())
                .or_insert_with(|| job.id.clone());
            (first != &job.id).then(|| first.clone())
        };
        entries.push(json!({"job_id": job.id, "attribute": job.attr, "derivation": job.drv_path,
            "system": job.system, "named_outputs": evaluated.outputs, "cache_status": job.cache_status,
            "requirements": evaluated.extra_value, "candidates": candidates, "blocked_reason": blocked,
            "alias_of": alias, "evaluation": raw}));
    }
    let empty_reason = if entries.is_empty() {
        Some(if config.recipes.as_ref().is_some_and(Vec::is_empty) {
            "Lua configuration registered no recipes"
        } else {
            "selection contains no buildable derivations"
        })
    } else {
        None
    };
    run_manifest::ActiveModel {
        id: Set(uuid::Uuid::new_v4().to_string()),
        run_id: Set(parent.id.clone()),
        created_at: Set(database::now()),
        content: Set(json!({"schema_version": 1, "revision": parent.commit, "branch": parent.branch,
            "config": config.snapshot()?, "inputs": locks, "jobs": entries,
            "empty_reason": empty_reason, "evaluation_error": error,
            "execution_policy": {"import_from_derivation": "reject", "implicit_activation": false}})),
    }.insert(&state.db).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flake_directories_cannot_escape_through_symlinks() -> Result<()> {
        let outside = tempfile::tempdir()?;
        std::fs::write(outside.path().join("flake.lock"), "{}")?;
        let root = tempfile::tempdir()?;
        std::fs::create_dir_all(root.path().join("nix"))?;
        std::os::unix::fs::symlink(outside.path(), root.path().join("escape"))?;
        assert!(flake_directory(root.path(), Path::new("nix"))?.ends_with("nix"));
        assert!(flake_directory(root.path(), Path::new(".")).is_ok());
        for escaping in ["escape", "missing"] {
            assert!(flake_directory(root.path(), Path::new(escaping)).is_err());
            let config = RepoConfig {
                flake_dir: escaping.into(),
                ..Default::default()
            };
            assert!(input_locks(root.path(), &config).is_err());
        }
        Ok(())
    }
}
