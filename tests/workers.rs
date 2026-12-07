use std::sync::Arc;

use anyhow::Result;
use muros::server::core::{
    builder::Builder,
    worker::{ExecutionMode, ProbeRequest},
};
use muros::server::{
    AppState, builders, config::Config, database::entities::worker_capability, workers,
};
use sea_orm::{ActiveModelTrait, EntityTrait, IntoActiveModel, Set};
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
    let mut profile: muros::server::core::worker::WorkerProfile = serde_json::from_value(json!({
        "protocol":"muros-worker-v2", "policy":"local-only", "package_system":"x86_64-linux",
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
    assert!(machines.contains("uncontacted.invalid?remote-program=muros-worker-v2-build-"));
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
