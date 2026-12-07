use super::*;
use sea_orm::Set;
use serde_json::json;

async fn fixture() -> Result<(
    tempfile::TempDir,
    AppState,
    run::Model,
    job::Model,
    job::Model,
)> {
    let root = tempfile::tempdir()?;
    let mut config = crate::server::config::Config::default();
    config.state.path = root.path().join("state");
    config.build.gc_roots = root.path().join("roots");
    config.database.url = format!(
        "sqlite://{}?mode=rwc",
        root.path().join("test.db").display()
    );
    let state = AppState::new(config).await?;
    let repo = database::add_repo(
        &state.db,
        serde_json::from_value(
            json!({"url":"https://example.org/team/project", "owner":"team", "name":"project"}),
        )?,
        "test",
    )
    .await?;
    let mut parents = Vec::new();
    for (branch, revision, status) in [("main", "a", "failed"), ("feature", "b", "building")] {
        let id = crate::server::pipeline::enqueue(&state, &repo.id, branch, &revision.repeat(40))
            .await?
            .unwrap();
        let mut parent = run::Entity::find_by_id(&id)
            .one(&state.db)
            .await?
            .unwrap()
            .into_active_model();
        parent.tree_hash = Set(Some("c".repeat(40)));
        parent.status = Set(status.into());
        parents.push(parent.update(&state.db).await?);
    }
    let source = job::ActiveModel {
        id: Set("original".into()),
        run_id: Set(parents[0].id.clone()),
        attr: Set("checks.x86_64-linux.fail".into()),
        system: Set("x86_64-linux".into()),
        drv_path: Set(format!("/nix/store/{}-fail.drv", "0".repeat(32))),
        outputs: Set(json!({})),
        cache_status: Set("notBuilt".into()),
        status: Set("failed".into()),
        builder: Set(Some("remote".into())),
        started_at: Set(Some(100)),
        finished_at: Set(Some(200)),
        log_id: Set(None),
        error: Set(Some(
            "nix build exited with exit status: 100: original build failure".into(),
        )),
        attempts: Set(1),
    }
    .insert(&state.db)
    .await?;
    let mut target = source.clone().into_active_model();
    target.id = Set("reused".into());
    target.run_id = Set(parents[1].id.clone());
    target.status = Set("building".into());
    target.finished_at = Set(None);
    target.error = Set(None);
    target.attempts = Set(0);
    target.builder = Set(None);
    let target = target.insert(&state.db).await?;
    job_runtime::ActiveModel {
        id: Set(target.id.clone()),
        ordinal: Set(0),
        cancel_requested: Set(false),
    }
    .insert(&state.db)
    .await?;
    Ok((root, state, parents.remove(1), target, source))
}

fn failure(candidate: Candidate) -> job_reuse::Model {
    match candidate {
        Candidate::Failure(source) => *source,
        _ => panic!("expected failure reuse"),
    }
}

#[test]
fn recognizes_remote_nix_build_failure_without_accepting_generic_exit_one() {
    assert!(reusable_failure(
        "nix build exited with exit status: 1: error: Cannot build '/nix/store/test.drv'.\n       Reason: builder failed with exit code 9."
    ));
    assert!(reusable_failure(
        "nix build exited with exit status: 1: error: builder for '/nix/store/test.drv' failed with exit code 2"
    ));
    assert!(!reusable_failure(
        "nix build exited with exit status: 1: unknown failure"
    ));
    assert!(!reusable_failure(
        "nix build exited with exit status: 1: Reason: builder failed with exit code 137."
    ));
    assert!(!reusable_failure(
        "nix build exited with exit status: 1: Reason: builder failed with exit code 1. Connection reset by peer"
    ));
}

#[tokio::test]
async fn aliases_share_build_failures_but_not_infrastructure_or_publication_errors() -> Result<()> {
    let (_root, state, parent, target, source) = fixture().await?;
    let mut alias = source.into_active_model();
    alias.id = Set("alias-source".into());
    alias.run_id = Set(parent.id.clone());
    alias.attr = Set("packages.x86_64-linux.alias".into());
    alias.insert(&state.db).await?;
    let shared = failure(lookup(&state, &parent, &target).await?);
    assert_eq!(shared.source_job_id, "alias-source");
    assert_eq!(shared.source_run_id, parent.id);
    for error in [
        "Connection refused",
        "publication failed",
        "build cancelled",
        "build exceeded max silent time",
    ] {
        job::Entity::update_many()
            .col_expr(job::Column::Error, Expr::value(error))
            .filter(job::Column::Id.eq("alias-source"))
            .exec(&state.db)
            .await?;
        assert!(super::alias(&state, &parent, &target).await?.is_none());
    }
    Ok(())
}

#[tokio::test]
async fn infrastructure_failures_are_not_reused_even_through_old_replay_records() -> Result<()> {
    let (_root, state, parent, target, source) = fixture().await?;
    for error in [
        "build exceeded max silent time",
        "build timed out",
        "build cancelled",
        "no enabled builder for aarch64-linux",
        "daemon restarted",
        "nix build exited with exit status: 101: build timed out",
        "nix build exited with exit status: 1: Connection reset by peer",
        "nix build exited with exit status: 100: builder killed by signal 9",
        "nix build exited with exit status: 100: No space left on device",
        "nix build exited with exit status: 100: out of memory",
    ] {
        job::Entity::update_many()
            .col_expr(job::Column::Error, Expr::value(error))
            .filter(job::Column::Id.eq(&source.id))
            .exec(&state.db)
            .await?;
        assert!(
            matches!(lookup(&state, &parent, &target).await?, Candidate::None),
            "{error}"
        );
    }
    job_reuse::ActiveModel {
        id: Set(source.id.clone()),
        source_run_id: Set("older-run".into()),
        source_job_id: Set("older-job".into()),
        source_log_id: Set(None),
        source_finished_at: Set(100),
        source_error: Set(Some("build exceeded max silent time".into())),
    }
    .insert(&state.db)
    .await?;
    job::Entity::update_many()
        .col_expr(
            job::Column::Error,
            Expr::value("nix build exited with exit status: 100: previous failure"),
        )
        .filter(job::Column::Id.eq(&source.id))
        .exec(&state.db)
        .await?;
    assert!(matches!(
        lookup(&state, &parent, &target).await?,
        Candidate::None
    ));
    Ok(())
}

#[tokio::test]
async fn failure_lookup_is_scoped_and_ignores_cancelled_or_unfinished_sources() -> Result<()> {
    let (_root, state, parent, target, source) = fixture().await?;
    assert_eq!(
        failure(lookup(&state, &parent, &target).await?).source_job_id,
        source.id
    );
    for field in ["attr", "system", "drv", "cache"] {
        let mut changed = target.clone();
        match field {
            "attr" => changed.attr = "other".into(),
            "system" => changed.system = "aarch64-linux".into(),
            "drv" => changed.drv_path.push('x'),
            _ => changed.cache_status = "cached".into(),
        }
        assert!(matches!(
            lookup(&state, &parent, &changed).await?,
            Candidate::None
        ));
    }
    for field in ["tree", "repo", "run"] {
        let mut changed = parent.clone();
        match field {
            "tree" => changed.tree_hash = Some("d".repeat(40)),
            "repo" => changed.repo_id = "other".into(),
            _ => changed.id = source.run_id.clone(),
        }
        assert!(matches!(
            lookup(&state, &changed, &target).await?,
            Candidate::None
        ));
    }
    run::Entity::update_many()
        .col_expr(run::Column::Status, Expr::value("cancelled"))
        .filter(run::Column::Id.eq(&source.run_id))
        .exec(&state.db)
        .await?;
    assert!(matches!(
        lookup(&state, &parent, &target).await?,
        Candidate::None
    ));
    run::Entity::update_many()
        .col_expr(run::Column::Status, Expr::value("failed"))
        .filter(run::Column::Id.eq(&source.run_id))
        .exec(&state.db)
        .await?;
    job::Entity::update_many()
        .col_expr(job::Column::FinishedAt, Expr::value(Option::<i64>::None))
        .filter(job::Column::Id.eq(&source.id))
        .exec(&state.db)
        .await?;
    assert!(matches!(
        lookup(&state, &parent, &target).await?,
        Candidate::None
    ));
    Ok(())
}

#[tokio::test]
async fn migration_preserves_existing_results_and_defaults_to_reuse() -> Result<()> {
    use sea_orm_migration::MigratorTrait;
    let (_root, state, parent, target, source) = fixture().await?;
    database::migrations::rollback_before(&state.db, "m0007_result_reuse").await?;
    database::migrations::Migrator::up(&state.db, None).await?;
    assert_eq!(
        job::Entity::find_by_id(&source.id).one(&state.db).await?,
        Some(source.clone())
    );
    assert_eq!(
        failure(lookup(&state, &parent, &target).await?).source_job_id,
        source.id
    );
    assert!(run_policy::Entity::find().all(&state.db).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn manual_bypass_is_durable_and_reuse_metadata_is_independent_of_source_jobs() -> Result<()> {
    let (_root, state, parent, target, source) = fixture().await?;
    let selected = failure(lookup(&state, &parent, &target).await?);
    selected
        .clone()
        .into_active_model()
        .insert(&state.db)
        .await?;
    run_policy::ActiveModel {
        id: Set(parent.id.clone()),
        reuse_failures: Set(false),
    }
    .insert(&state.db)
    .await?;
    let config = (*state.config).clone();
    state.db.close().await?;
    let state = AppState::new(config).await?;
    assert!(matches!(
        lookup(&state, &parent, &target).await?,
        Candidate::None
    ));
    job::Entity::delete_by_id(source.id).exec(&state.db).await?;
    assert_eq!(
        job_reuse::Entity::find_by_id(&target.id)
            .one(&state.db)
            .await?,
        Some(selected)
    );
    run::Entity::delete_by_id(&parent.id)
        .exec(&state.db)
        .await?;
    assert!(job_reuse::Entity::find().all(&state.db).await?.is_empty());
    assert!(run_policy::Entity::find().all(&state.db).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn repeated_reuse_keeps_original_provenance_and_latest_result_wins() -> Result<()> {
    let (_root, state, parent, target, source) = fixture().await?;
    let first = failure(lookup(&state, &parent, &target).await?);
    first.clone().into_active_model().insert(&state.db).await?;
    job::Entity::update_many()
        .col_expr(job::Column::Status, Expr::value("failed"))
        .col_expr(job::Column::FinishedAt, Expr::value(300))
        .filter(job::Column::Id.eq(&target.id))
        .exec(&state.db)
        .await?;
    let mut third_parent = parent.clone();
    third_parent.id = "third".into();
    let third = failure(lookup(&state, &third_parent, &target).await?);
    assert_eq!(third, first);
    job::Entity::delete_by_id(&source.id)
        .exec(&state.db)
        .await?;
    assert_eq!(
        failure(lookup(&state, &third_parent, &target).await?),
        first
    );
    let mut fresh = source.clone().into_active_model();
    fresh.id = Set("fresh".into());
    fresh.finished_at = Set(Some(250));
    fresh.error = Set(Some(
        "nix build exited with exit status: 100: new actual result".into(),
    ));
    fresh.insert(&state.db).await?;
    assert_eq!(
        failure(lookup(&state, &third_parent, &target).await?).source_job_id,
        "fresh"
    );
    job::Entity::update_many()
        .col_expr(job::Column::Status, Expr::value("cached"))
        .filter(job::Column::Id.eq("fresh"))
        .exec(&state.db)
        .await?;
    assert!(matches!(
        lookup(&state, &third_parent, &target).await?,
        Candidate::None
    ));
    Ok(())
}

#[tokio::test]
async fn replay_copies_logs_and_commits_failure_with_cancel_and_generation_guards() -> Result<()> {
    let (_root, state, parent, target, original) = fixture().await?;
    let source_path = state.config.state.path.join("logs/source");
    let live = state
        .logs
        .create("source", source_path.clone(), 1024)
        .await?;
    live.append(b"compiler diagnostic\n".to_vec()).await?;
    log::ActiveModel {
        id: Set("source".into()),
        path: Set(source_path.to_string_lossy().into_owned()),
        size: Set(0),
        truncated: Set(false),
    }
    .insert(&state.db)
    .await?;
    crate::server::logs::finish(&state, "source", &live).await?;
    job::Entity::update_many()
        .col_expr(job::Column::LogId, Expr::value("source"))
        .filter(job::Column::Id.eq(&original.id))
        .exec(&state.db)
        .await?;
    let source = failure(lookup(&state, &parent, &target).await?);
    let path = state.config.state.path.join("logs/replay");
    let capture = state.logs.create("replay", path.clone(), 1024).await?;
    replay_log(&state, &source, &capture).await?;
    capture.close().await?;
    let text = String::from_utf8(state.logs.snapshot("replay", &path).await?.bytes)?;
    assert!(
        text.contains("compiler diagnostic")
            && text.contains("reusing failed result")
            && text.contains("original build failure")
    );
    log::ActiveModel {
        id: Set("replay".into()),
        path: Set(path.to_string_lossy().into_owned()),
        size: Set(0),
        truncated: Set(false),
    }
    .insert(&state.db)
    .await?;
    job::Entity::update_many()
        .col_expr(job::Column::LogId, Expr::value("replay"))
        .filter(job::Column::Id.eq(&target.id))
        .exec(&state.db)
        .await?;
    finish_failure(&state, source.clone(), "obsolete", false).await?;
    assert!(job_reuse::Entity::find().all(&state.db).await?.is_empty());
    job_runtime::Entity::update_many()
        .col_expr(job_runtime::Column::CancelRequested, Expr::value(true))
        .exec(&state.db)
        .await?;
    finish_failure(&state, source.clone(), "replay", false).await?;
    assert_eq!(
        job::Entity::find_by_id(&target.id)
            .one(&state.db)
            .await?
            .unwrap()
            .status,
        "skipped"
    );
    assert!(job_reuse::Entity::find().all(&state.db).await?.is_empty());
    job_runtime::Entity::update_many()
        .col_expr(job_runtime::Column::CancelRequested, Expr::value(false))
        .exec(&state.db)
        .await?;
    job::Entity::update_many()
        .col_expr(job::Column::Status, Expr::value("building"))
        .filter(job::Column::Id.eq(&target.id))
        .exec(&state.db)
        .await?;
    finish_failure(&state, source.clone(), "replay", false).await?;
    let finished = job::Entity::find_by_id(&target.id)
        .one(&state.db)
        .await?
        .unwrap();
    assert_eq!((finished.status.as_str(), finished.attempts), ("failed", 0));
    assert_eq!(finished.error, original.error);
    assert_eq!(
        job_reuse::Entity::find_by_id(&target.id)
            .one(&state.db)
            .await?,
        Some(source)
    );
    drop(live);
    tokio::fs::remove_dir_all(&source_path).await?;
    let missing_path = state.config.state.path.join("logs/missing");
    let missing = state
        .logs
        .create("missing", missing_path.clone(), 1024)
        .await?;
    let source = job_reuse::Entity::find_by_id(&target.id)
        .one(&state.db)
        .await?
        .unwrap();
    replay_log(&state, &source, &missing).await?;
    missing.close().await?;
    let text = String::from_utf8(state.logs.snapshot("missing", &missing_path).await?.bytes)?;
    assert!(text.contains("source log unavailable") && text.contains("original build failure"));
    Ok(())
}
