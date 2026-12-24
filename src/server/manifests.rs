use std::{collections::BTreeMap, path::Path};

use crate::server::core::repo_config::{DiscoveryRoot, RepoConfig};
use anyhow::{Context, Result, ensure};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, Set};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::server::{
    AppState,
    database::{
        self,
        entities::{job, job_eval, run, run_manifest},
    },
};

const MANIFEST_BYTES: usize = 32 * 1024 * 1024;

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

/// Parses a `flake.lock` JSON document into normalized node metadata keyed by node name.
pub fn parse_flake_lock_nodes(lock: &Value) -> BTreeMap<String, Value> {
    let mut parsed = BTreeMap::new();
    let Some(nodes) = lock.get("nodes").and_then(Value::as_object) else {
        return parsed;
    };
    let root_name = lock.get("root").and_then(Value::as_str).unwrap_or("root");
    let direct_targets: std::collections::HashSet<String> = nodes
        .get(root_name)
        .and_then(|root| root.get("inputs"))
        .and_then(Value::as_object)
        .map(|inputs| {
            inputs
                .values()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    for (name, node) in nodes {
        if name == root_name {
            continue;
        }
        let locked = node.get("locked").and_then(Value::as_object);
        let original = node.get("original").and_then(Value::as_object);
        let pick_str = |key: &str| {
            locked
                .and_then(|m| m.get(key))
                .or_else(|| original.and_then(|m| m.get(key)))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let last_modified = locked
            .and_then(|m| m.get("lastModified"))
            .and_then(Value::as_i64);
        parsed.insert(
            name.clone(),
            json!({
                "type": pick_str("type"),
                "owner": pick_str("owner"),
                "repo": pick_str("repo"),
                "url": pick_str("url"),
                "rev": pick_str("rev"),
                "nar_hash": pick_str("narHash"),
                "last_modified": last_modified,
                "direct": direct_targets.contains(name),
            }),
        );
    }
    parsed
}

/// Extracts flattened flake input nodes from a persisted `run_manifest.content` JSON payload.
pub fn extract_manifest_flake_inputs(content: &Value) -> BTreeMap<String, Value> {
    let mut combined = BTreeMap::new();
    let Some(locks) = content.get("inputs").and_then(Value::as_array) else {
        return combined;
    };
    for lock in locks {
        let Some(nodes) = lock.get("nodes").and_then(Value::as_object) else {
            continue;
        };
        let recipe = lock.get("recipe").and_then(Value::as_str);
        for (name, info) in nodes {
            let key = match recipe {
                Some(r) if locks.len() > 1 => format!("{r}:{name}"),
                _ => name.clone(),
            };
            combined.insert(key, info.clone());
        }
    }
    combined
}

/// Computes added, removed, and changed flake input revisions between two lock snapshots.
pub fn diff_flake_inputs(from: &BTreeMap<String, Value>, to: &BTreeMap<String, Value>) -> Value {
    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut changed = Vec::new();
    for (name, to_node) in to {
        match from.get(name) {
            None => added.push(json!({"name": name, "node": to_node})),
            Some(from_node) => {
                if from_node.get("rev") != to_node.get("rev")
                    || from_node.get("nar_hash") != to_node.get("nar_hash")
                {
                    changed.push(json!({
                        "name": name,
                        "from_rev": from_node.get("rev").cloned().unwrap_or(Value::Null),
                        "to_rev": to_node.get("rev").cloned().unwrap_or(Value::Null),
                        "from_nar_hash": from_node.get("nar_hash").cloned().unwrap_or(Value::Null),
                        "to_nar_hash": to_node.get("nar_hash").cloned().unwrap_or(Value::Null),
                        "from_last_modified": from_node.get("last_modified").cloned().unwrap_or(Value::Null),
                        "to_last_modified": to_node.get("last_modified").cloned().unwrap_or(Value::Null),
                    }));
                }
            }
        }
    }
    for (name, from_node) in from {
        if !to.contains_key(name) {
            removed.push(json!({"name": name, "node": from_node}));
        }
    }
    json!({
        "added": added,
        "removed": removed,
        "changed": changed,
    })
}

pub fn input_locks(worktree: &Path, config: &RepoConfig) -> Result<Value> {
    let mut plans: Vec<(Option<String>, RepoConfig)> = match &config.recipes {
        Some(recipes) => recipes
            .iter()
            .map(|r| (Some(r.name.clone()), r.config()))
            .collect(),
        None => vec![(None, config.clone())],
    };
    if config.recipes.is_some() && config.jobs.as_ref().is_some_and(|jobs| !jobs.is_empty()) {
        plans.push((None, crate::server::pipeline::jobs::root(config)));
    }
    let root = worktree.canonicalize()?;
    let mut locks = Vec::new();
    for (recipe, plan) in plans {
        let path = flake_directory(&root, &plan.flake_dir)?.join(&plan.lock_file);
        let (lock, nodes) = match std::fs::symlink_metadata(&path) {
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
                let parsed_lock =
                    serde_json::from_slice::<Value>(&bytes).context("invalid input lock file")?;
                let nodes = parse_flake_lock_nodes(&parsed_lock);
                (Some(hex::encode(Sha256::digest(&bytes))), nodes)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (None, BTreeMap::new()),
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
        locks.push(json!({
            "recipe": recipe,
            "flake_dir": plan.flake_dir,
            "lock_file": plan.lock_file,
            "lock_sha256": lock,
            "nodes": nodes,
            "selection": plan.selection(),
            "unselected_roots": excluded,
        }));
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
    let machines = crate::server::workers::eligible(state).await?;
    let routes = crate::server::routing::load(&state.db).await?;
    let jobs = job::Entity::find()
        .filter(job::Column::RunId.eq(&parent.id))
        .order_by_asc(job::Column::Attr)
        .all(&state.db)
        .await?;
    let mut derivations = BTreeMap::new();
    let mut entries = Vec::new();
    let mut bytes = 0;
    let mut truncated = false;
    for chunk in jobs.chunks(500) {
        if truncated {
            break;
        }
        let mut metadata = job_eval::Entity::find()
            .filter(job_eval::Column::Id.is_in(chunk.iter().map(|job| job.id.clone())))
            .all(&state.db)
            .await?
            .into_iter()
            .map(|row| (row.id, row.raw))
            .collect::<BTreeMap<_, _>>();
        for job in chunk.iter().cloned() {
            let raw = metadata
                .remove(&job.id)
                .context("job evaluation metadata missing")?;
            let evaluated: crate::server::core::eval::EvalJob = serde_json::from_value(raw)?;
            let requirements = &evaluated.extra_value.required_system_features;
            let place = |name: &str| {
                routes
                    .get(&job.system)
                    .and_then(|choices| choices.iter().position(|choice| choice.name == name))
            };
            let mut able = machines
                .iter()
                .filter(|machine| {
                    machine.enabled
                        && machine.systems.contains(&job.system)
                        && requirements.is_subset(&machine.features)
                })
                .collect::<Vec<_>>();
            able.sort_by_key(|machine| place(&machine.name));
            let candidates = able.into_iter().map(|machine| Ok(json!({"name": machine.name, "endpoint": machine.url()?.as_str(), "capability": "execution_verified", "features_source": "declared"})))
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
            let entry = json!({"job_id": job.id, "attribute": job.attr, "derivation": job.drv_path,
            "system": job.system, "named_outputs": evaluated.outputs, "cache_status": job.cache_status,
            "requirements": evaluated.extra_value, "candidates": candidates, "blocked_reason": blocked,
            "alias_of": alias, "error_sha256": evaluated.error.map(|error| hex::encode(Sha256::digest(error.as_bytes())))});
            bytes += serde_json::to_vec(&entry)?.len();
            if bytes > MANIFEST_BYTES {
                truncated = true;
                break;
            }
            entries.push(entry);
        }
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
    let disallowed = if state.config.publish.bank_endpoint.is_some() {
        crate::server::publishing::disallowed_caches(state, &parent.repo_id, config).await?
    } else {
        Vec::new()
    };
    run_manifest::ActiveModel {
        id: Set(uuid::Uuid::new_v4().to_string()),
        run_id: Set(parent.id.clone()),
        created_at: Set(database::now()),
        content: Set(json!({"schema_version": 1, "revision": parent.commit, "branch": parent.branch,
            "config": config.snapshot()?, "inputs": locks, "jobs": entries,
            "jobs_truncated": truncated, "job_count": jobs.len(),
            "empty_reason": empty_reason, "evaluation_error": error,
            "disallowed_caches": disallowed,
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
