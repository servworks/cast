use std::{collections::BTreeSet, path::Path, time::Duration};

use crate::server::core::builder::Builder;
use anyhow::{Context, Result, ensure};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, QueryOrder, Set,
    TransactionTrait,
};
use tokio::{io::AsyncWriteExt, process::Command};

use crate::server::{
    AppState,
    database::{self, entities::builder},
    routing::{self, Choice},
};

pub async fn list(state: &AppState) -> Result<Vec<Builder>> {
    let routes = routing::load(&state.db).await?;
    builder::Entity::find()
        .order_by_asc(builder::Column::Name)
        .all(&state.db)
        .await?
        .into_iter()
        .map(|row| {
            let systems = served(&routes, &row.name);
            Ok(Builder {
                name: row.name,
                address: row.address,
                user: row.user,
                jobs: row.jobs.try_into()?,
                speed: row.speed.try_into()?,
                features: serde_json::from_value(row.features)?,
                host_key: row.host_key,
                enabled: row.enabled,
                systems,
            })
        })
        .collect()
}

/// Systems that list `name` as their first choice or as a fallback.
pub fn served(routes: &routing::Routes, name: &str) -> BTreeSet<String> {
    routes
        .iter()
        .filter(|(_, choices)| choices.iter().any(|choice| choice.name == name))
        .map(|(system, _)| system.clone())
        .collect()
}

pub async fn get(state: &AppState, name: &str) -> Result<Option<Builder>> {
    Ok(list(state)
        .await?
        .into_iter()
        .find(|builder| builder.name == name))
}

pub async fn reconcile(state: &AppState) -> Result<()> {
    let _guard = state.builders_lock.lock().await;
    write_machines(state).await
}

pub(crate) async fn write_machines(state: &AppState) -> Result<()> {
    let key = prepare_key(state).await?;
    let mut text = String::new();
    let bindings = routing::narrow(
        &routing::load(&state.db).await?,
        &routing::unreachable(&state.db).await?,
        crate::server::workers::bindings(state).await?,
        None,
    );
    for binding in bindings {
        let builder = binding.machine;
        if builder.enabled && !builder.systems.is_empty() {
            let key = key
                .as_ref()
                .context("build.ssh-key-file is required for enabled builders")?;
            if let Some(line) =
                builder.machine_line_for(key, Some(&binding.profile.program(false)?))?
            {
                text.push_str(&line);
            }
        }
    }
    atomic_write(&state.config.state.path.join("machines"), text.as_bytes()).await
}

pub(crate) async fn prepare_key(state: &AppState) -> Result<Option<std::path::PathBuf>> {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::AsyncReadExt;
    let Some(source) = &state.config.build.ssh_key_file else {
        return Ok(None);
    };
    let resolved = oath::config::resolve_credential_path(source);
    let mut bytes = Vec::new();
    tokio::fs::File::open(&resolved)
        .await
        .context("opening builder SSH credential")?
        .take(65537)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(
        !bytes.is_empty() && bytes.len() <= 65536,
        "invalid SSH credential size"
    );
    let directory = &state.config.build.ssh_key_runtime_dir;
    tokio::fs::create_dir_all(directory).await?;
    tokio::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700)).await?;
    let destination = directory.join("builder-key");
    ensure!(
        source != &destination,
        "SSH credential source must differ from its runtime copy"
    );
    atomic_write(&destination, &bytes).await?;
    Ok(Some(destination))
}

pub async fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("file has no parent directory")?;
    let temporary = parent.join(format!(".cast-{}", uuid::Uuid::new_v4()));
    let result = async {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .await?;
        file.write_all(bytes).await?;
        file.sync_all().await?;
        drop(file);
        tokio::fs::rename(&temporary, path).await?;
        let parent = parent.to_owned();
        tokio::task::spawn_blocking(move || std::fs::File::open(parent)?.sync_all()).await??;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temporary).await;
    }
    result
}

pub fn validate(state: &AppState, input: &Builder) -> Result<()> {
    input.validate()?;
    if input.enabled {
        ensure!(
            state.config.build.ssh_key_file.is_some(),
            "configure build.ssh-key-file before enabling builders"
        );
        let key = state.config.build.ssh_key_runtime_dir.join("builder-key");
        let mut machine = input.clone();
        machine.systems.insert("validation-system".into());
        machine.machine_line(&key)?;
    }
    Ok(())
}

pub async fn save(state: &AppState, input: Builder) -> Result<()> {
    save_with_status(state, input).await.map(|_| ())
}

/// Inserts or updates a builder and returns `(model, created)`.
pub async fn save_with_status(state: &AppState, input: Builder) -> Result<(builder::Model, bool)> {
    validate(state, &input)?;
    let _guard = state.builders_lock.lock().await;
    let tx = state.db.begin().await?;
    let previous = builder::Entity::find()
        .filter(builder::Column::Name.eq(&input.name))
        .one(&tx)
        .await?;
    let created = previous.is_none();
    let mut row = previous
        .as_ref()
        .map(|row| row.clone().into_active_model())
        .unwrap_or_else(|| builder::ActiveModel {
            id: Set(uuid::Uuid::new_v4().to_string()),
            name: Set(input.name.clone()),
            last_check: Set(None),
            last_error: Set(None),
            draining: Set(false),
            ..Default::default()
        });
    row.address = Set(input.address);
    row.user = Set(input.user);
    row.jobs = Set(input.jobs as i32);
    row.speed = Set(input.speed as i32);
    row.features = Set(serde_json::to_value(input.features)?);
    row.host_key = Set(input.host_key);
    row.enabled = Set(input.enabled);
    row.last_check = Set(None);
    row.last_error = Set(None);
    let saved = if previous.is_some() {
        row.update(&tx).await?
    } else {
        row.insert(&tx).await?
    };
    routing::assign(&tx, &input.name, &input.systems).await?;
    tx.commit().await?;
    write_machines(state).await?;
    Ok((saved, created))
}

/// Partial update input for `PATCH /api/v1/builders/{name}`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuilderPatch {
    pub address: Option<String>,
    pub user: Option<String>,
    pub jobs: Option<u32>,
    pub speed: Option<u32>,
    pub features: Option<BTreeSet<String>>,
    pub host_key: Option<String>,
    pub enabled: Option<bool>,
    pub systems: Option<BTreeSet<String>>,
    pub draining: Option<bool>,
}

/// Partially updates an existing builder while preserving `last_check` and `last_error`.
pub async fn patch(
    state: &AppState,
    name: &str,
    update: BuilderPatch,
) -> Result<Option<builder::Model>> {
    let _guard = state.builders_lock.lock().await;
    let tx = state.db.begin().await?;
    let Some(existing) = builder::Entity::find()
        .filter(builder::Column::Name.eq(name))
        .one(&tx)
        .await?
    else {
        return Ok(None);
    };
    let existing_systems = served(&routing::load(&tx).await?, name);
    let existing_features: BTreeSet<String> = serde_json::from_value(existing.features.clone())?;
    let merged = Builder {
        name: existing.name.clone(),
        address: update.address.unwrap_or_else(|| existing.address.clone()),
        user: update.user.unwrap_or_else(|| existing.user.clone()),
        jobs: update.jobs.unwrap_or(existing.jobs.try_into()?),
        speed: update.speed.unwrap_or(existing.speed.try_into()?),
        features: update.features.unwrap_or(existing_features),
        host_key: update.host_key.unwrap_or_else(|| existing.host_key.clone()),
        enabled: update.enabled.unwrap_or(existing.enabled),
        systems: update.systems.clone().unwrap_or(existing_systems),
    };
    validate(state, &merged)?;
    let mut row = existing.into_active_model();
    row.address = Set(merged.address);
    row.user = Set(merged.user);
    row.jobs = Set(merged.jobs as i32);
    row.speed = Set(merged.speed as i32);
    row.features = Set(serde_json::to_value(merged.features)?);
    row.host_key = Set(merged.host_key);
    row.enabled = Set(merged.enabled);
    if let Some(draining) = update.draining {
        row.draining = Set(draining);
    }
    let saved = row.update(&tx).await?;
    if let Some(systems) = update.systems {
        routing::assign(&tx, name, &systems).await?;
    }
    tx.commit().await?;
    write_machines(state).await?;
    Ok(Some(saved))
}

/// Marks a builder as draining or undrained and reconciles the machines file.
pub async fn set_draining(
    state: &AppState,
    name: &str,
    draining: bool,
) -> Result<Option<builder::Model>> {
    let _guard = state.builders_lock.lock().await;
    let Some(existing) = builder::Entity::find()
        .filter(builder::Column::Name.eq(name))
        .one(&state.db)
        .await?
    else {
        return Ok(None);
    };
    let mut active = existing.into_active_model();
    active.draining = Set(draining);
    let saved = active.update(&state.db).await?;
    write_machines(state).await?;
    Ok(Some(saved))
}

/// Removes `name`, or every builder, from a system and reconciles the machines file.
pub async fn remove_system(state: &AppState, system: &str, name: Option<&str>) -> Result<bool> {
    crate::server::core::builder::validate_word(system)?;
    let _guard = state.builders_lock.lock().await;
    let tx = state.db.begin().await?;
    let Some(mut choices) = routing::load(&tx).await?.remove(system) else {
        return Ok(false);
    };
    let before = choices.len();
    choices.retain(|choice| name.is_some_and(|name| choice.name != name));
    if choices.len() == before {
        return Ok(false);
    }
    routing::store(&tx, system, &choices).await?;
    tx.commit().await?;
    write_machines(state).await?;
    Ok(true)
}

pub async fn remove(state: &AppState, name: &str) -> Result<bool> {
    let _guard = state.builders_lock.lock().await;
    let tx = state.db.begin().await?;
    routing::assign(&tx, name, &BTreeSet::new()).await?;
    let removed = builder::Entity::delete_many()
        .filter(builder::Column::Name.eq(name))
        .exec(&tx)
        .await?
        .rows_affected
        > 0;
    tx.commit().await?;
    write_machines(state).await?;
    Ok(removed)
}

/// Makes `name` the first choice of a system and keeps its fallbacks.
pub async fn set_system(state: &AppState, system: &str, name: &str) -> Result<bool> {
    crate::server::core::builder::validate_word(system)?;
    let _guard = state.builders_lock.lock().await;
    let tx = state.db.begin().await?;
    let mut choices = routing::load(&tx).await?.remove(system).unwrap_or_default();
    routing::promote(&mut choices, name);
    store_known(state, tx, system, &choices).await
}

/// Replaces the ordered builders of a system.
pub async fn set_route(state: &AppState, system: &str, choices: &[Choice]) -> Result<bool> {
    crate::server::core::builder::validate_word(system)?;
    routing::validate(choices)?;
    let _guard = state.builders_lock.lock().await;
    let tx = state.db.begin().await?;
    store_known(state, tx, system, choices).await
}

async fn store_known(
    state: &AppState,
    tx: sea_orm::DatabaseTransaction,
    system: &str,
    choices: &[Choice],
) -> Result<bool> {
    let known = builder::Entity::find()
        .filter(builder::Column::Name.is_in(choices.iter().map(|choice| choice.name.as_str())))
        .all(&tx)
        .await?;
    if known.len() != choices.len() {
        return Ok(false);
    }
    routing::store(&tx, system, choices).await?;
    tx.commit().await?;
    write_machines(state).await?;
    Ok(true)
}

pub(crate) async fn ssh_command(
    input: &Builder,
    key: &Path,
    directory: &Path,
    operation: &str,
) -> Result<Command> {
    input.validate()?;
    crate::server::core::builder::validate_host_key(&input.host_key)?;
    let known_hosts = directory.join("known_hosts");
    atomic_write(
        &known_hosts,
        format!("cast-worker {}\n", input.host_key).as_bytes(),
    )
    .await?;
    let url = input.url()?;
    let host = match url.host().context("missing builder host")? {
        url::Host::Domain(host) => host.into(),
        url::Host::Ipv4(host) => host.to_string(),
        url::Host::Ipv6(host) => host.to_string(),
    };
    let mut command = Command::new("ssh");
    command
        .args([
            "-F",
            "/dev/null",
            "-T",
            "-oBatchMode=yes",
            "-oStrictHostKeyChecking=yes",
            "-oIdentitiesOnly=yes",
            "-oHostKeyAlias=cast-worker",
            "-oGlobalKnownHostsFile=/dev/null",
            "-oConnectTimeout=10",
            "-oServerAliveInterval=10",
            "-oServerAliveCountMax=2",
        ])
        .arg(format!("-oUserKnownHostsFile={}", known_hosts.display()))
        .arg("-i")
        .arg(key)
        .arg("-p")
        .arg(url.port().unwrap_or(22).to_string())
        .arg("-l")
        .arg(&input.user)
        .arg(host)
        .arg(operation);
    Ok(command)
}

pub async fn fetch_host_key(input: &Builder) -> Result<String> {
    let url = input.url()?;
    let host = match url.host().context("missing builder host")? {
        url::Host::Domain(host) => host.into(),
        url::Host::Ipv4(host) => host.to_string(),
        url::Host::Ipv6(host) => host.to_string(),
    };
    let mut command = Command::new("ssh-keyscan");
    command.args([
        "-t",
        "ed25519",
        "-T",
        "10",
        "-p",
        &url.port().unwrap_or(22).to_string(),
        &host,
    ]);
    let output =
        crate::server::core::process::output(&mut command, Duration::from_secs(20), 64 * 1024)
            .await?;
    ensure!(
        output.status.success(),
        "host key scan failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut candidates = BTreeSet::new();
    for line in String::from_utf8(output.stdout)?
        .lines()
        .filter(|line| !line.starts_with('#'))
    {
        let words: Vec<_> = line.split_whitespace().collect();
        if words.len() == 3 {
            let key = format!("{} {}", words[1], words[2]);
            crate::server::core::builder::validate_host_key(&key)?;
            candidates.insert(key);
        }
    }
    ensure!(
        candidates.len() == 1,
        "host key scan must return one unambiguous key"
    );
    Ok(candidates.pop_first().unwrap())
}

pub async fn check(state: &AppState, input: &Builder) -> Result<()> {
    let result = if state.config.build.ssh_key_file.is_none() {
        Err(anyhow::anyhow!("build.ssh-key-file is required"))
    } else {
        let key = state.config.build.ssh_key_runtime_dir.join("builder-key");
        let temporary = tempfile::tempdir()?;
        let mut command = Command::new("nix");
        command
            .env("TMPDIR", temporary.path())
            .args([
                "--extra-experimental-features",
                "nix-command",
                "store",
                "info",
                "--store",
                input.store_url(&key)?.as_str(),
            ])
            .env(
                "NIX_SSHOPTS",
                "-F /dev/null -oBatchMode=yes -oStrictHostKeyChecking=yes -oIdentitiesOnly=yes",
            );
        crate::server::core::process::output(&mut command, Duration::from_secs(30), 64 * 1024)
            .await
            .and_then(|output| {
                ensure!(
                    output.status.success(),
                    "builder check failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                Ok(())
            })
    };
    let _guard = state.builders_lock.lock().await;
    if let Some(current) = get(state, &input.name).await?
        && current.address == input.address
        && current.host_key == input.host_key
        && current.user == input.user
    {
        builder::Entity::update_many()
            .col_expr(
                builder::Column::LastCheck,
                sea_orm::sea_query::Expr::value(database::now()),
            )
            .col_expr(
                builder::Column::LastError,
                sea_orm::sea_query::Expr::value(
                    result.as_ref().err().map(|error| format!("{error:#}")),
                ),
            )
            .filter(builder::Column::Name.eq(&input.name))
            .exec(&state.db)
            .await?;
    }
    result
}

pub async fn check_all(state: &AppState) -> Result<Vec<serde_json::Value>> {
    prepare_key(state).await?;
    let mut results = Vec::new();
    for input in list(state).await? {
        let result = check(state, &input).await;
        results.push(serde_json::json!({
            "name": input.name,
            "enabled": input.enabled,
            "reachable": result.is_ok(),
            "error": result.err().map(|error| format!("{error:#}")),
        }));
    }
    Ok(results)
}

/// Probes all enabled builders, updates health columns, and dispatches `builder.unreachable` webhooks on newly failing builders.
pub async fn health_check_pass(state: &AppState) -> Result<Vec<serde_json::Value>> {
    let _ = prepare_key(state).await;
    let rows = builder::Entity::find()
        .filter(builder::Column::Enabled.eq(true))
        .order_by_asc(builder::Column::Name)
        .all(&state.db)
        .await?;
    let machines = list(state).await?;
    let mut results = Vec::new();
    let mut changed = false;
    for row in rows {
        let Some(machine) = machines.iter().find(|m| m.name == row.name) else {
            continue;
        };
        let was_healthy = row.last_error.is_none();
        let outcome = check(state, machine).await;
        let reachable = outcome.is_ok();
        let error = outcome.err().map(|e| format!("{e:#}"));
        changed |= was_healthy != reachable;
        if was_healthy && !reachable {
            let payload = serde_json::json!({
                "builder": row.name,
                "address": row.address,
                "systems": machine.systems,
                "error": error,
                "checked_at": database::now(),
            });
            let _ =
                crate::server::webhooks::dispatch_sync(state, "builder.unreachable", None, payload)
                    .await;
        }
        results.push(serde_json::json!({
            "name": row.name,
            "reachable": reachable,
            "error": error,
        }));
    }
    if changed && let Err(error) = reconcile(state).await {
        tracing::warn!(
            error = format!("{error:#}"),
            "updating the machines file failed"
        );
    }
    Ok(results)
}

/// Runs periodic health checks for enabled builders until shutdown.
pub async fn health_check_loop(state: AppState, mut stopped: tokio::sync::watch::Receiver<bool>) {
    let secs = state.config.build.health_check_interval_secs;
    if secs == 0 {
        return;
    }
    let mut tick = tokio::time::interval(Duration::from_secs(secs));
    tick.tick().await;
    loop {
        tokio::select! {
            _ = stopped.changed() => break,
            _ = tick.tick() => {
                if let Err(error) = health_check_pass(&state).await {
                    tracing::warn!(%error, "periodic builder health check failed");
                }
            }
        }
    }
}
