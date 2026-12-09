use super::*;
use crate::server::database::entities::log;
use sea_orm::{IntoActiveModel, PaginatorTrait};
use sea_orm_migration::MigratorTrait;
use serde_json::json;

const OUT: &str = "/nix/store/11111111111111111111111111111111-out";
const DEV: &str = "/nix/store/00000000000000000000000000000000-dev";

async fn fixture(
    commands: Vec<Vec<String>>,
    publishing: bool,
) -> Result<(tempfile::TempDir, AppState, run::Model, job::Model)> {
    let root = tempfile::tempdir()?;
    let mut config = crate::server::config::Config::default();
    config.state.path = root.path().join("state");
    config.build.gc_roots = root.path().join("roots");
    config.build.post_build = commands;
    config.database.url = format!(
        "sqlite://{}?mode=rwc",
        root.path().join("server.db").display()
    );
    if publishing {
        config.publish.bank_endpoint = Some("http://127.0.0.1:1".parse()?);
        config.publish.upstream = "http://127.0.0.1:1".parse()?;
        let token = root.path().join("bank-token");
        std::fs::write(&token, "fixture-bank-token")?;
        config.publish.bank_token_file = Some(token);
    }
    let state = AppState::new(config).await?;
    let repo = database::add_repo(
        &state.db,
        serde_json::from_value(
            json!({"url":"https://example.org/team/project", "owner":"team", "name":"project"}),
        )?,
        "test",
    )
    .await?;
    let id = crate::server::pipeline::enqueue(&state, &repo.id, "main", &"a".repeat(40))
        .await?
        .unwrap();
    let mut parent = run::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .unwrap()
        .into_active_model();
    parent.status = Set("building".into());
    parent.config = Set(RepoConfig::default().snapshot()?);
    let parent = parent.update(&state.db).await?;
    let generation = uuid::Uuid::new_v4().to_string();
    log::ActiveModel {
        id: Set(generation.clone()),
        path: Set("unused".into()),
        size: Set(0),
        truncated: Set(false),
    }
    .insert(&state.db)
    .await?;
    let target = job::ActiveModel {
        id: Set("job".into()),
        run_id: Set(parent.id.clone()),
        attr: Set("checks.x86_64-linux.pkg".into()),
        system: Set("x86_64-linux".into()),
        drv_path: Set(format!("{OUT}.drv")),
        outputs: Set(json!({"out": OUT})),
        cache_status: Set("notBuilt".into()),
        status: Set("building".into()),
        builder: Set(None),
        started_at: Set(Some(database::now())),
        finished_at: Set(None),
        log_id: Set(Some(generation)),
        error: Set(None),
        attempts: Set(1),
    }
    .insert(&state.db)
    .await?;
    job_runtime::ActiveModel {
        id: Set(target.id.clone()),
        ordinal: Set(0),
        cancel_requested: Set(false),
    }
    .insert(&state.db)
    .await?;
    Ok((root, state, parent, target))
}

async fn handoff(
    state: &AppState,
    parent: &run::Model,
    target: &job::Model,
) -> Result<(publish_queue::Model, publish_payload::Model, Snapshot)> {
    assert!(
        enqueue(
            state,
            parent,
            target,
            target.log_id.as_deref().unwrap(),
            BTreeMap::from([("dev".into(), DEV.into()), ("out".into(), OUT.into())]),
            false
        )
        .await?
    );
    let queued = publish_queue::Entity::find().one(&state.db).await?.unwrap();
    let payload = publish_payload::Entity::find_by_id(&queued.id)
        .one(&state.db)
        .await?
        .unwrap();
    let snapshot = serde_json::from_value(payload.snapshot.clone())?;
    Ok((queued, payload, snapshot))
}

async fn wait_for(
    state: &AppState,
    id: &str,
    predicate: impl Fn(&publish_queue::Model) -> bool,
) -> Result<publish_queue::Model> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let queued = publish_queue::Entity::find_by_id(id)
                .one(&state.db)
                .await?
                .unwrap();
            if predicate(&queued) {
                return Ok(queued);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await?
}

#[tokio::test]
async fn snapshots_survive_reopen_repo_deletion_and_protect_all_outputs() -> Result<()> {
    let (_root, state, parent, target) = fixture(vec![vec!["true".into()]], false).await?;
    let (queued, _, snapshot) = handoff(&state, &parent, &target).await?;
    assert_eq!(snapshot.primary()?, OUT);
    let directory = root_directory(&state, &queued.id)?;
    assert_eq!(
        tokio::fs::read_link(directory.join("0")).await?,
        PathBuf::from(DEV)
    );
    assert_eq!(
        tokio::fs::read_link(directory.join("1")).await?,
        PathBuf::from(OUT)
    );
    crate::server::roots::cleanup_run(&state, &parent.id).await?;
    scheduler::finish_run(&state, &parent.id).await?;
    assert!(directory.exists());
    let config = (*state.config).clone();
    state.db.close().await?;
    let state = AppState::new(config).await?;
    recover(&state).await?;
    scheduler::recover(&state).await?;
    assert_eq!(
        job::Entity::find_by_id(&target.id)
            .one(&state.db)
            .await?
            .unwrap()
            .status,
        "building"
    );
    assert_eq!(
        run::Entity::find_by_id(&parent.id)
            .one(&state.db)
            .await?
            .unwrap()
            .status,
        "building"
    );
    repo::Entity::delete_by_id(&parent.repo_id)
        .exec(&state.db)
        .await?;
    assert!(
        job::Entity::find_by_id(&target.id)
            .one(&state.db)
            .await?
            .is_none()
    );
    assert!(
        publish_queue::Entity::find_by_id(&queued.id)
            .one(&state.db)
            .await?
            .is_some()
    );
    assert!(
        publish_payload::Entity::find_by_id(&queued.id)
            .one(&state.db)
            .await?
            .is_some()
    );
    let (stop, stopped) = watch::channel(false);
    let worker = tokio::spawn(run_loop(state.clone(), stopped));
    wait_for(&state, &queued.id, |row| row.status == "succeeded").await?;
    stop.send(true)?;
    worker.await?;
    recover(&state).await?;
    assert!(!directory.exists());
    Ok(())
}

fn existing_store_path() -> String {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .find_map(|entry| {
            let text = entry.to_str()?;
            let rest = text.strip_prefix("/nix/store/")?;
            let top = rest.split('/').next()?;
            let candidate = format!("/nix/store/{top}");
            crate::server::core::eval::validate_store_path(&candidate)
                .ok()
                .map(|()| candidate)
        })
        .unwrap_or_else(|| OUT.to_owned())
}

#[tokio::test]
async fn publication_retry_is_durable_and_cancellation_ignores_backoff() -> Result<()> {
    let (_root, state, parent, target) = fixture(vec![], true).await?;
    let store_path = existing_store_path();
    assert!(
        enqueue(
            &state,
            &parent,
            &target,
            target.log_id.as_deref().unwrap(),
            BTreeMap::from([("out".into(), store_path)]),
            false
        )
        .await?
    );
    let queued = publish_queue::Entity::find().one(&state.db).await?.unwrap();
    let (stop, stopped) = watch::channel(false);
    let worker = tokio::spawn(run_loop(state.clone(), stopped));
    let failed = wait_for(&state, &queued.id, |row| row.last_error.is_some()).await?;
    assert_eq!(failed.attempts, 1);
    assert_eq!(failed.status, "queued");
    assert!(failed.next_attempt_at > database::now());
    assert_eq!(
        job::Entity::find_by_id(&target.id)
            .one(&state.db)
            .await?
            .unwrap()
            .status,
        "building"
    );
    assert_eq!(pin_generation::Entity::find().count(&state.db).await?, 0);
    job_runtime::Entity::update_many()
        .col_expr(job_runtime::Column::CancelRequested, Expr::value(true))
        .exec(&state.db)
        .await?;
    run::Entity::update_many()
        .col_expr(run::Column::Status, Expr::value("cancelled"))
        .exec(&state.db)
        .await?;
    let cancelled = wait_for(&state, &queued.id, |row| row.status == "cancelled").await?;
    stop.send(true)?;
    worker.await?;
    assert_eq!(cancelled.attempts, 1);
    assert_eq!(
        job::Entity::find_by_id(&target.id)
            .one(&state.db)
            .await?
            .unwrap()
            .status,
        "skipped"
    );
    assert!(!root_directory(&state, &queued.id)?.exists());
    Ok(())
}

#[tokio::test]
async fn post_commands_resume_from_checkpoint_with_immutable_context() -> Result<()> {
    let (_root, state, parent, target) = fixture(vec![
        vec!["sh".into(), "-c".into(), "printf 'first\\n' >> first".into()],
        vec!["sh".into(), "-c".into(), "test -f allow || { echo private-diagnostic >&2; exit 1; }; printf '%s\\n' \"$CI_OUT\" \"$CI_REVISION\" \"$CI_PUBLICATION_ID\" \"$CI_OUTPUTS\" > context".into()],
    ], false).await?;
    let (queued, _, _) = handoff(&state, &parent, &target).await?;
    let (stop, stopped) = watch::channel(false);
    let worker = tokio::spawn(run_loop(state.clone(), stopped));
    let waiting = wait_for(&state, &queued.id, |row| row.last_error.is_some()).await?;
    stop.send(true)?;
    worker.await?;
    assert!(!waiting.last_error.unwrap().contains("private-diagnostic"));
    assert_eq!(
        (waiting.status.as_str(), waiting.attempts),
        ("post-build", 1)
    );
    assert!(waiting.next_attempt_at > database::now());
    let mut config = (*state.config).clone();
    config.publish.max_attempts = 1;
    state.db.close().await?;
    let state = AppState::new(config).await?;
    publish_queue::Entity::update_many()
        .col_expr(publish_queue::Column::NextAttemptAt, Expr::value(0))
        .exec(&state.db)
        .await?;
    let (stop, stopped) = watch::channel(false);
    let worker = tokio::spawn(run_loop(state.clone(), stopped));
    let failed = wait_for(&state, &queued.id, |row| row.status == "failed").await?;
    stop.send(true)?;
    worker.await?;
    assert_eq!(failed.attempts, 2);
    let job = job::Entity::find_by_id(&target.id)
        .one(&state.db)
        .await?
        .unwrap();
    assert_eq!(job.status, "failed");
    assert!(job.error.unwrap().starts_with("publication failed:"));
    assert_eq!(
        run::Entity::find_by_id(&parent.id)
            .one(&state.db)
            .await?
            .unwrap()
            .status,
        "failed"
    );
    assert!(!root_directory(&state, &queued.id)?.exists());
    assert_eq!(
        publish_payload::Entity::find_by_id(&queued.id)
            .one(&state.db)
            .await?
            .unwrap()
            .post_index,
        1
    );
    let mut config = (*state.config).clone();
    config.build.post_build = vec![vec!["false".into()]];
    state.db.close().await?;
    let state = AppState::new(config).await?;
    recover(&state).await?;
    scheduler::recover(&state).await?;
    job::Entity::update_many()
        .col_expr(job::Column::Outputs, Expr::value(json!([DEV])))
        .exec(&state.db)
        .await?;
    tokio::fs::write(state.config.state.path.join("allow"), "").await?;
    assert!(retry_failed(&state, &queued.id).await?);
    assert!(retry_failed(&state, &queued.id).await.is_err());
    let (stop, stopped) = watch::channel(false);
    let worker = tokio::spawn(run_loop(state.clone(), stopped));
    wait_for(&state, &queued.id, |row| row.status == "succeeded").await?;
    stop.send(true)?;
    worker.await?;
    assert_eq!(
        tokio::fs::read_to_string(state.config.state.path.join("first")).await?,
        "first\n"
    );
    let context = tokio::fs::read_to_string(state.config.state.path.join("context")).await?;
    let lines: Vec<_> = context.lines().collect();
    assert_eq!(lines[0], OUT);
    assert_eq!(lines[1], parent.commit);
    assert_eq!(lines[2], queued.id);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(lines[3])?,
        json!({"out":OUT, "dev":DEV})
    );
    scheduler::finish_run(&state, &parent.id).await?;
    assert_eq!(
        run::Entity::find_by_id(&parent.id)
            .one(&state.db)
            .await?
            .unwrap()
            .status,
        "succeeded"
    );
    Ok(())
}

#[tokio::test]
async fn late_completion_cannot_overwrite_a_different_attempt() -> Result<()> {
    let (_root, state, parent, target) = fixture(vec![vec!["true".into()]], false).await?;
    let (queued, _, snapshot) = handoff(&state, &parent, &target).await?;
    job::Entity::update_many()
        .col_expr(job::Column::LogId, Expr::value(Option::<String>::None))
        .exec(&state.db)
        .await?;
    assert!(
        !owns_attempt(
            &state,
            &job::Entity::find_by_id(&target.id)
                .one(&state.db)
                .await?
                .unwrap()
        )
        .await?
    );
    finish(&state, &queued, &snapshot, false).await?;
    assert_eq!(
        job::Entity::find_by_id(&target.id)
            .one(&state.db)
            .await?
            .unwrap()
            .status,
        "building"
    );
    assert_eq!(
        run::Entity::find_by_id(&parent.id)
            .one(&state.db)
            .await?
            .unwrap()
            .status,
        "building"
    );
    Ok(())
}

#[tokio::test]
async fn pin_reservation_survives_crash_before_http_and_rejects_older_work() -> Result<()> {
    let (_root, state, parent, target) = fixture(vec![vec!["true".into()]], false).await?;
    let (queued, payload, snapshot) = handoff(&state, &parent, &target).await?;
    let endpoint = "https://cache.example.org".parse()?;
    assert!(reserve_pin(&state, &endpoint, "pkg", &queued, &payload, &snapshot).await?);
    let config = (*state.config).clone();
    state.db.close().await?;
    let state = AppState::new(config).await?;
    let mut older = snapshot.clone();
    older.run_created_at -= 1;
    assert!(
        !reserve_pin(
            &state,
            &"https://cache.example.org/".parse()?,
            "pkg",
            &queued,
            &payload,
            &older
        )
        .await?
    );
    assert!(reserve_pin(&state, &endpoint, "pkg", &queued, &payload, &snapshot).await?);
    assert!(reserve_pin(&state, &endpoint, "different", &queued, &payload, &older).await?);
    assert!(
        reserve_pin(
            &state,
            &"https://other.example.org".parse()?,
            "pkg",
            &queued,
            &payload,
            &older
        )
        .await?
    );
    Ok(())
}

#[tokio::test]
async fn migration_preserves_legacy_rows_and_allows_multiple_attempts() -> Result<()> {
    let (_root, state, _parent, target) = fixture(vec![], false).await?;
    database::migrations::rollback_before(&state.db, "m0005_publish_snapshots").await?;
    let old = publish_queue::ActiveModel {
        id: Set("legacy".into()),
        job_id: Set(target.id.clone()),
        target_cache: Set("packages".into()),
        pin_name: Set(None),
        attempts: Set(2),
        last_error: Set(Some("old error".into())),
        next_attempt_at: Set(123),
        status: Set("queued".into()),
    }
    .insert(&state.db)
    .await?;
    database::migrations::Migrator::up(&state.db, None).await?;
    assert_eq!(
        publish_queue::Entity::find_by_id("legacy")
            .one(&state.db)
            .await?
            .unwrap(),
        old
    );
    let mut another = old.clone().into_active_model();
    another.id = Set("another".into());
    another.insert(&state.db).await?;
    job::Entity::delete_by_id(&target.id)
        .exec(&state.db)
        .await?;
    assert_eq!(publish_queue::Entity::find().count(&state.db).await?, 2);
    recover(&state).await?;
    assert_eq!(
        publish_queue::Entity::find_by_id("legacy")
            .one(&state.db)
            .await?
            .unwrap()
            .status,
        "blocked"
    );
    assert!(
        database::migrations::rollback_before(&state.db, "m0005_publish_snapshots")
            .await
            .is_err()
    );
    assert_eq!(publish_queue::Entity::find().count(&state.db).await?, 2);
    Ok(())
}

#[test]
fn retry_delay_is_bounded_even_after_long_outages() {
    assert_eq!(backoff(1), 5000);
    assert_eq!(backoff(2), 10000);
    assert_eq!(backoff(i32::MAX), 3_600_000);
}

#[tokio::test]
async fn empty_recovery_does_not_create_gc_root_directories() -> Result<()> {
    let (_root, state, _, _) = fixture(vec![], false).await?;
    recover(&state).await?;
    assert!(!state.config.build.gc_roots.exists());
    Ok(())
}

#[tokio::test]
async fn cancelling_live_post_command_kills_its_descendants() -> Result<()> {
    let (_root, state, parent, target) = fixture(
        vec![vec![
            "sh".into(),
            "-c".into(),
            "touch started; (sleep 2; touch escaped) & wait".into(),
        ]],
        false,
    )
    .await?;
    let (queued, _, _) = handoff(&state, &parent, &target).await?;
    let (stop, stopped) = watch::channel(false);
    let worker = tokio::spawn(run_loop(state.clone(), stopped));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !state.config.state.path.join("started").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    job_runtime::Entity::update_many()
        .col_expr(job_runtime::Column::CancelRequested, Expr::value(true))
        .exec(&state.db)
        .await?;
    wait_for(&state, &queued.id, |row| row.status == "cancelled").await?;
    stop.send(true)?;
    worker.await?;
    tokio::time::sleep(Duration::from_millis(2200)).await;
    assert!(!state.config.state.path.join("escaped").exists());
    assert!(!root_directory(&state, &queued.id)?.exists());
    Ok(())
}

async fn sibling(state: &AppState, parent: &run::Model, id: &str) -> Result<job::Model> {
    let generation = uuid::Uuid::new_v4().to_string();
    log::ActiveModel {
        id: Set(generation.clone()),
        path: Set("unused".into()),
        size: Set(0),
        truncated: Set(false),
    }
    .insert(&state.db)
    .await?;
    let target = job::ActiveModel {
        id: Set(id.into()),
        run_id: Set(parent.id.clone()),
        attr: Set(format!("checks.x86_64-linux.{id}")),
        system: Set("x86_64-linux".into()),
        drv_path: Set(format!("{OUT}.drv")),
        outputs: Set(json!({"out": OUT})),
        cache_status: Set("notBuilt".into()),
        status: Set("building".into()),
        builder: Set(None),
        started_at: Set(Some(database::now())),
        finished_at: Set(None),
        log_id: Set(Some(generation)),
        error: Set(None),
        attempts: Set(1),
    }
    .insert(&state.db)
    .await?;
    job_runtime::ActiveModel {
        id: Set(target.id.clone()),
        ordinal: Set(1),
        cancel_requested: Set(false),
    }
    .insert(&state.db)
    .await?;
    let outputs = BTreeMap::from([("out".into(), OUT.into())]);
    assert!(
        enqueue(
            state,
            parent,
            &target,
            target.log_id.as_deref().unwrap(),
            outputs,
            false
        )
        .await?
    );
    Ok(target)
}

async fn publication(state: &AppState, job: &str) -> Result<publish_queue::Model> {
    Ok(publish_queue::Entity::find()
        .filter(publish_queue::Column::JobId.eq(job))
        .one(&state.db)
        .await?
        .unwrap())
}

#[tokio::test]
async fn transient_failures_stop_at_the_attempt_limit_and_release_the_run() -> Result<()> {
    let (_root, state, parent, target) = fixture(vec![], true).await?;
    let (queued, _, _) = handoff(&state, &parent, &target).await?;
    let error = anyhow::anyhow!("connection refused");
    for attempt in 1..=state.config.publish.max_attempts {
        publish_queue::Entity::update_many()
            .col_expr(publish_queue::Column::Attempts, Expr::value(attempt))
            .exec(&state.db)
            .await?;
        retry(&state, &queued, &error).await?;
        let row = publish_queue::Entity::find_by_id(&queued.id)
            .one(&state.db)
            .await?
            .unwrap();
        let expected = if attempt < state.config.publish.max_attempts {
            "queued"
        } else {
            "failed"
        };
        assert_eq!(row.status, expected, "attempt {attempt}");
    }
    let job = job::Entity::find_by_id(&target.id)
        .one(&state.db)
        .await?
        .unwrap();
    assert_eq!(job.status, "failed");
    assert_eq!(
        job.error.as_deref(),
        Some("publication failed: connection refused")
    );
    let run = run::Entity::find_by_id(&parent.id)
        .one(&state.db)
        .await?
        .unwrap();
    assert_eq!(run.status, "failed");
    assert!(!root_directory(&state, &queued.id)?.exists());
    Ok(())
}

#[tokio::test]
async fn permanent_failures_fail_on_the_first_attempt() -> Result<()> {
    let (_root, state, parent, target) = fixture(vec![], true).await?;
    let (queued, _, _) = handoff(&state, &parent, &target).await?;
    publish_queue::Entity::update_many()
        .col_expr(publish_queue::Column::Attempts, Expr::value(1))
        .exec(&state.db)
        .await?;
    let error = crate::server::core::publish::permanent(anyhow::anyhow!("unauthorized"));
    retry(&state, &queued, &error).await?;
    let row = publish_queue::Entity::find_by_id(&queued.id)
        .one(&state.db)
        .await?
        .unwrap();
    assert_eq!(row.status, "failed");
    assert_eq!(row.attempts, 1);
    Ok(())
}

#[tokio::test]
async fn publications_run_concurrently_except_for_a_shared_pin_and_cancel_alone() -> Result<()> {
    let wait =
        "touch \"started-$CI_JOB_ID\"; while [ ! -f \"release-$CI_JOB_ID\" ]; do sleep 0.02; done";
    let (_root, state, parent, first) =
        fixture(vec![vec!["sh".into(), "-c".into(), wait.into()]], false).await?;
    handoff(&state, &parent, &first).await?;
    let second = sibling(&state, &parent, "second").await?;
    let third = sibling(&state, &parent, "third").await?;
    publish_queue::Entity::update_many()
        .col_expr(publish_queue::Column::PinName, Expr::value("shared"))
        .filter(publish_queue::Column::JobId.is_in([second.id.clone(), third.id.clone()]))
        .exec(&state.db)
        .await?;
    let path = |name: &str| state.config.state.path.join(name);
    let (stop, stopped) = watch::channel(false);
    let worker = tokio::spawn(run_loop(state.clone(), stopped));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !(path(&format!("started-{}", first.id)).exists()
            && path("started-second").exists() | path("started-third").exists())
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!(path("started-second").exists() && path("started-third").exists()));
    job_runtime::Entity::update_many()
        .col_expr(job_runtime::Column::CancelRequested, Expr::value(true))
        .filter(job_runtime::Column::Id.eq(&first.id))
        .exec(&state.db)
        .await?;
    let cancelled = publication(&state, &first.id).await?;
    wait_for(&state, &cancelled.id, |row| row.status == "cancelled").await?;
    let (running, waiting) = if path("started-second").exists() {
        ("second", "third")
    } else {
        ("third", "second")
    };
    tokio::fs::write(path(&format!("release-{running}")), "").await?;
    wait_for(&state, &publication(&state, running).await?.id, |row| {
        row.status == "succeeded"
    })
    .await?;
    tokio::fs::write(path(&format!("release-{waiting}")), "").await?;
    wait_for(&state, &publication(&state, waiting).await?.id, |row| {
        row.status == "succeeded"
    })
    .await?;
    stop.send(true)?;
    worker.await?;
    Ok(())
}

#[tokio::test]
async fn pins_belong_to_the_first_repository_that_publishes_them() -> Result<()> {
    let (_root, state, parent, target) = fixture(vec![vec!["true".into()]], false).await?;
    let (queued, payload, snapshot) = handoff(&state, &parent, &target).await?;
    let endpoint = "https://cache.example.org".parse()?;
    assert!(reserve_pin(&state, &endpoint, "pkg", &queued, &payload, &snapshot).await?);
    let other = database::add_repo(
        &state.db,
        serde_json::from_value(
            json!({"url":"https://example.org/team/other", "owner":"team", "name":"other"}),
        )?,
        "test",
    )
    .await?;
    let mut intruder = snapshot.clone();
    intruder.repo_id = other.id.clone();
    intruder.run_created_at += 1;
    let error = reserve_pin(&state, &endpoint, "pkg", &queued, &payload, &intruder)
        .await
        .unwrap_err();
    assert!(crate::server::core::publish::is_permanent(&error));
    assert!(
        format!("{error:#}").contains("owned by team/project"),
        "{error:#}"
    );
    assert!(reserve_pin(&state, &endpoint, "pkg", &queued, &payload, &snapshot).await?);
    pin_owner::Entity::delete_many().exec(&state.db).await?;
    recover(&state).await?;
    assert_eq!(pin_owner::Entity::find().count(&state.db).await?, 0);
    assert!(reserve_pin(&state, &endpoint, "pkg", &queued, &payload, &intruder).await?);
    let owner = pin_owner::Entity::find().one(&state.db).await?.unwrap();
    assert_eq!(owner.repo_id, other.id);
    assert_eq!(owner.name, "pkg");
    Ok(())
}

#[tokio::test]
async fn startup_gives_pins_of_earlier_publications_to_their_repository() -> Result<()> {
    let (_root, state, parent, target) = fixture(vec![vec!["true".into()]], true).await?;
    let (queued, _, snapshot) = handoff(&state, &parent, &target).await?;
    let mut named = queued.clone().into_active_model();
    named.pin_name = Set(Some("pkg".into()));
    named.update(&state.db).await?;
    let endpoint = state.config.publish.bank_endpoint.clone().unwrap();
    let (_, key) = pin_key(&endpoint, "pkg")?;
    pin_generation::ActiveModel {
        id: Set(key.clone()),
        run_created_at: Set(snapshot.run_created_at),
        queued_at: Set(database::now()),
        publication_id: Set(queued.id.clone()),
    }
    .insert(&state.db)
    .await?;
    pin_owner::Entity::delete_many().exec(&state.db).await?;
    recover(&state).await?;
    let owner = pin_owner::Entity::find_by_id(&key)
        .one(&state.db)
        .await?
        .expect("startup seeds the owner from the existing pin generation");
    assert_eq!(owner.repo_id, parent.repo_id);
    assert_eq!(owner.name, "pkg");
    recover(&state).await?;
    assert_eq!(
        pin_owner::Entity::find().count(&state.db).await?,
        1,
        "seeding is idempotent"
    );
    Ok(())
}

#[tokio::test]
async fn publications_only_reach_caches_the_repository_may_use() -> Result<()> {
    let (_root, state, parent, target) = fixture(vec![], true).await?;
    assert!(allowed_caches(&state, &parent.repo_id).await?.is_none());
    crate::server::api::isolation::store_caches(&state, &parent.repo_id, &["other".into()])
        .await
        .map_err(|_| anyhow::anyhow!("storing caches"))?;
    let outputs = BTreeMap::from([("out".into(), OUT.into())]);
    let error = enqueue(
        &state,
        &parent,
        &target,
        target.log_id.as_deref().unwrap(),
        outputs.clone(),
        false,
    )
    .await
    .unwrap_err();
    assert!(crate::server::core::publish::is_permanent(&error));
    assert!(
        format!("{error:#}").contains("cache packages is not allowed"),
        "{error:#}"
    );
    assert_eq!(publish_queue::Entity::find().count(&state.db).await?, 0);
    let plain = crate::server::core::repo_config::RepoConfig::default();
    assert_eq!(
        disallowed_caches(&state, &parent.repo_id, &plain).await?,
        std::slice::from_ref(&state.config.publish.default_cache),
        "a configuration without a cache falls back to the server default"
    );
    let mut named = plain.clone();
    named.cache.default = Some("other".into());
    assert!(
        disallowed_caches(&state, &parent.repo_id, &named)
            .await?
            .is_empty()
    );
    crate::server::api::isolation::store_caches(
        &state,
        &parent.repo_id,
        &["other".into(), "packages".into()],
    )
    .await
    .map_err(|_| anyhow::anyhow!("storing caches"))?;
    assert!(
        enqueue(
            &state,
            &parent,
            &target,
            target.log_id.as_deref().unwrap(),
            outputs,
            false
        )
        .await?
    );
    assert_eq!(
        allowed_caches(&state, &parent.repo_id).await?.unwrap(),
        ["other", "packages"]
    );
    Ok(())
}

#[tokio::test]
async fn publications_sharing_a_pin_key_job_or_cache_output_never_run_together() -> Result<()> {
    let row = |id: &str, job: &str, cache: &str, pin: Option<&str>| publish_queue::Model {
        id: id.into(),
        job_id: job.into(),
        target_cache: cache.into(),
        pin_name: pin.map(str::to_owned),
        attempts: 0,
        last_error: None,
        next_attempt_at: 0,
        status: "queued".into(),
    };
    let idle = tokio::spawn(async {}).abort_handle();
    let active = HashMap::from([(
        "running".to_owned(),
        Active {
            queued: row("running", "job-a", "packages", Some("pkg")),
            outputs: BTreeSet::from([OUT.to_owned()]),
            task: idle,
        },
    )]);
    let other_out = vec![DEV.to_owned()];
    let same_out = vec![OUT.to_owned()];
    let endpoint: url::Url = "https://cache.example.org/".parse()?;
    for check in [Some(&endpoint), None] {
        assert!(conflicts(
            &active,
            &row("same-pin", "job-b", "packages", Some("pkg")),
            &other_out,
            check
        ));
        assert!(conflicts(
            &active,
            &row("same-job", "job-a", "packages", None),
            &other_out,
            check
        ));
        assert!(conflicts(
            &active,
            &row("same-cache-out", "job-e", "packages", None),
            &same_out,
            check
        ));
        assert!(!conflicts(
            &active,
            &row("other-cache-same-out", "job-f", "bresilla", None),
            &same_out,
            check
        ));
        assert!(!conflicts(
            &active,
            &row("other-pin", "job-c", "packages", Some("lib")),
            &other_out,
            check
        ));
        assert!(!conflicts(
            &active,
            &row("unpinned", "job-d", "packages", None),
            &other_out,
            check
        ));
        let mut post_build = row("post-build-same-out", "job-g", "packages", None);
        post_build.status = "post-build".into();
        assert!(!conflicts(&active, &post_build, &same_out, check));
    }
    Ok(())
}

#[tokio::test]
async fn missing_store_path_requeues_job_up_to_limit_then_fails() -> Result<()> {
    let (_root, state, parent, target) = fixture(vec![], true).await?;
    let err = crate::server::core::publish::missing_store_path(anyhow::anyhow!(
        "querying publish closure: path '{OUT}' is not valid"
    ));

    for attempt in 0..MAX_MISSING_OUTPUT_REQUEUES {
        let mut current = job::Entity::find_by_id(&target.id)
            .one(&state.db)
            .await?
            .unwrap()
            .into_active_model();
        current.status = Set("building".into());
        current.attempts = Set(1);
        let current = current.update(&state.db).await?;
        assert!(
            enqueue(
                &state,
                &parent,
                &current,
                current.log_id.as_deref().unwrap(),
                BTreeMap::from([("out".into(), OUT.into())]),
                false
            )
            .await?
        );
        let queued = publish_queue::Entity::find()
            .filter(publish_queue::Column::Status.eq("queued"))
            .one(&state.db)
            .await?
            .unwrap();
        retry(&state, &queued, &err).await?;

        let pub_row = publish_queue::Entity::find_by_id(&queued.id)
            .one(&state.db)
            .await?
            .unwrap();
        assert_eq!(pub_row.status, "cancelled", "attempt {attempt}");
        let job_row = job::Entity::find_by_id(&target.id)
            .one(&state.db)
            .await?
            .unwrap();
        assert_eq!(job_row.status, "queued", "attempt {attempt}");
        assert!(!root_directory(&state, &queued.id)?.exists());
    }

    let mut exhausted = job::Entity::find_by_id(&target.id)
        .one(&state.db)
        .await?
        .unwrap()
        .into_active_model();
    exhausted.status = Set("building".into());
    exhausted.attempts = Set(1);
    let exhausted = exhausted.update(&state.db).await?;
    assert!(
        enqueue(
            &state,
            &parent,
            &exhausted,
            exhausted.log_id.as_deref().unwrap(),
            BTreeMap::from([("out".into(), OUT.into())]),
            false
        )
        .await?
    );
    let final_queued = publish_queue::Entity::find()
        .filter(publish_queue::Column::Status.eq("queued"))
        .one(&state.db)
        .await?
        .unwrap();
    retry(&state, &final_queued, &err).await?;
    let final_pub = publish_queue::Entity::find_by_id(&final_queued.id)
        .one(&state.db)
        .await?
        .unwrap();
    assert_eq!(final_pub.status, "failed");
    let final_job = job::Entity::find_by_id(&target.id)
        .one(&state.db)
        .await?
        .unwrap();
    assert_eq!(final_job.status, "failed");
    Ok(())
}
