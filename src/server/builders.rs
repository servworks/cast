use std::{collections::BTreeSet, path::Path, time::Duration};

use crate::server::core::builder::Builder;
use anyhow::{Context, Result, ensure};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, QueryOrder, Set,
    TransactionTrait, sea_query::OnConflict,
};
use tokio::{io::AsyncWriteExt, process::Command};

use crate::server::{
    AppState,
    database::{
        self,
        entities::{builder, system_map},
    },
};

pub async fn list(state: &AppState) -> Result<Vec<Builder>> {
    let maps = system_map::Entity::find().all(&state.db).await?;
    builder::Entity::find()
        .order_by_asc(builder::Column::Name)
        .all(&state.db)
        .await?
        .into_iter()
        .map(|row| {
            let systems = maps
                .iter()
                .filter(|map| map.builder_name == row.name)
                .map(|map| map.system.clone())
                .collect();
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
    for binding in crate::server::workers::bindings(state).await? {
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
    validate(state, &input)?;
    let _guard = state.builders_lock.lock().await;
    let tx = state.db.begin().await?;
    let previous = builder::Entity::find()
        .filter(builder::Column::Name.eq(&input.name))
        .one(&tx)
        .await?;
    let mut row = previous
        .as_ref()
        .map(|row| row.clone().into_active_model())
        .unwrap_or_else(|| builder::ActiveModel {
            id: Set(uuid::Uuid::new_v4().to_string()),
            name: Set(input.name.clone()),
            last_check: Set(None),
            last_error: Set(None),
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
    if previous.is_some() {
        row.update(&tx).await?;
    } else {
        row.insert(&tx).await?;
    }
    system_map::Entity::delete_many()
        .filter(system_map::Column::BuilderName.eq(&input.name))
        .exec(&tx)
        .await?;
    for system in input.systems {
        system_map::Entity::insert(system_map::ActiveModel {
            id: Set(uuid::Uuid::new_v4().to_string()),
            system: Set(system),
            builder_name: Set(input.name.clone()),
        })
        .on_conflict(
            OnConflict::column(system_map::Column::System)
                .update_column(system_map::Column::BuilderName)
                .to_owned(),
        )
        .exec(&tx)
        .await?;
    }
    tx.commit().await?;
    write_machines(state).await
}

pub async fn remove(state: &AppState, name: &str) -> Result<bool> {
    let _guard = state.builders_lock.lock().await;
    let removed = builder::Entity::delete_many()
        .filter(builder::Column::Name.eq(name))
        .exec(&state.db)
        .await?
        .rows_affected
        > 0;
    write_machines(state).await?;
    Ok(removed)
}

pub async fn set_system(state: &AppState, system: &str, name: &str) -> Result<bool> {
    crate::server::core::builder::validate_word(system)?;
    let _guard = state.builders_lock.lock().await;
    if builder::Entity::find()
        .filter(builder::Column::Name.eq(name))
        .one(&state.db)
        .await?
        .is_none()
    {
        return Ok(false);
    }
    system_map::Entity::insert(system_map::ActiveModel {
        id: Set(uuid::Uuid::new_v4().to_string()),
        system: Set(system.into()),
        builder_name: Set(name.into()),
    })
    .on_conflict(
        OnConflict::column(system_map::Column::System)
            .update_column(system_map::Column::BuilderName)
            .to_owned(),
    )
    .exec(&state.db)
    .await?;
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
    ensure!(
        state.config.build.ssh_key_file.is_some(),
        "build.ssh-key-file is required"
    );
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
    let result =
        crate::server::core::process::output(&mut command, Duration::from_secs(30), 64 * 1024)
            .await
            .and_then(|output| {
                ensure!(
                    output.status.success(),
                    "builder check failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                Ok(())
            });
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
