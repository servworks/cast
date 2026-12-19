use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Result, ensure};
use sea_orm::{
    ColumnTrait, EntityTrait, QueryFilter, Set, TransactionTrait, sea_query::OnConflict,
};
use sha2::{Digest, Sha256};
use tokio::process::Command;

use crate::server::{
    AppState,
    database::entities::{job, pin_owner, repo, root_record, root_snapshot, run},
};

pub fn temporary(state: &AppState, run_id: &str, job_id: &str) -> Result<PathBuf> {
    crate::server::core::api::validate_repo_component(run_id)?;
    crate::server::core::api::validate_repo_component(job_id)?;
    Ok(state
        .config
        .build
        .gc_roots
        .join("runs")
        .join(run_id)
        .join(job_id))
}

pub async fn promote(
    state: &AppState,
    run: &run::Model,
    job: &job::Model,
    outputs: &[String],
) -> Result<()> {
    promote_generation(state, run, job, outputs, &uuid::Uuid::new_v4().to_string()).await
}

async fn promote_generation(
    state: &AppState,
    run: &run::Model,
    job: &job::Model,
    outputs: &[String],
    generation: &str,
) -> Result<()> {
    if run.repo_id == crate::server::api::exec::ADHOC_REPO_ID {
        return Ok(());
    }
    crate::server::core::api::validate_repo_component(&run.repo_id)?;
    let _guard = state.roots_lock.lock().await;
    if repo::Entity::find_by_id(&run.repo_id)
        .one(&state.db)
        .await?
        .is_none()
    {
        return Ok(());
    }
    let key = format!(
        "{}/{}",
        run.repo_id,
        hex::encode(Sha256::digest(job.attr.as_bytes()))
    );
    if root_record::Entity::find_by_id(&key)
        .one(&state.db)
        .await?
        .is_some_and(|old| old.run_created_at > run.created_at)
    {
        return Ok(());
    }
    let directory = state.config.build.gc_roots.join("latest").join(&key);
    retain(&directory, outputs, generation).await?;
    let transaction = state.db.begin().await?;
    root_record::Entity::insert(root_record::ActiveModel {
        id: Set(key.clone()),
        run_created_at: Set(run.created_at),
        job_id: Set(job.id.clone()),
    })
    .on_conflict(
        OnConflict::column(root_record::Column::Id)
            .update_columns([
                root_record::Column::RunCreatedAt,
                root_record::Column::JobId,
            ])
            .to_owned(),
    )
    .exec(&transaction)
    .await?;
    root_snapshot::Entity::insert(root_snapshot::ActiveModel {
        id: Set(key),
        generation: Set(generation.into()),
        outputs: Set(serde_json::to_value(outputs)?),
    })
    .on_conflict(
        OnConflict::column(root_snapshot::Column::Id)
            .update_columns([
                root_snapshot::Column::Generation,
                root_snapshot::Column::Outputs,
            ])
            .to_owned(),
    )
    .exec(&transaction)
    .await?;
    transaction.commit().await?;
    prune(&directory, outputs.len(), generation).await
}

async fn retain(directory: &Path, outputs: &[String], generation: &str) -> Result<()> {
    ensure!(!outputs.is_empty(), "cannot root empty outputs");
    crate::server::core::api::validate_repo_component(generation)?;
    for path in outputs {
        crate::server::core::eval::validate_store_path(path)?;
    }
    tokio::fs::create_dir_all(directory).await?;
    for (index, path) in outputs.iter().enumerate() {
        let temporary = directory.join(format!(".{}", uuid::Uuid::new_v4()));
        tokio::fs::symlink(path, &temporary).await?;
        tokio::fs::rename(temporary, directory.join(format!("{generation}-{index}"))).await?;
    }
    Ok(())
}

async fn prune(directory: &Path, count: usize, generation: &str) -> Result<()> {
    for entry in entries(directory).await? {
        let name = entry.file_name();
        let current = name
            .to_str()
            .and_then(|name| name.strip_prefix(&format!("{generation}-")))
            .and_then(|name| name.parse::<usize>().ok())
            .is_some_and(|index| index < count);
        if !current {
            remove(&entry.path()).await?;
        }
    }
    Ok(())
}

async fn entries(path: &Path) -> Result<Vec<tokio::fs::DirEntry>> {
    let mut directory = match tokio::fs::read_dir(path).await {
        Ok(directory) => directory,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut entries = Vec::new();
    while let Some(entry) = directory.next_entry().await? {
        entries.push(entry);
    }
    Ok(entries)
}

async fn remove(path: &Path) -> Result<()> {
    let result = match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.is_dir() => tokio::fs::remove_dir_all(path).await,
        Ok(_) => tokio::fs::remove_file(path).await,
        Err(error) => Err(error),
    };
    match result {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub async fn delete_repo(state: &AppState, id: &str) -> Result<bool> {
    crate::server::core::api::validate_repo_component(id)?;
    let _source = state.source_locks.lock(id).await?;
    let _control = state.run_control.lock().await;
    let _roots = state.roots_lock.lock().await;
    let transaction = state.db.begin().await?;
    let runs = run::Entity::find()
        .filter(run::Column::RepoId.eq(id))
        .all(&transaction)
        .await?;
    let busy: HashSet<_> = job::Entity::find()
        .filter(job::Column::RunId.is_in(runs.iter().map(|run| run.id.clone())))
        .filter(job::Column::Status.eq("building"))
        .all(&transaction)
        .await?
        .into_iter()
        .map(|job| job.run_id)
        .collect();
    let deleted = repo::Entity::delete_by_id(id).exec(&transaction).await?;
    pin_owner::Entity::delete_many()
        .filter(pin_owner::Column::RepoId.eq(id))
        .exec(&transaction)
        .await?;
    root_record::Entity::delete_many()
        .filter(root_record::Column::Id.starts_with(format!("{id}/")))
        .exec(&transaction)
        .await?;
    transaction.commit().await?;
    let source = state.config.state.path.join("sources").join(id);
    if source.exists() {
        tokio::fs::remove_dir_all(source).await?;
    }
    remove(&state.config.build.gc_roots.join("latest").join(id)).await?;
    for run in runs {
        if run.status != "evaluating"
            && !busy.contains(&run.id)
            && !state
                .evaluating
                .lock()
                .map_err(|_| anyhow::anyhow!("evaluation registry panicked"))?
                .contains(&run.id)
        {
            cleanup_run(state, &run.id).await?;
        }
    }
    Ok(deleted.rows_affected != 0)
}

pub async fn recover(state: &AppState) -> Result<()> {
    let _roots = state.roots_lock.lock().await;
    let repos: HashSet<_> = repo::Entity::find()
        .all(&state.db)
        .await?
        .into_iter()
        .map(|repo| repo.id)
        .collect();
    let mut keys = HashSet::new();
    for record in root_record::Entity::find().all(&state.db).await? {
        let (repo, attr) = record
            .id
            .split_once('/')
            .ok_or_else(|| anyhow::anyhow!("invalid root record key"))?;
        crate::server::core::api::validate_repo_component(repo)?;
        ensure!(
            attr.len() == 64 && attr.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "invalid root attribute key"
        );
        if !repos.contains(repo) {
            root_record::Entity::delete_by_id(record.id)
                .exec(&state.db)
                .await?;
            continue;
        }
        let directory = state.config.build.gc_roots.join("latest").join(&record.id);
        if let Some(snapshot) = root_snapshot::Entity::find_by_id(&record.id)
            .one(&state.db)
            .await?
        {
            let outputs: Vec<String> = serde_json::from_value(snapshot.outputs)?;
            retain(&directory, &outputs, &snapshot.generation).await?;
            prune(&directory, outputs.len(), &snapshot.generation).await?;
        } else {
            tracing::warn!(root = %record.id, "retaining legacy roots without a generation snapshot");
        }
        keys.insert(record.id);
    }
    for directory in entries(&state.config.build.gc_roots.join("latest")).await? {
        let repo = directory.file_name().to_string_lossy().into_owned();
        if !repos.contains(&repo) || !directory.file_type().await?.is_dir() {
            remove(&directory.path()).await?;
            continue;
        }
        for attr in entries(&directory.path()).await? {
            if !keys.contains(&format!("{repo}/{}", attr.file_name().to_string_lossy())) {
                remove(&attr.path()).await?;
            }
        }
    }
    let runs = run::Entity::find().all(&state.db).await?;
    let mut active: HashSet<_> = runs
        .into_iter()
        .filter(|run| matches!(run.status.as_str(), "queued" | "evaluating" | "building"))
        .map(|run| run.id)
        .collect();
    active.extend(
        job::Entity::find()
            .filter(job::Column::Status.eq("building"))
            .all(&state.db)
            .await?
            .into_iter()
            .map(|job| job.run_id),
    );
    for base in [
        state.config.state.path.join("gcroots"),
        state.config.build.gc_roots.join("runs"),
    ] {
        for entry in entries(&base).await? {
            if !active.contains(&entry.file_name().to_string_lossy().into_owned()) {
                remove(&entry.path()).await?;
            }
        }
    }
    Ok(())
}

pub async fn cleanup_run(state: &AppState, run_id: &str) -> Result<()> {
    crate::server::core::api::validate_repo_component(run_id)?;
    for path in [
        state.config.state.path.join("gcroots").join(run_id),
        state.config.build.gc_roots.join("runs").join(run_id),
    ] {
        match tokio::fs::remove_dir_all(path).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub async fn available(paths: &[String]) -> Result<bool> {
    if paths.is_empty() {
        return Ok(false);
    }
    for path in paths {
        crate::server::core::eval::validate_store_path(path)?;
    }
    let mut command = Command::new("nix");
    command
        .args(["--extra-experimental-features", "nix-command", "path-info"])
        .args(paths)
        .env("NIX_REMOTE", "daemon");
    Ok(
        crate::server::core::process::output(&mut command, Duration::from_secs(30), 1024 * 1024)
            .await?
            .status
            .success(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[tokio::test]
    async fn older_results_and_partial_promotions_preserve_latest_good_roots() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut config = crate::server::config::Config::default();
        config.state.path = root.path().join("state");
        config.build.gc_roots = root.path().join("roots");
        config.database.url = "sqlite::memory:".into();
        let state = AppState::new(config).await?;
        let repository = crate::server::database::add_repo(&state.db, serde_json::from_value(serde_json::json!({"url":"https://example.org/team/project", "owner":"team", "name":"project"}))?, "test").await?;
        let mut parent = run::Model {
            id: "run".into(),
            repo_id: repository.id.clone(),
            branch: "main".into(),
            commit: "a".repeat(40),
            tree_hash: None,
            status: "building".into(),
            priority: 0,
            created_at: 10,
            started_at: None,
            finished_at: None,
            eval_log_id: None,
            config: Value::Null,
            error: None,
            parent_run_id: None,
            run_number: None,
            attempt: 1,
            pr_number: None,
        };
        let mut job = job::Model {
            id: "first".into(),
            run_id: "run".into(),
            attr: "checks.x86_64-linux.\"slash/name\"".into(),
            system: "x86_64-linux".into(),
            drv_path: String::new(),
            outputs: Value::Null,
            cache_status: "notBuilt".into(),
            status: "building".into(),
            builder: None,
            started_at: None,
            finished_at: None,
            log_id: None,
            error: None,
            attempts: 0,
        };
        let first = "/nix/store/00000000000000000000000000000000-first".to_owned();
        let second = "/nix/store/11111111111111111111111111111111-second".to_owned();
        promote_generation(&state, &parent, &job, std::slice::from_ref(&first), "first").await?;
        let directory = state
            .config
            .build
            .gc_roots
            .join("latest")
            .join(&repository.id)
            .join(hex::encode(Sha256::digest(job.attr.as_bytes())));
        assert_eq!(
            tokio::fs::read_link(directory.join("first-0")).await?,
            PathBuf::from(&first)
        );
        parent.created_at = 9;
        job.id = "older".into();
        promote_generation(
            &state,
            &parent,
            &job,
            std::slice::from_ref(&second),
            "older",
        )
        .await?;
        assert!(!directory.join("older-0").is_symlink());
        parent.created_at = 11;
        job.id = "first".into();
        tokio::fs::create_dir(directory.join("newer-1")).await?;
        assert!(
            promote_generation(
                &state,
                &parent,
                &job,
                &[second.clone(), second.clone()],
                "newer"
            )
            .await
            .is_err()
        );
        assert_eq!(
            tokio::fs::read_link(directory.join("first-0")).await?,
            PathBuf::from(&first)
        );
        recover(&state).await?;
        assert_eq!(std::fs::read_dir(&directory)?.count(), 1);
        assert!(directory.join("first-0").is_symlink());
        promote_generation(
            &state,
            &parent,
            &job,
            std::slice::from_ref(&second),
            "newer",
        )
        .await?;
        assert!(!directory.join("first-0").is_symlink());
        assert_eq!(
            tokio::fs::read_link(directory.join("newer-0")).await?,
            PathBuf::from(&second)
        );
        assert_eq!(std::fs::read_dir(&directory)?.count(), 1);
        tokio::fs::symlink(&first, directory.join("first-0")).await?;
        tokio::fs::remove_file(directory.join("newer-0")).await?;
        recover(&state).await?;
        assert_eq!(std::fs::read_dir(&directory)?.count(), 1);
        assert_eq!(
            tokio::fs::read_link(directory.join("newer-0")).await?,
            PathBuf::from(&second)
        );
        assert!(delete_repo(&state, &repository.id).await?);
        assert!(!directory.exists());
        assert!(root_record::Entity::find().all(&state.db).await?.is_empty());
        assert!(
            root_snapshot::Entity::find()
                .all(&state.db)
                .await?
                .is_empty()
        );
        promote_generation(&state, &parent, &job, &[second], "late").await?;
        assert!(!directory.exists());
        assert!(!delete_repo(&state, &repository.id).await?);
        Ok(())
    }

    #[tokio::test]
    async fn recovery_removes_orphans_but_keeps_legacy_active_and_publication_roots() -> Result<()>
    {
        use sea_orm::{ActiveModelTrait, IntoActiveModel};
        let root = tempfile::tempdir()?;
        let mut config = crate::server::config::Config::default();
        config.state.path = root.path().join("state");
        config.build.gc_roots = root.path().join("roots");
        config.database.url = "sqlite::memory:".into();
        let state = AppState::new(config).await?;
        recover(&state).await?;
        assert!(!state.config.build.gc_roots.exists());
        let repository = crate::server::database::add_repo(&state.db, serde_json::from_value(serde_json::json!({"url":"https://example.org/team/project", "owner":"team", "name":"project"}))?, "test").await?;
        let key = format!("{}/{}", repository.id, "a".repeat(64));
        let legacy = state.config.build.gc_roots.join("latest").join(&key);
        let orphan = state
            .config
            .build
            .gc_roots
            .join("latest/deleted")
            .join("b".repeat(64));
        let unpublished = state
            .config
            .build
            .gc_roots
            .join("latest")
            .join(&repository.id)
            .join("c".repeat(64));
        let publication = state.config.build.gc_roots.join("publish/independent");
        let output = "/nix/store/00000000000000000000000000000000-output";
        for directory in [&legacy, &orphan, &unpublished, &publication] {
            tokio::fs::create_dir_all(directory).await?;
            tokio::fs::symlink(output, directory.join("0")).await?;
        }
        for id in [&key, &format!("deleted/{}", "b".repeat(64))] {
            root_record::ActiveModel {
                id: Set(id.clone()),
                run_created_at: Set(1),
                job_id: Set("missing".into()),
            }
            .insert(&state.db)
            .await?;
        }
        let active =
            crate::server::pipeline::enqueue(&state, &repository.id, "main", &"a".repeat(40))
                .await?
                .unwrap();
        let terminal =
            crate::server::pipeline::enqueue(&state, &repository.id, "feature", &"b".repeat(40))
                .await?
                .unwrap();
        let mut ended = run::Entity::find_by_id(&terminal)
            .one(&state.db)
            .await?
            .unwrap()
            .into_active_model();
        ended.status = Set("cancelled".into());
        ended.update(&state.db).await?;
        for base in [
            state.config.state.path.join("gcroots"),
            state.config.build.gc_roots.join("runs"),
        ] {
            for id in [&active, &terminal, "missing"] {
                tokio::fs::create_dir_all(base.join(id)).await?;
                tokio::fs::symlink(output, base.join(id).join("0")).await?;
            }
        }
        recover(&state).await?;
        assert!(legacy.join("0").is_symlink());
        assert!(!orphan.exists() && !unpublished.exists());
        assert!(publication.join("0").is_symlink());
        assert_eq!(root_record::Entity::find().all(&state.db).await?.len(), 1);
        for base in [
            state.config.state.path.join("gcroots"),
            state.config.build.gc_roots.join("runs"),
        ] {
            assert!(base.join(&active).join("0").is_symlink());
            assert!(!base.join(&terminal).exists() && !base.join("missing").exists());
        }
        assert!(delete_repo(&state, &repository.id).await?);
        assert!(!legacy.exists());
        assert!(publication.join("0").is_symlink());
        assert!(
            !state
                .config
                .state
                .path
                .join("gcroots")
                .join(&active)
                .exists()
        );
        assert!(
            !state
                .config
                .build
                .gc_roots
                .join("runs")
                .join(&active)
                .exists()
        );
        Ok(())
    }

    #[tokio::test]
    async fn promote_skips_adhoc_runs() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut config = crate::server::config::Config::default();
        config.state.path = root.path().join("state");
        config.build.gc_roots = root.path().join("roots");
        config.database.url = "sqlite::memory:".into();
        let state = AppState::new(config).await?;
        let parent = run::Model {
            id: "adhoc-1".into(),
            repo_id: crate::server::api::exec::ADHOC_REPO_ID.into(),
            branch: "adhoc/adhoc-1".into(),
            commit: "a".repeat(40),
            tree_hash: None,
            status: "building".into(),
            priority: 10,
            created_at: 10,
            started_at: None,
            finished_at: None,
            eval_log_id: None,
            config: Value::Null,
            error: None,
            parent_run_id: None,
            run_number: None,
            attempt: 1,
            pr_number: None,
        };
        let job = job::Model {
            id: "job-1".into(),
            run_id: "adhoc-1".into(),
            attr: "pkg::out".into(),
            system: "x86_64-linux".into(),
            drv_path: String::new(),
            outputs: Value::Null,
            cache_status: "notBuilt".into(),
            status: "building".into(),
            builder: None,
            started_at: None,
            finished_at: None,
            log_id: None,
            error: None,
            attempts: 0,
        };
        let out = "/nix/store/00000000000000000000000000000000-out".to_owned();
        promote(&state, &parent, &job, &[out]).await?;
        assert!(root_record::Entity::find().all(&state.db).await?.is_empty());
        assert!(
            !state
                .config
                .build
                .gc_roots
                .join("latest")
                .join(crate::server::api::exec::ADHOC_REPO_ID)
                .exists()
        );
        Ok(())
    }
}
