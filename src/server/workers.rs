use std::{
    collections::BTreeMap,
    path::Path,
    time::{Duration, Instant},
};

use crate::server::core::{
    builder::Builder,
    worker::{ProbeReport, ProbeRequest, WorkerInspection, WorkerProfile},
};
use anyhow::{Context, Result, ensure};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, PaginatorTrait, QueryFilter,
    QueryOrder, Set, sea_query::Expr,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{process::Command, sync::watch};

use crate::server::{
    AppState, builders,
    database::{
        self,
        entities::{builder, worker_capability},
    },
};

pub fn fingerprint(machine: &Builder, system: &str) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&json!({
        "address": machine.address, "user": machine.user, "host_key": machine.host_key,
        "features": machine.features, "system": system, "probe_schema": 4,
    }))?)))
}

pub async fn inspect(state: &AppState, machine: &Builder) -> Result<WorkerInspection> {
    let temporary = tempfile::tempdir_in(&state.config.state.path)?;
    let key = {
        let _guard = state.builders_lock.lock().await;
        builders::prepare_key(state)
            .await?
            .context("builder SSH key is not configured")?
    };
    let mut command =
        builders::ssh_command(machine, &key, temporary.path(), "cast-worker-inspect-v1").await?;
    let output =
        crate::server::core::process::output(&mut command, Duration::from_secs(30), 64 * 1024)
            .await
            .context("reading worker inventory")?;
    ensure!(
        output.status.success(),
        "worker inspection unavailable; review worker preparation: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let inspection: WorkerInspection = serde_json::from_slice(&output.stdout)
        .context("worker must provide cast-worker-inspect-v1; update its preparation package")?;
    inspection.validate()?;
    let current = builders::get(state, &machine.name)
        .await?
        .context("worker removed during inspection")?;
    ensure!(
        serde_json::to_value(&current)? == serde_json::to_value(machine)?,
        "worker registration changed during inspection; inspect again"
    );
    Ok(inspection)
}

fn verified(row: &worker_capability::Model) -> bool {
    if row.status != "verified"
        || row.verified_at.is_none()
        || row.proof["probe_schema"] != 4
        || row.proof["execution_verified"] != true
    {
        return false;
    }
    let proof = || -> Result<()> {
        let request: ProbeRequest = serde_json::from_value(row.request.clone())?;
        request.validate()?;
        let report: ProbeReport = serde_json::from_value(row.proof["report"].clone())?;
        report.validate(&request, &row.generation)?;
        let profile: WorkerProfile = serde_json::from_value(row.proof["profile"].clone())?;
        profile.validate()?;
        ensure!(
            profile.package_system == request.native_system,
            "worker package system changed"
        );
        Ok(())
    };
    proof().is_ok()
}

pub async fn eligible(state: &AppState) -> Result<Vec<Builder>> {
    let rows = builder::Entity::find().all(&state.db).await?;
    let identities = rows
        .iter()
        .filter(|row| !row.draining)
        .map(|row| (row.name.clone(), row.id.clone()))
        .collect::<BTreeMap<_, _>>();
    let verified = worker_capability::Entity::find()
        .filter(worker_capability::Column::Status.eq("verified"))
        .all(&state.db)
        .await?
        .into_iter()
        .filter(verified)
        .map(|row| ((row.builder_id, row.system), row.fingerprint))
        .collect::<BTreeMap<_, _>>();
    let mut result = Vec::new();
    for mut machine in builders::list(state).await? {
        if !machine.enabled {
            continue;
        }
        let Some(id) = identities.get(&machine.name) else {
            continue;
        };
        let mut systems = Default::default();
        for system in &machine.systems {
            if verified.get(&(id.clone(), system.clone())) == Some(&fingerprint(&machine, system)?)
            {
                std::collections::BTreeSet::insert(&mut systems, system.clone());
            }
        }
        machine.systems = systems;
        if !machine.systems.is_empty() {
            result.push(machine);
        }
    }
    Ok(result)
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct VerifiedBuilder {
    pub machine: Builder,
    pub profile: WorkerProfile,
    pub capabilities: Vec<worker_capability::Model>,
}

pub async fn bindings(state: &AppState) -> Result<Vec<VerifiedBuilder>> {
    let rows = worker_capability::Entity::find()
        .filter(worker_capability::Column::Status.eq("verified"))
        .all(&state.db)
        .await?;
    let identities = builder::Entity::find()
        .all(&state.db)
        .await?
        .into_iter()
        .map(|row| (row.name, row.id))
        .collect::<BTreeMap<_, _>>();
    let mut result = Vec::new();
    for machine in eligible(state).await? {
        let capabilities = rows
            .iter()
            .filter(|row| {
                identities.get(&machine.name) == Some(&row.builder_id)
                    && machine.systems.contains(&row.system)
                    && verified(row)
                    && fingerprint(&machine, &row.system)
                        .is_ok_and(|value| value == row.fingerprint)
            })
            .cloned()
            .collect::<Vec<_>>();
        let Some(first) = capabilities.first() else {
            continue;
        };
        let profile: WorkerProfile = serde_json::from_value(first.proof["profile"].clone())?;
        ensure!(
            capabilities
                .iter()
                .all(|row| row.proof["profile"]["profile_id"] == profile.profile_id),
            "worker has inconsistent verified profiles; probe its systems again"
        );
        result.push(VerifiedBuilder {
            machine,
            profile,
            capabilities,
        });
    }
    Ok(result)
}

async fn invalidate_profiles(state: &AppState, builder_id: &str, keep: &str) -> Result<()> {
    for row in worker_capability::Entity::find()
        .filter(worker_capability::Column::BuilderId.eq(builder_id))
        .filter(worker_capability::Column::Status.eq("verified"))
        .all(&state.db)
        .await?
    {
        if row.proof["profile"]["profile_id"] != keep {
            worker_capability::Entity::update_many()
                .col_expr(worker_capability::Column::Status, Expr::value("stale"))
                .col_expr(
                    worker_capability::Column::Error,
                    Expr::value("worker session profile changed; probe this system again"),
                )
                .filter(worker_capability::Column::Id.eq(row.id))
                .filter(worker_capability::Column::Generation.eq(row.generation))
                .filter(worker_capability::Column::Status.eq("verified"))
                .exec(&state.db)
                .await?;
        }
    }
    Ok(())
}

#[derive(Debug)]
struct ProfileTransport;
impl std::fmt::Display for ProfileTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("worker profile query unavailable")
    }
}
impl std::error::Error for ProfileTransport {}

pub fn profile_retryable(error: &anyhow::Error) -> bool {
    error.is::<ProfileTransport>() && {
        let message = format!("{error:#}");
        crate::server::core::build::infrastructure_error(&message)
            || message.contains("subprocess timed out")
    }
}

pub async fn verify_profile(
    state: &AppState,
    expected: &VerifiedBuilder,
    mut cancelled: watch::Receiver<bool>,
) -> Result<()> {
    ensure!(
        !*cancelled.borrow(),
        "build cancelled before worker profile check"
    );
    let temporary = tempfile::tempdir_in(&state.config.state.path)?;
    let key = {
        let _guard = state.builders_lock.lock().await;
        builders::prepare_key(state)
            .await?
            .context("builder SSH key is not configured")?
    };
    let timeout = Duration::from_secs(15)
        .min(state.config.build.timeout)
        .min(state.config.build.max_silent_time);
    let observed = tokio::select! {
        biased;
        _ = cancelled.changed() => anyhow::bail!("build cancelled during worker profile check"),
        result = profile(&expected.machine, &key, temporary.path(), Instant::now(), timeout) => result?,
    };
    if observed != expected.profile {
        let _guard = state.builders_lock.lock().await;
        if let Some(first) = expected.capabilities.first()
            && let Some(current) = builders::get(state, &expected.machine.name).await?
            && fingerprint(&current, &first.system)? == first.fingerprint
        {
            invalidate_profiles(state, &first.builder_id, &observed.profile_id).await?;
            builders::write_machines(state).await?;
        }
        anyhow::bail!("worker session profile changed; review and probe its systems again");
    }
    Ok(())
}

pub async fn capabilities(state: &AppState, name: &str) -> Result<Vec<Value>> {
    let _guard = state.builders_lock.lock().await;
    let machine = builders::get(state, name)
        .await?
        .context("builder not found")?;
    let row = builder::Entity::find()
        .filter(builder::Column::Name.eq(name))
        .one(&state.db)
        .await?
        .context("builder not found")?;
    let mut result = Vec::new();
    for capability in worker_capability::Entity::find()
        .filter(worker_capability::Column::BuilderId.eq(row.id))
        .order_by_asc(worker_capability::Column::System)
        .all(&state.db)
        .await?
    {
        let current = machine.systems.contains(&capability.system)
            && capability.fingerprint == fingerprint(&machine, &capability.system)?;
        let mut value = serde_json::to_value(&capability)?;
        value["current"] = json!(current);
        value["ready"] = json!(current && verified(&capability));
        value["native_system_source"] = json!("operator");
        result.push(value);
    }
    Ok(result)
}

pub async fn enqueue(
    state: &AppState,
    name: &str,
    request: ProbeRequest,
) -> Result<worker_capability::Model> {
    request.validate()?;
    ensure!(
        state.config.build.probe_expression.is_some(),
        "configure build.probe-expression before probing workers"
    );
    ensure!(
        state.config.build.ssh_key_file.is_some(),
        "configure build.ssh-key-file before probing workers"
    );
    let _guard = state.builders_lock.lock().await;
    let machine = builders::get(state, name)
        .await?
        .context("builder not found")?;
    crate::server::core::builder::validate_host_key(&machine.host_key)?;
    ensure!(
        machine.systems.contains(&request.system),
        "probe system must be explicitly registered on this builder"
    );
    let builder = builder::Entity::find()
        .filter(builder::Column::Name.eq(name))
        .one(&state.db)
        .await?
        .context("builder not found")?;
    let id = format!("{}:{}", builder.id, request.system);
    let previous = worker_capability::Entity::find_by_id(&id)
        .one(&state.db)
        .await?;
    ensure!(
        previous
            .as_ref()
            .is_none_or(|row| !matches!(row.status.as_str(), "queued" | "running")),
        "a probe is already pending for this system"
    );
    ensure!(
        worker_capability::Entity::find()
            .filter(worker_capability::Column::Status.is_in(["queued", "running"]))
            .count(&state.db)
            .await?
            < 64,
        "worker probe queue is full"
    );
    let row = worker_capability::ActiveModel {
        id: Set(id),
        builder_id: Set(builder.id),
        system: Set(request.system.clone()),
        generation: Set(uuid::Uuid::new_v4().to_string()),
        fingerprint: Set(fingerprint(&machine, &request.system)?),
        request: Set(serde_json::to_value(request)?),
        status: Set("queued".into()),
        requested_at: Set(database::now()),
        verified_at: Set(None),
        proof: Set(Value::Null),
        error: Set(None),
    };
    let saved = if previous.is_some() {
        row.update(&state.db).await?
    } else {
        row.insert(&state.db).await?
    };
    builders::write_machines(state).await?;
    Ok(saved)
}

pub async fn cancel(state: &AppState, name: &str, system: &str) -> Result<bool> {
    let _guard = state.builders_lock.lock().await;
    let Some(builder) = builder::Entity::find()
        .filter(builder::Column::Name.eq(name))
        .one(&state.db)
        .await?
    else {
        return Ok(false);
    };
    let changed = worker_capability::Entity::update_many()
        .col_expr(worker_capability::Column::Status, Expr::value("cancelled"))
        .col_expr(
            worker_capability::Column::Error,
            Expr::value("probe cancelled by operator"),
        )
        .filter(worker_capability::Column::BuilderId.eq(builder.id))
        .filter(worker_capability::Column::System.eq(system))
        .filter(worker_capability::Column::Status.is_in(["queued", "running"]))
        .exec(&state.db)
        .await?
        .rows_affected
        != 0;
    builders::write_machines(state).await?;
    Ok(changed)
}

pub async fn recover(state: &AppState) -> Result<()> {
    worker_capability::Entity::update_many()
        .col_expr(worker_capability::Column::Status, Expr::value("failed"))
        .col_expr(
            worker_capability::Column::Error,
            Expr::value("execution probe interrupted by server restart"),
        )
        .filter(worker_capability::Column::Status.eq("running"))
        .exec(&state.db)
        .await?;
    Ok(())
}

pub async fn run_loop(state: AppState, mut stopped: watch::Receiver<bool>) {
    loop {
        tokio::select! {
            _ = stopped.changed() => break,
            _ = tokio::time::sleep(Duration::from_millis(250)) => {}
        }
        if let Err(error) = process_one(&state, &mut stopped).await {
            tracing::warn!(%error, "worker execution probe failed");
        }
        if *stopped.borrow() {
            break;
        }
    }
}

pub async fn process_one(state: &AppState, stopped: &mut watch::Receiver<bool>) -> Result<bool> {
    let Some(row) = worker_capability::Entity::find()
        .filter(worker_capability::Column::Status.eq("queued"))
        .order_by_asc(worker_capability::Column::RequestedAt)
        .order_by_asc(worker_capability::Column::Id)
        .one(&state.db)
        .await?
    else {
        return Ok(false);
    };
    let changed = worker_capability::Entity::update_many()
        .col_expr(worker_capability::Column::Status, Expr::value("running"))
        .filter(worker_capability::Column::Id.eq(&row.id))
        .filter(worker_capability::Column::Generation.eq(&row.generation))
        .filter(worker_capability::Column::Status.eq("queued"))
        .exec(&state.db)
        .await?;
    if changed.rows_affected == 0 {
        return Ok(false);
    }
    let result = async {
        let machine = current_machine(state, &row).await?;
        let execution = execute(state, &machine, &row);
        tokio::pin!(execution);
        let mut tick = tokio::time::interval(Duration::from_millis(200));
        loop {
            tokio::select! {
                result = &mut execution => return result,
                _ = stopped.changed() => anyhow::bail!("server stopped during execution probe"),
                _ = tick.tick() => {
                    let current = worker_capability::Entity::find_by_id(&row.id).one(&state.db).await?;
                    ensure!(current.is_some_and(|c| c.generation == row.generation && c.status == "running"), "execution probe cancelled");
                    current_machine(state, &row).await?;
                }
            }
        }
    }.await;
    let _guard = state.builders_lock.lock().await;
    let Some(current) = worker_capability::Entity::find_by_id(&row.id)
        .one(&state.db)
        .await?
    else {
        return Ok(true);
    };
    if current.generation != row.generation || current.status != "running" {
        return Ok(true);
    }
    let result = match current_machine(state, &row).await {
        Ok(_) => result,
        Err(error) => Err(error),
    };
    let mut finished = current.into_active_model();
    match result {
        Ok(proof) => {
            invalidate_profiles(
                state,
                &row.builder_id,
                proof["profile"]["profile_id"]
                    .as_str()
                    .context("missing profile identity")?,
            )
            .await?;
            finished.status = Set("verified".into());
            finished.proof = Set(proof);
            finished.verified_at = Set(Some(database::now()));
        }
        Err(error) => {
            finished.status = Set("failed".into());
            finished.error = Set(Some(format!("{error:#}").chars().take(8192).collect()));
        }
    }
    finished.update(&state.db).await?;
    builders::write_machines(state).await?;
    Ok(true)
}

async fn current_machine(state: &AppState, row: &worker_capability::Model) -> Result<Builder> {
    let builder = builder::Entity::find_by_id(&row.builder_id)
        .one(&state.db)
        .await?
        .context("builder removed during probe")?;
    let machine = builders::get(state, &builder.name)
        .await?
        .context("builder removed during probe")?;
    ensure!(
        machine.systems.contains(&row.system)
            && fingerprint(&machine, &row.system)? == row.fingerprint,
        "builder identity or declared capability changed; probe again"
    );
    Ok(machine)
}

async fn step(
    command: &mut Command,
    started: Instant,
    timeout: Duration,
    phase: &str,
) -> Result<Vec<u8>> {
    let remaining = timeout
        .checked_sub(started.elapsed())
        .context("execution probe timed out")?;
    let output = crate::server::core::process::output(command, remaining, 4 * 1024 * 1024)
        .await
        .with_context(|| phase.to_owned())?;
    let tail = &output.stderr[output.stderr.len().saturating_sub(4096)..];
    ensure!(
        output.status.success(),
        "{phase}: {}",
        String::from_utf8_lossy(tail)
    );
    Ok(output.stdout)
}

fn remote(store: &str, temporary: &Path) -> Command {
    let mut command = Command::new("nix");
    command
        .args([
            "--extra-experimental-features",
            "nix-command",
            "--store",
            store,
        ])
        .env(
            "NIX_SSHOPTS",
            "-F /dev/null -oBatchMode=yes -oStrictHostKeyChecking=yes -oIdentitiesOnly=yes",
        )
        .env("TMPDIR", temporary)
        .env("NIX_CONF_DIR", temporary)
        .env("NIX_USER_CONF_FILES", "/dev/null")
        .env("NIX_CONFIG", "");
    command
}

fn trusted(info: &Value) -> bool {
    info["trusted"] == true || info["trusted"].as_u64() == Some(1)
}

async fn profile(
    machine: &Builder,
    key: &Path,
    directory: &Path,
    started: Instant,
    timeout: Duration,
) -> Result<WorkerProfile> {
    let mut command = builders::ssh_command(machine, key, directory, "cast-worker-info-v1").await?;
    let report = step(
        &mut command,
        started,
        timeout,
        "reading reviewed worker session profile",
    )
    .await
    .context(ProfileTransport)?;
    let profile: WorkerProfile = serde_json::from_slice(&report)
        .context("worker must provide cast-worker-info-v1; review and apply worker preparation before probing")?;
    profile.validate()?;
    Ok(profile)
}

async fn execute(
    state: &AppState,
    machine: &Builder,
    row: &worker_capability::Model,
) -> Result<Value> {
    let request: ProbeRequest = serde_json::from_value(row.request.clone())?;
    request.validate()?;
    let expression = state
        .config
        .build
        .probe_expression
        .as_ref()
        .context("build.probe-expression is not configured")?;
    let temporary = tempfile::tempdir_in(&state.config.state.path)?;
    let key = {
        let _guard = state.builders_lock.lock().await;
        builders::prepare_key(state)
            .await?
            .context("builder SSH key is not configured")?
    };
    let started = Instant::now();
    let timeout = state.config.build.probe_timeout;
    let profile = profile(machine, &key, temporary.path(), started, timeout).await?;
    ensure!(
        profile.package_system == request.native_system,
        "declared native system does not match the worker session package target"
    );
    let mut store = machine.store_url(&key)?;
    store
        .query_pairs_mut()
        .append_pair("remote-program", &profile.program(false)?);
    let mut probe_store = machine.store_url(&key)?;
    probe_store
        .query_pairs_mut()
        .append_pair("remote-program", &profile.program(true)?);
    let mut info = remote(probe_store.as_str(), temporary.path());
    info.args(["store", "info", "--json"]);
    let info: Value = serde_json::from_slice(
        &step(
            &mut info,
            started,
            timeout,
            "checking worker protocol trust",
        )
        .await?,
    )?;
    ensure!(
        trusted(&info),
        "worker probe requires an explicitly trusted Nix build account; review worker preparation first"
    );
    let mut instantiate = Command::new("nix-instantiate");
    instantiate
        .arg(expression)
        .args([
            "--argstr",
            "system",
            &request.system,
            "--argstr",
            "nonce",
            &row.generation,
            "--argstr",
            "native",
            &request.native_system,
            "--option",
            "allow-import-from-derivation",
            "false",
            "--option",
            "builders",
            "",
            "--option",
            "max-jobs",
            "0",
            "--add-root",
        ])
        .arg(temporary.path().join("probe.drv"))
        .arg("--indirect")
        .env("NIX_REMOTE", "daemon");
    step(
        &mut instantiate,
        started,
        timeout,
        "instantiating worker probe",
    )
    .await?;
    let drv = tokio::fs::read_link(temporary.path().join("probe.drv"))
        .await?
        .to_str()
        .context("probe derivation is not UTF-8")?
        .to_owned();
    crate::server::core::eval::validate_store_path(&drv)?;
    ensure!(
        drv.ends_with(".drv"),
        "probe expression did not produce a derivation"
    );
    let mut copy = remote("daemon", temporary.path());
    copy.args(["copy", "--derivation", "--to", store.as_str(), &drv]);
    step(&mut copy, started, timeout, "copying probe derivation").await?;
    let mut build = remote(probe_store.as_str(), temporary.path());
    build
        .args([
            "build",
            "--no-link",
            "--json",
            "--max-jobs",
            "1",
            "--cores",
            "1",
            "--builders",
            "",
            "--option",
            "accept-flake-config",
            "false",
        ])
        .arg(format!("{drv}^*"));
    let bytes = step(&mut build, started, timeout, "executing worker probe").await?;
    let values: Value = serde_json::from_slice(&bytes)?;
    let output = values
        .as_array()
        .filter(|values| values.len() == 1)
        .and_then(|values| values[0]["outputs"]["out"].as_str())
        .context("probe did not return one output")?;
    crate::server::core::eval::validate_store_path(output)?;
    let mut read = remote(store.as_str(), temporary.path());
    read.args(["store", "cat", output]);
    let bytes = step(&mut read, started, timeout, "reading worker probe evidence").await?;
    let report: ProbeReport =
        serde_json::from_slice(&bytes).context("invalid worker probe report")?;
    report.validate(&request, &row.generation)?;
    Ok(
        json!({"derivation": drv, "output": output, "endpoint": machine.url()?.as_str(),
        "report": report, "native_system_source": "operator", "mode_source": "operator",
        "execution_verified": true, "recursive_builders_requested": false,
        "transport": "ssh-ng-worker-session", "probe_schema": 4, "profile": profile,
        "nix_version": info["version"], "trusted": true}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_profile_transport_errors_extend_the_bounded_infrastructure_retry() {
        assert!(profile_retryable(
            &anyhow::anyhow!("Connection refused")
                .context(ProfileTransport)
                .context("worker example")
        ));
        assert!(profile_retryable(
            &anyhow::anyhow!("subprocess timed out").context(ProfileTransport)
        ));
        assert!(!profile_retryable(&anyhow::anyhow!(
            "worker session profile changed"
        )));
        assert!(!profile_retryable(&anyhow::anyhow!("build timed out")));
        assert!(!profile_retryable(
            &anyhow::anyhow!("Permission denied").context(ProfileTransport)
        ));
    }

    #[test]
    fn trust_requires_an_explicit_positive_protocol_report() {
        for value in [json!(true), json!(1)] {
            assert!(trusted(&json!({"trusted":value})));
        }
        for value in [
            json!(false),
            json!(0),
            json!(2),
            json!(-1),
            json!(1.0),
            json!("true"),
            Value::Null,
        ] {
            assert!(!trusted(&json!({"trusted":value})));
        }
        assert!(!trusted(&json!({})));
    }
}
