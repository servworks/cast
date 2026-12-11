use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result};
use sea_orm::{
    ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder, Set,
    sea_query::{Expr, OnConflict},
};
use std::io::Write;
use tempfile::NamedTempFile;

use crate::server::{
    AppState,
    cas::TreeManifest,
    ci,
    core::{artifacts::Artifact, jobs::JobSpec},
    database::{self, entities::action_cache},
};

/// Result of a content-addressed Action Cache hit.
#[derive(Debug, Clone)]
pub struct CacheHit {
    pub action_key: String,
    pub outputs: BTreeMap<String, String>,
    pub artifacts: Vec<Artifact>,
}

pub fn cache_root(state_path: &Path) -> PathBuf {
    state_path.join("action-cache")
}

pub fn entry_dir(state_path: &Path, action_key: &str) -> PathBuf {
    cache_root(state_path).join(action_key)
}

/// Computes a deterministic BLAKE3 action key scoped by tenant, env, spec, inputs, outputs, and run context.
pub fn compute_key(
    tenant: &str,
    env_path: &str,
    spec: &JobSpec,
    manifest: &TreeManifest,
    needs_outputs: &BTreeMap<String, BTreeMap<String, String>>,
    recipe_outputs: &BTreeMap<String, serde_json::Value>,
    run_context: &crate::server::core::recipes::RunContext,
) -> Result<String> {
    let spec_digest = spec.digest()?;
    let inputs_hash = manifest.subset_hash(&spec.inputs)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"cast-action-v2\0");
    let payload = serde_json::to_vec(&(
        tenant,
        env_path,
        &spec_digest,
        &spec.system,
        &inputs_hash,
        needs_outputs,
        recipe_outputs,
        &run_context.event,
        &run_context.branch,
        &run_context.tag,
        &run_context.inputs,
    ))?;
    hasher.update(&payload);
    Ok(hasher.finalize().to_hex().to_string())
}

/// Looks up a cached job execution and materializes its artifacts & outputs into the target run.
pub async fn lookup_and_materialize(
    state: &AppState,
    action_key: &str,
    run_id: &str,
    job_name: &str,
) -> Result<Option<CacheHit>> {
    let Some(row) = action_cache::Entity::find_by_id(action_key)
        .one(&state.db)
        .await?
    else {
        return Ok(None);
    };

    let src_dir = PathBuf::from(&row.artifact_dir);
    let artifacts: Vec<Artifact> = serde_json::from_str(&row.artifacts_json).unwrap_or_default();
    let outputs: BTreeMap<String, String> =
        serde_json::from_str(&row.outputs_json).unwrap_or_default();

    for artifact in &artifacts {
        let fname = crate::server::core::artifacts::file_name(&artifact.name);
        if !src_dir.join(&fname).is_file() {
            return Ok(None);
        }
    }

    let dst_dir = ci::job_artifacts(state, run_id, job_name);
    let out_file = ci::outputs_path(state, run_id, job_name);
    let artifacts_clone = artifacts.clone();
    let outputs_clone = outputs.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        if !artifacts_clone.is_empty() {
            fs::create_dir_all(&dst_dir)?;
            for artifact in &artifacts_clone {
                let fname = crate::server::core::artifacts::file_name(&artifact.name);
                let from = src_dir.join(&fname);
                let to = dst_dir.join(&fname);
                let _ = fs::remove_file(&to);
                if fs::hard_link(&from, &to).is_err() {
                    fs::copy(&from, &to)
                        .with_context(|| format!("restoring cached artifact {fname}"))?;
                }
            }
            let index_bytes = serde_json::to_vec(&artifacts_clone)?;
            let mut index_tmp = NamedTempFile::new_in(&dst_dir)?;
            index_tmp.write_all(&index_bytes)?;
            index_tmp.persist(dst_dir.join("index.json"))?;
        }
        if !outputs_clone.is_empty() {
            if let Some(parent) = out_file.parent() {
                fs::create_dir_all(parent)?;
                let mut out_tmp = NamedTempFile::new_in(parent)?;
                out_tmp.write_all(&serde_json::to_vec(&outputs_clone)?)?;
                out_tmp.persist(&out_file)?;
            } else {
                fs::write(&out_file, serde_json::to_vec(&outputs_clone)?)?;
            }
        }
        Ok(())
    })
    .await??;

    let now = database::now();
    action_cache::Entity::update_many()
        .col_expr(action_cache::Column::LastHitAt, Expr::value(now))
        .filter(action_cache::Column::Id.eq(action_key))
        .exec(&state.db)
        .await?;

    Ok(Some(CacheHit {
        action_key: action_key.to_owned(),
        outputs,
        artifacts,
    }))
}

/// Records a succeeded job's artifacts and outputs into the content-addressed Action Cache.
pub async fn record(
    state: &AppState,
    action_key: &str,
    env_path: &str,
    system: &str,
    run_id: &str,
    job_name: &str,
    outputs: &BTreeMap<String, String>,
) -> Result<()> {
    let artifacts = ci::artifact_index(state, run_id, job_name);
    let src_dir = ci::job_artifacts(state, run_id, job_name);
    let dst_dir = entry_dir(&state.config.state.path, action_key);
    let artifacts_clone = artifacts.clone();

    let total_bytes = tokio::task::spawn_blocking(move || -> Result<u64> {
        let mut bytes = 0u64;
        fs::create_dir_all(&dst_dir)?;
        for artifact in &artifacts_clone {
            let fname = crate::server::core::artifacts::file_name(&artifact.name);
            let from = src_dir.join(&fname);
            let to = dst_dir.join(&fname);
            if from.is_file() {
                let mut tmp = NamedTempFile::new_in(&dst_dir)?;
                let mut src = fs::File::open(&from)?;
                std::io::copy(&mut src, &mut tmp)?;
                tmp.as_file().sync_all()?;
                tmp.persist(&to)?;
                bytes += artifact.size;
            }
        }
        Ok(bytes)
    })
    .await??;

    let now = database::now();
    let outputs_json = serde_json::to_string(outputs)?;
    let artifacts_json = serde_json::to_string(&artifacts)?;
    let artifact_dir = entry_dir(&state.config.state.path, action_key)
        .to_string_lossy()
        .into_owned();

    action_cache::Entity::insert(action_cache::ActiveModel {
        id: Set(action_key.to_owned()),
        env_path: Set(env_path.to_owned()),
        system: Set(system.to_owned()),
        job_name: Set(job_name.to_owned()),
        status: Set("succeeded".into()),
        outputs_json: Set(outputs_json),
        artifacts_json: Set(artifacts_json),
        artifact_dir: Set(artifact_dir),
        total_bytes: Set(i64::try_from(total_bytes)?),
        created_at: Set(now),
        last_hit_at: Set(now),
    })
    .on_conflict(
        OnConflict::column(action_cache::Column::Id)
            .update_columns([
                action_cache::Column::OutputsJson,
                action_cache::Column::ArtifactsJson,
                action_cache::Column::TotalBytes,
                action_cache::Column::LastHitAt,
            ])
            .to_owned(),
    )
    .exec(&state.db)
    .await?;

    Ok(())
}

/// Evicts expired or over-quota Action Cache entries.
pub async fn gc(db: &DatabaseConnection, max_age: Duration, max_bytes: u64) -> Result<usize> {
    let now = database::now();
    let cutoff = now.saturating_sub(i64::try_from(max_age.as_millis()).unwrap_or(i64::MAX));
    let mut removed = 0usize;

    let rows = action_cache::Entity::find()
        .order_by_asc(action_cache::Column::LastHitAt)
        .all(db)
        .await?;

    let mut remaining = Vec::new();
    for row in rows {
        if !max_age.is_zero() && row.last_hit_at < cutoff {
            let _ = fs::remove_dir_all(&row.artifact_dir);
            action_cache::Entity::delete_by_id(&row.id).exec(db).await?;
            removed += 1;
        } else {
            remaining.push(row);
        }
    }

    let mut total: u64 = remaining.iter().map(|r| r.total_bytes.max(0) as u64).sum();
    for row in remaining {
        if total <= max_bytes {
            break;
        }
        let _ = fs::remove_dir_all(&row.artifact_dir);
        action_cache::Entity::delete_by_id(&row.id).exec(db).await?;
        total = total.saturating_sub(row.total_bytes.max(0) as u64);
        removed += 1;
    }

    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::cas::ManifestFile;

    #[test]
    fn action_key_changes_when_env_or_inputs_change_and_ignores_unrelated_files() {
        let spec = JobSpec::from_lua(
            &serde_json::Value::Null,
            &serde_json::json!({
                "name": "build",
                "run": "cargo build",
                "inputs": ["src/**/*.rs", "Cargo.toml"],
                "network": false,
            }),
            "x86_64-linux",
        )
        .unwrap();
        assert!(spec.is_action_cacheable());

        let mut manifest = TreeManifest {
            files: vec![
                ManifestFile {
                    path: "src/main.rs".into(),
                    blake3: blake3::hash(b"fn main() {}").to_hex().to_string(),
                    size: 12,
                    mode: 0o644,
                },
                ManifestFile {
                    path: "README.md".into(),
                    blake3: blake3::hash(b"v1").to_hex().to_string(),
                    size: 2,
                    mode: 0o644,
                },
            ],
            symlinks: vec![],
        };
        manifest.normalize_and_validate().unwrap();

        let empty_needs = BTreeMap::new();
        let empty_recipes = BTreeMap::new();
        let ctx = crate::server::core::recipes::RunContext {
            event: "exec".into(),
            branch: "main".into(),
            ..Default::default()
        };
        let k1 = compute_key(
            "adhoc:alice",
            "/nix/store/env-1",
            &spec,
            &manifest,
            &empty_needs,
            &empty_recipes,
            &ctx,
        )
        .unwrap();

        // Editing README.md (not in inputs) must keep the same action key.
        manifest.files[0].blake3 = blake3::hash(b"v2").to_hex().to_string();
        let k2 = compute_key(
            "adhoc:alice",
            "/nix/store/env-1",
            &spec,
            &manifest,
            &empty_needs,
            &empty_recipes,
            &ctx,
        )
        .unwrap();
        assert_eq!(k1, k2);

        // Editing src/main.rs (in inputs) must invalidate the key.
        manifest.files[1].blake3 = blake3::hash(b"fn main() { println!(); }")
            .to_hex()
            .to_string();
        let k3 = compute_key(
            "adhoc:alice",
            "/nix/store/env-1",
            &spec,
            &manifest,
            &empty_needs,
            &empty_recipes,
            &ctx,
        )
        .unwrap();
        assert_ne!(k1, k3);

        // Changing env store path must invalidate the key.
        let k4 = compute_key(
            "adhoc:alice",
            "/nix/store/env-2",
            &spec,
            &manifest,
            &empty_needs,
            &empty_recipes,
            &ctx,
        )
        .unwrap();
        assert_ne!(k3, k4);

        // Different tenants must produce different keys.
        let k_bob = compute_key(
            "adhoc:bob",
            "/nix/store/env-1",
            &spec,
            &manifest,
            &empty_needs,
            &empty_recipes,
            &ctx,
        )
        .unwrap();
        assert_ne!(k3, k_bob);

        // Changing recipe_outputs or RunContext fields must invalidate the key.
        let mut recipes = BTreeMap::new();
        recipes.insert("pkg".into(), serde_json::json!({"out": "/nix/store/x"}));
        let k_rec = compute_key(
            "adhoc:alice",
            "/nix/store/env-1",
            &spec,
            &manifest,
            &empty_needs,
            &recipes,
            &ctx,
        )
        .unwrap();
        assert_ne!(k3, k_rec);

        let mut ctx_branch = ctx.clone();
        ctx_branch.branch = "release".into();
        let k_branch = compute_key(
            "adhoc:alice",
            "/nix/store/env-1",
            &spec,
            &manifest,
            &empty_needs,
            &empty_recipes,
            &ctx_branch,
        )
        .unwrap();
        assert_ne!(k3, k_branch);
    }

    #[test]
    fn non_hermetic_jobs_are_never_action_cacheable() {
        for extra in [
            serde_json::json!({ "secrets": ["API_KEY"], "network": false }),
            serde_json::json!({ "network": true }),
            serde_json::json!({ "network": false, "cache": { "key": "cargo", "paths": ["target"] } }),
            serde_json::json!({ "network": false, "publish": { "cache": "releases", "kind": "release" } }),
        ] {
            let mut fields = serde_json::json!({
                "name": "deploy",
                "run": "echo hi",
                "inputs": ["src/**"],
                "cacheable": true,
            });
            fields
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let spec =
                JobSpec::from_lua(&serde_json::Value::Null, &fields, "x86_64-linux").unwrap();
            assert!(!spec.is_action_cacheable(), "{fields}");
        }
    }
}
