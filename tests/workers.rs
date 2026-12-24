use std::sync::Arc;

use anyhow::Result;
use cast::server::core::{
    builder::Builder,
    worker::{ExecutionMode, ProbeRequest},
};
use cast::server::{
    AppState, builders,
    config::Config,
    database::{
        self,
        entities::{builder, job, run, worker_capability},
        migrations::Migrator,
    },
    routing, workers,
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, IntoActiveModel, QueryFilter, Set,
};
use sea_orm_migration::MigratorTrait;
use serde_json::json;

const HOST_KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

async fn app() -> Result<(tempfile::TempDir, AppState, Builder)> {
    let root = tempfile::tempdir()?;
    let mut config = Config::default();
    config.database.url = "sqlite::memory:".into();
    config.state.path = root.path().into();
    config.build.gc_roots = root.path().join("roots");
    config.build.ssh_key_runtime_dir = root.path().join("ssh");
    config.build.ssh_key_file = Some(root.path().join("key"));
    config.build.probe_expression = Some(root.path().join("probe.nix"));
    std::fs::write(root.path().join("key"), "fixture credential")?;
    let state = AppState::new(config).await?;
    let machine: Builder = serde_json::from_value(json!({
        "name":"fixture", "address":"uncontacted.invalid", "systems":["x86_64-linux"],
        "host_key":HOST_KEY, "enabled":false,
    }))?;
    builders::save(&state, machine.clone()).await?;
    Ok((root, state, machine))
}

fn request() -> ProbeRequest {
    ProbeRequest {
        system: "x86_64-linux".into(),
        native_system: "x86_64-linux".into(),
        mode: ExecutionMode::Native,
    }
}

#[tokio::test]
async fn enrollment_is_explicit_bounded_and_does_not_grant_execution() -> Result<()> {
    let (_root, mut state, mut machine) = app().await?;
    let expression = Arc::make_mut(&mut state.config)
        .build
        .probe_expression
        .take();
    assert!(
        workers::enqueue(&state, "fixture", request())
            .await
            .unwrap_err()
            .to_string()
            .contains("probe-expression")
    );
    Arc::make_mut(&mut state.config).build.probe_expression = expression;
    machine.host_key.clear();
    builders::save(&state, machine.clone()).await?;
    assert!(
        workers::enqueue(&state, "fixture", request())
            .await
            .is_err()
    );
    machine.host_key = HOST_KEY.into();
    builders::save(&state, machine).await?;
    let mut unsupported = request();
    unsupported.system = "aarch64-linux".into();
    unsupported.mode = ExecutionMode::Emulated;
    assert!(
        workers::enqueue(&state, "fixture", unsupported)
            .await
            .unwrap_err()
            .to_string()
            .contains("explicitly registered")
    );
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let state = state.clone();
        tasks.spawn(async move { workers::enqueue(&state, "fixture", request()).await });
    }
    let mut successes = 0;
    while let Some(result) = tasks.join_next().await {
        successes += usize::from(result?.is_ok());
    }
    assert_eq!(successes, 1);
    assert!(workers::eligible(&state).await?.is_empty());
    assert_eq!(
        workers::capabilities(&state, "fixture").await?[0]["ready"],
        false
    );
    assert!(std::fs::read_to_string(state.config.state.path.join("machines"))?.is_empty());
    assert_eq!(
        builders::get(&state, "fixture")
            .await?
            .unwrap()
            .systems
            .len(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn cancellation_generations_restart_and_deletion_are_durable() -> Result<()> {
    let (_root, state, _) = app().await?;
    let first = workers::enqueue(&state, "fixture", request()).await?;
    workers::recover(&state).await?;
    assert_eq!(
        workers::capabilities(&state, "fixture").await?[0]["status"],
        "queued"
    );
    assert!(workers::cancel(&state, "fixture", "x86_64-linux").await?);
    assert!(!workers::cancel(&state, "fixture", "x86_64-linux").await?);
    let second = workers::enqueue(&state, "fixture", request()).await?;
    assert_ne!(first.generation, second.generation);
    let mut active = second.into_active_model();
    active.status = Set("running".into());
    active.update(&state.db).await?;
    workers::recover(&state).await?;
    let failed = &workers::capabilities(&state, "fixture").await?[0];
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["ready"], false);
    assert!(failed["error"].as_str().unwrap().contains("restart"));
    assert!(builders::remove(&state, "fixture").await?);
    assert!(
        worker_capability::Entity::find()
            .all(&state.db)
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn only_current_proofs_and_explicit_enablement_reach_machine_file() -> Result<()> {
    let (_root, state, mut machine) = app().await?;
    let row = workers::enqueue(&state, "fixture", request()).await?;
    let mut profile: cast::server::core::worker::WorkerProfile = serde_json::from_value(json!({
        "protocol":"cast-worker-v2", "policy":"local-only", "package_system":"x86_64-linux",
        "nix_version":"2.31.4", "cores":1, "max_jobs":2, "profile_id":""}))?;
    profile.profile_id = profile.identity()?;
    let proof = json!({"probe_schema":4, "execution_verified":true,
        "report":{"schema_version":1, "nonce":row.generation, "system":"x86_64-linux", "bash_hosttype":"x86_64", "build_cores":1},
        "profile":profile});
    let mut fixture_proof = row.into_active_model();
    fixture_proof.status = Set("verified".into());
    fixture_proof.verified_at = Set(Some(1));
    let recorded = fixture_proof.update(&state.db).await?;
    assert_eq!(
        workers::capabilities(&state, "fixture").await?[0]["ready"],
        false
    );
    let mut fixture_proof = recorded.into_active_model();
    fixture_proof.proof = Set(proof);
    fixture_proof.update(&state.db).await?;
    assert_eq!(
        workers::capabilities(&state, "fixture").await?[0]["ready"],
        true
    );
    assert!(workers::eligible(&state).await?.is_empty());
    machine.enabled = true;
    builders::save(&state, machine.clone()).await?;
    assert_eq!(workers::eligible(&state).await?.len(), 1);
    let path = state.config.state.path.join("machines");
    let machines = std::fs::read_to_string(&path)?;
    assert!(machines.contains("uncontacted.invalid?remote-program=cast-worker-v2-build-"));
    assert_eq!(machines.split_whitespace().nth(1), Some("x86_64-linux"));
    machine.jobs = 7;
    builders::save(&state, machine.clone()).await?;
    assert_eq!(workers::eligible(&state).await?[0].jobs, 7);
    machine.features.insert("kvm".into());
    builders::save(&state, machine.clone()).await?;
    assert_eq!(
        workers::capabilities(&state, "fixture").await?[0]["current"],
        false
    );
    assert!(workers::eligible(&state).await?.is_empty());
    assert!(std::fs::read_to_string(&path)?.is_empty());
    machine.features.clear();
    machine.address = "changed.invalid".into();
    builders::save(&state, machine.clone()).await?;
    assert!(
        !workers::capabilities(&state, "fixture").await?[0]["ready"]
            .as_bool()
            .unwrap()
    );
    machine.address = "uncontacted.invalid".into();
    machine.systems.clear();
    builders::save(&state, machine.clone()).await?;
    assert_eq!(
        workers::capabilities(&state, "fixture").await?[0]["current"],
        false
    );
    machine.systems.insert("x86_64-linux".into());
    builders::save(&state, machine).await?;
    workers::enqueue(&state, "fixture", request()).await?;
    assert!(std::fs::read_to_string(&path)?.is_empty());
    assert!(workers::eligible(&state).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn changed_identity_is_rejected_before_any_subprocess_is_started() -> Result<()> {
    let (_root, state, mut machine) = app().await?;
    workers::enqueue(&state, "fixture", request()).await?;
    machine.address = "changed.invalid".into();
    builders::save(&state, machine).await?;
    let (_stop, mut stopped) = tokio::sync::watch::channel(false);
    assert!(workers::process_one(&state, &mut stopped).await?);
    let failed = &workers::capabilities(&state, "fixture").await?[0];
    assert_eq!(failed["status"], "failed");
    assert!(failed["error"].as_str().unwrap().contains("identity"));
    assert!(!workers::process_one(&state, &mut stopped).await?);
    Ok(())
}

#[tokio::test]
async fn queue_capacity_is_shared_across_registered_systems() -> Result<()> {
    let (_root, state, mut machine) = app().await?;
    machine.systems = (0..65).map(|i| format!("fixture-{i}-linux")).collect();
    builders::save(&state, machine).await?;
    for i in 0..65 {
        let mut request = request();
        request.system = format!("fixture-{i}-linux");
        request.native_system.clone_from(&request.system);
        let result = workers::enqueue(&state, "fixture", request).await;
        if i < 64 {
            result?;
        } else {
            assert!(result.unwrap_err().to_string().contains("queue is full"));
        }
    }
    Ok(())
}

async fn register(state: &AppState, name: &str, systems: &[&str]) -> Result<()> {
    builders::save(
        state,
        serde_json::from_value(json!({
            "name":name, "address":format!("{name}.invalid"), "systems":systems,
            "host_key":HOST_KEY, "enabled":true, "jobs":1,
        }))?,
    )
    .await
}

async fn verify(state: &AppState, name: &str) -> Result<()> {
    let row = workers::enqueue(state, name, request()).await?;
    let mut profile: cast::server::core::worker::WorkerProfile = serde_json::from_value(json!({
        "protocol":"cast-worker-v2", "policy":"local-only", "package_system":"x86_64-linux",
        "nix_version":"2.31.4", "cores":1, "max_jobs":2, "profile_id":""}))?;
    profile.profile_id = profile.identity()?;
    let proof = json!({"probe_schema":4, "execution_verified":true,
        "report":{"schema_version":1, "nonce":row.generation, "system":"x86_64-linux", "bash_hosttype":"x86_64", "build_cores":1},
        "profile":profile});
    let mut row = row.into_active_model();
    row.status = Set("verified".into());
    row.verified_at = Set(Some(1));
    row.proof = Set(proof);
    row.update(&state.db).await?;
    Ok(())
}

async fn names(state: &AppState, system: &str) -> Result<Vec<String>> {
    Ok(routing::load(&state.db)
        .await?
        .remove(system)
        .unwrap_or_default()
        .into_iter()
        .map(|choice| choice.name)
        .collect())
}

async fn set_health(state: &AppState, name: &str, error: Option<&str>) -> Result<()> {
    let mut row = builder::Entity::find()
        .filter(builder::Column::Name.eq(name))
        .one(&state.db)
        .await?
        .unwrap()
        .into_active_model();
    row.last_error = Set(error.map(str::to_owned));
    row.update(&state.db).await?;
    Ok(())
}

const X86: &str = "x86_64-linux";

#[tokio::test]
async fn systems_keep_an_ordered_builder_list() -> Result<()> {
    let (_root, state, _) = app().await?;
    register(&state, "second", &[X86]).await?;
    register(&state, "third", &[X86, "aarch64-linux"]).await?;
    assert_eq!(names(&state, X86).await?, ["fixture", "second", "third"]);
    assert_eq!(names(&state, "aarch64-linux").await?, ["third"]);

    assert!(builders::set_system(&state, X86, "third").await?);
    assert_eq!(names(&state, X86).await?, ["third", "second", "fixture"]);
    assert!(!builders::set_system(&state, X86, "missing").await?);

    let spare = routing::Choice {
        overflow: true,
        ..routing::Choice::new("fixture")
    };
    let route = [routing::Choice::new("second"), spare];
    assert!(builders::set_route(&state, X86, &route).await?);
    assert_eq!(routing::load(&state.db).await?[X86], route);
    assert!(
        !builders::set_route(&state, X86, &[routing::Choice::new("missing")]).await?,
        "unknown builders leave the list alone"
    );
    assert_eq!(names(&state, X86).await?, ["second", "fixture"]);

    register(&state, "second", &[X86]).await?;
    assert_eq!(routing::load(&state.db).await?[X86], route);
    assert!(builders::remove(&state, "second").await?);
    assert_eq!(names(&state, X86).await?, ["fixture"]);
    assert!(!builders::remove_system(&state, X86, Some("third")).await?);
    assert!(builders::remove_system(&state, X86, None).await?);
    assert!(names(&state, X86).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn work_moves_to_the_fallback_only_while_the_first_choice_is_away() -> Result<()> {
    let (_root, state, _) = app().await?;
    builders::remove(&state, "fixture").await?;
    for name in ["benq", "tron"] {
        register(&state, name, &[X86]).await?;
        verify(&state, name).await?;
    }
    let ranked = async || -> Result<Vec<String>> {
        let bindings = workers::bindings(&state).await?;
        Ok(routing::rank(&state, X86, "", bindings)
            .await?
            .into_iter()
            .map(|binding| binding.machine.name)
            .collect())
    };
    let machines = async || -> Result<String> {
        builders::reconcile(&state).await?;
        Ok(std::fs::read_to_string(
            state.config.state.path.join("machines"),
        )?)
    };
    assert_eq!(ranked().await?, ["benq", "tron"]);
    let text = machines().await?;
    assert!(text.contains("benq.invalid") && !text.contains("tron.invalid"));

    set_health(&state, "benq", Some("offline")).await?;
    assert_eq!(ranked().await?, ["tron", "benq"]);
    let text = machines().await?;
    assert!(text.contains("tron.invalid") && !text.contains("benq.invalid"));

    set_health(&state, "benq", None).await?;
    builders::set_draining(&state, "benq", true).await?;
    assert_eq!(ranked().await?, ["tron"]);
    builders::set_draining(&state, "benq", false).await?;
    assert_eq!(ranked().await?, ["benq", "tron"]);
    Ok(())
}

async fn running_job(state: &AppState, builder: &str) -> Result<()> {
    let repository = database::add_repo(
        &state.db,
        serde_json::from_value(
            json!({"url":"https://example.org/team/project.git","owner":"team","name":"project"}),
        )?,
        "fixture",
    )
    .await?;
    run::ActiveModel {
        id: Set("run".into()),
        repo_id: Set(repository.id),
        branch: Set("main".into()),
        commit: Set("0".repeat(40)),
        status: Set("building".into()),
        priority: Set(0),
        created_at: Set(1),
        config: Set(json!({})),
        ..Default::default()
    }
    .insert(&state.db)
    .await?;
    job::ActiveModel {
        id: Set("job".into()),
        run_id: Set("run".into()),
        attr: Set("checks.x86_64-linux.test".into()),
        system: Set(X86.into()),
        drv_path: Set("/nix/store/00000000000000000000000000000000-test.drv".into()),
        outputs: Set(json!({})),
        cache_status: Set("notBuilt".into()),
        status: Set("building".into()),
        builder: Set(Some(builder.into())),
        attempts: Set(1),
        ..Default::default()
    }
    .insert(&state.db)
    .await?;
    Ok(())
}

#[tokio::test]
async fn overflow_fallbacks_help_while_the_first_choice_is_full() -> Result<()> {
    let (_root, state, _) = app().await?;
    builders::remove(&state, "fixture").await?;
    for name in ["benq", "tron"] {
        register(&state, name, &[X86]).await?;
        verify(&state, name).await?;
    }
    running_job(&state, "benq").await?;
    let first = async |job: &str| -> Result<String> {
        let bindings = workers::bindings(&state).await?;
        let ranked = routing::rank(&state, X86, job, bindings).await?;
        Ok(ranked[0].machine.name.clone())
    };
    assert_eq!(first("other").await?, "benq", "a plain fallback waits");
    let spare = routing::Choice {
        overflow: true,
        ..routing::Choice::new("tron")
    };
    builders::set_route(&state, X86, &[routing::Choice::new("benq"), spare]).await?;
    assert_eq!(first("other").await?, "tron");
    assert_eq!(first("job").await?, "benq", "a job does not count itself");
    Ok(())
}

#[tokio::test]
async fn upgrading_keeps_existing_system_assignments() -> Result<()> {
    let root = tempfile::tempdir()?;
    let url = format!("sqlite://{}?mode=rwc", root.path().join("old.db").display());
    let db = database::connect(&url).await?;
    Migrator::down(&db, Some(1)).await?;
    db.execute_unprepared(&format!(
        "INSERT INTO builder (id, name, address, user, jobs, speed, features, host_key, enabled, draining) VALUES
         ('1', 'benq', 'benq.invalid', 'cast-worker', 4, 1, '[]', '{HOST_KEY}', 1, 0),
         ('2', 'lama', 'lama.invalid', 'cast-worker', 4, 1, '[]', '{HOST_KEY}', 1, 0);
         INSERT INTO system_map (id, system, builder_name) VALUES
         ('1', 'x86_64-linux', 'benq'), ('2', 'aarch64-linux', 'lama');"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    let routes = routing::load(&db).await?;
    assert_eq!(routes[X86], [routing::Choice::new("benq")]);
    assert_eq!(routes["aarch64-linux"], [routing::Choice::new("lama")]);
    Ok(())
}
