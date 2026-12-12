pub mod cli;
pub mod config;
pub mod exec;
pub mod http;
pub mod logs;
pub mod runs;
pub mod step;

use std::process::ExitCode;

use crate::server::core::api::AddRepo;
use anyhow::{Context, Result, ensure};
use cli::{
    Args, ArtifactCommand, BuilderCommand, Command, JobCommand, RepoCommand, SecretCommand,
    SshKeyCommand, SystemCommand,
};
use config::Config;
use http::{Api, component, print_json, repo_path};
use reqwest::Method;
use serde_json::{Value, json};

pub async fn run(args: Args) -> ExitCode {
    let result = tokio::select! {
        result = execute(args) => result,
        signal = tokio::signal::ctrl_c() => signal.context("handling interrupt").map(|()| 130),
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::from(2)
        }
    }
}

async fn execute(args: Args) -> Result<u8> {
    if let Command::Exec {
        targets,
        list,
        json,
        remote,
        local,
        repo,
        system,
        extract,
        out,
        out_link,
        no_cache,
        watch,
        event,
        tag,
        inputs,
        secrets,
        only,
        no_sandbox,
    } = args.command
    {
        let use_remote = if local {
            false
        } else {
            remote
                || std::env::var("CAST_REMOTE")
                    .ok()
                    .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes"))
        };
        let api = if use_remote && !list {
            let path = args.config.map(Ok).unwrap_or_else(config::default_path)?;
            let cfg = Config::load(&path)?;
            let server = config::resolve_server(&cfg, args.server.as_deref())?;
            Some(Api::new(&server)?)
        } else {
            None
        };
        return exec::exec(
            exec::Options {
                targets,
                list,
                json,
                remote: use_remote,
                repo,
                system,
                extract,
                out,
                out_link,
                no_cache,
                watch,
                event,
                tag,
                inputs,
                secrets,
                only,
                sandbox: !no_sandbox,
            },
            api,
        )
        .await;
    }
    let path = args.config.map(Ok).unwrap_or_else(config::default_path)?;
    let mut config = Config::load(&path)?;
    let command = match args.command {
        Command::Login {
            name,
            url,
            token,
            web,
            ssh,
            identity,
            insecure_http,
            set_default,
            issuer,
        } => {
            ensure!(!name.is_empty(), "server name cannot be empty");
            config::ensure_transport(&url, insecure_http)?;
            if let Some(ref raw_issuer) = issuer {
                let parsed = url::Url::parse(raw_issuer).context("parsing --issuer URL")?;
                config::ensure_transport(&parsed, insecure_http)?;
            }
            let token = if web {
                Some(oath::client::run_web_login(&url).await?)
            } else if ssh {
                let ns = oath::flows::ssh_login_namespace("cast")?;
                Some(oath::client::run_ssh_login(&url, &ns, identity.as_deref()).await?)
            } else {
                oath::client::resolve_direct_token(config::APP, token.as_deref())?
            };
            let mut server = config::new_server(url, token.clone(), insecure_http)?;
            server.issuer = issuer.clone();
            if let (Some(iss), Some(tok)) = (issuer.as_deref(), token.as_deref()) {
                oath::client::OathSessionStore::save_default_jwt(iss, tok)?;
            }
            config.servers.insert(name.clone(), server);
            if set_default || config.default_server.is_none() {
                config.default_server = Some(name);
            }
            config.save(&path)?;
            return Ok(0);
        }
        Command::Use { name } => {
            config.set_default(&name)?;
            config.save(&path)?;
            return Ok(0);
        }
        command => command,
    };
    let server = config::resolve_server(&config, args.server.as_deref())?;
    let api = Api::new(&server)?;
    let value = match command {
        Command::Health => api.request(Method::GET, "health", None).await?,
        Command::Whoami => api.request(Method::GET, "auth/whoami", None).await?,
        Command::SshKey { command } => ssh_key(&api, command).await?,
        Command::Repo { command } => repo(&api, command).await?,
        Command::Run { command } => return runs::execute(&api, command).await,
        Command::Job {
            command: JobCommand::Restart { id },
        } => {
            api.request(
                Method::POST,
                &format!("jobs/{}/restart", component(&id)?),
                None,
            )
            .await?
        }
        Command::Artifact {
            command: ArtifactCommand::List { job },
        } => {
            api.request(
                Method::GET,
                &format!("jobs/{}/artifacts", component(&job)?),
                None,
            )
            .await?
        }
        Command::Artifact {
            command: ArtifactCommand::Get { job, name, output },
        } => {
            use std::io::Write;
            let path = format!("jobs/{}/artifacts/{}", component(&job)?, component(&name)?);
            let mut response = api
                .response(reqwest::Method::GET, &path, &[], None, true)
                .await?;
            let mut sink: Box<dyn Write> = match &output {
                Some(path) => Box::new(std::fs::File::create(path)?),
                None => Box::new(std::io::stdout().lock()),
            };
            while let Some(chunk) = response.chunk().await? {
                sink.write_all(&chunk)?;
            }
            sink.flush()?;
            return Ok(0);
        }
        Command::Job {
            command: JobCommand::Attempts { id },
        } => {
            api.request(
                Method::GET,
                &format!("jobs/{}/attempts", component(&id)?),
                None,
            )
            .await?
        }
        Command::Job {
            command:
                JobCommand::Observations {
                    attempt,
                    after,
                    limit,
                },
        } => {
            api.request(
                Method::GET,
                &format!(
                    "attempts/{}/observations?after={after}&limit={limit}",
                    component(&attempt)?
                ),
                None,
            )
            .await?
        }
        Command::Log { id, follow, eval } => {
            logs::execute(&api, &id, follow, eval).await?;
            return Ok(0);
        }
        Command::Builder { command } => return builder(&api, command).await,
        Command::Secret { command } => secret(&api, command).await?,
        Command::System {
            command: SystemCommand::List,
        } => api.request(Method::GET, "systems", None).await?,
        Command::System {
            command: SystemCommand::Set { system, builder },
        } => {
            component(&builder)?;
            api.request(
                Method::PUT,
                &format!("systems/{}", component(&system)?),
                Some(json!({"builder": builder})),
            )
            .await?
        }
        Command::Login { .. } | Command::Use { .. } | Command::Exec { .. } => unreachable!(),
    };
    print_json(&value)?;
    Ok(0)
}

async fn ssh_key(api: &Api, command: SshKeyCommand) -> Result<Value> {
    match command {
        SshKeyCommand::Add { name, pubkey } => {
            let raw = if pubkey == "-" {
                let mut buf = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin().lock(), &mut buf)?;
                buf
            } else {
                std::fs::read_to_string(&pubkey)
                    .with_context(|| format!("reading SSH public key {pubkey}"))?
            };
            let public_key = raw.trim().to_owned();
            ensure!(!public_key.is_empty(), "SSH public key is empty");
            api.request(
                Method::POST,
                "auth/ssh-keys",
                Some(json!({"name": name, "public_key": public_key})),
            )
            .await
        }
        SshKeyCommand::List => api.request(Method::GET, "auth/ssh-keys", None).await,
        SshKeyCommand::Revoke { id } => {
            api.request(
                Method::DELETE,
                &format!("auth/ssh-keys/{}", component(&id)?),
                None,
            )
            .await
        }
    }
}

async fn repo(api: &Api, command: RepoCommand) -> Result<Value> {
    match command {
        RepoCommand::List => api.request(Method::GET, "repos", None).await,
        RepoCommand::Remove { repo } => api.request(Method::DELETE, &repo_path(&repo)?, None).await,
        RepoCommand::Enable { repo } => {
            api.request(
                Method::PATCH,
                &repo_path(&repo)?,
                Some(json!({"enabled": true})),
            )
            .await
        }
        RepoCommand::Disable { repo } => {
            api.request(
                Method::PATCH,
                &repo_path(&repo)?,
                Some(json!({"enabled": false})),
            )
            .await
        }
        RepoCommand::Run { repo, inputs } => {
            let path = format!("{}/dispatch", repo_path(&repo)?);
            let inputs: std::collections::BTreeMap<_, _> = inputs.into_iter().collect();
            api.request(Method::POST, &path, Some(json!({"inputs": inputs})))
                .await
        }
        RepoCommand::Caches { repo, caches } => {
            let path = format!("{}/caches", repo_path(&repo)?);
            if caches.is_empty() {
                api.request(Method::GET, &path, None).await
            } else {
                api.request(Method::PUT, &path, Some(json!({"caches": caches})))
                    .await
            }
        }
        RepoCommand::Settings { repo, set } => {
            let path = format!("{}/settings", repo_path(&repo)?);
            match set {
                None => api.request(Method::GET, &path, None).await,
                Some(raw) => {
                    let payload = if raw == "-" {
                        let mut buf = String::new();
                        std::io::Read::read_to_string(&mut std::io::stdin().lock(), &mut buf)?;
                        buf
                    } else {
                        raw
                    };
                    let body: Value =
                        serde_json::from_str(&payload).context("settings must be valid JSON")?;
                    api.request(Method::PUT, &path, Some(body)).await
                }
            }
        }
        RepoCommand::Add {
            url,
            owner,
            name,
            branch,
            interval,
            credentials_ref,
        } => {
            let segments: Vec<_> = url
                .path_segments()
                .context("git URL must have a path")?
                .filter(|p| !p.is_empty())
                .collect();
            let name = name
                .or_else(|| {
                    segments
                        .last()
                        .map(|s| s.strip_suffix(".git").unwrap_or(s).to_string())
                })
                .context("pass --name")?;
            let owner = owner
                .or_else(|| segments.iter().rev().nth(1).map(|s| s.to_string()))
                .context("pass --owner")?;
            let input = AddRepo {
                url: url.to_string(),
                owner,
                name,
                default_branch: branch,
                poll_interval: interval.as_secs(),
                credentials_ref,
            };
            input.validate()?;
            api.request(Method::POST, "repos", Some(serde_json::to_value(input)?))
                .await
        }
    }
}

async fn secret(api: &Api, command: SecretCommand) -> Result<Value> {
    let scope = |repo: &Option<String>| -> Result<String> {
        Ok(match repo {
            Some(repo) => format!("{}/secrets", repo_path(repo)?),
            None => "secrets".into(),
        })
    };
    match command {
        SecretCommand::Set { name, repo, refs } => {
            let value = config::read_token(std::io::stdin().lock())?;
            let path = format!("{}/{}", scope(&repo)?, component(&name)?);
            api.request(
                Method::PUT,
                &path,
                Some(json!({"value": value, "refs": refs})),
            )
            .await
        }
        SecretCommand::List { repo } => api.request(Method::GET, &scope(&repo)?, None).await,
        SecretCommand::Rm { name, repo } => {
            let path = format!("{}/{}", scope(&repo)?, component(&name)?);
            api.request(Method::DELETE, &path, None).await
        }
    }
}

async fn builder(api: &Api, command: BuilderCommand) -> Result<u8> {
    let value = match command {
        BuilderCommand::Policy {
            name,
            trusted,
            labels,
            slots,
        } => {
            let path = format!("builders/{}/policy", component(&name)?);
            api.request(
                Method::PUT,
                &path,
                Some(json!({"trusted": trusted, "labels": labels, "slots": slots})),
            )
            .await?
        }
        BuilderCommand::ProbeJobs { name } => {
            let path = format!("builders/{}/job-probe", component(&name)?);
            api.request(Method::POST, &path, None).await?
        }
        BuilderCommand::List => api.request(Method::GET, "builders", None).await?,
        BuilderCommand::Add {
            name,
            address,
            user,
            jobs,
            speed,
            systems,
            features,
            host_key,
            enabled,
        } => {
            let input = crate::server::core::builder::Builder {
                name,
                address,
                user,
                jobs,
                speed,
                systems: systems.into_iter().collect(),
                features: features.into_iter().collect(),
                host_key,
                enabled,
            };
            input.validate()?;
            api.request(Method::POST, "builders", Some(serde_json::to_value(input)?))
                .await?
        }
        BuilderCommand::Check { name } => {
            let value = api
                .request(
                    Method::POST,
                    &format!("builders/{}/check", component(&name)?),
                    None,
                )
                .await?;
            let reachable = value["reachable"]
                .as_bool()
                .context("missing builder check result")?;
            print_json(&value)?;
            return Ok(if reachable { 0 } else { 1 });
        }
        BuilderCommand::Inspect { name } => {
            let value = api
                .request(
                    Method::POST,
                    &format!("builders/{}/inspect", component(&name)?),
                    None,
                )
                .await?;
            let status = value["inspection_status"]
                .as_str()
                .context("missing inspection result")?;
            anyhow::ensure!(
                matches!(status, "available" | "unavailable"),
                "invalid inspection result"
            );
            print_json(&value)?;
            return Ok(u8::from(status != "available"));
        }
        BuilderCommand::Capabilities { name } => {
            api.request(
                Method::GET,
                &format!("builders/{}/capabilities", component(&name)?),
                None,
            )
            .await?
        }
        BuilderCommand::CancelProbe { name, system } => {
            api.request(
                Method::POST,
                &format!(
                    "builders/{}/probe/{}/cancel",
                    component(&name)?,
                    component(&system)?
                ),
                None,
            )
            .await?
        }
        BuilderCommand::Probe {
            name,
            system,
            emulated_on,
            no_wait,
        } => {
            let request = crate::server::core::worker::ProbeRequest {
                system: system.clone(),
                mode: if emulated_on.is_some() {
                    crate::server::core::worker::ExecutionMode::Emulated
                } else {
                    crate::server::core::worker::ExecutionMode::Native
                },
                native_system: emulated_on.unwrap_or_else(|| system.clone()),
            };
            request.validate()?;
            let value = api
                .request(
                    Method::POST,
                    &format!("builders/{}/probe", component(&name)?),
                    Some(serde_json::to_value(request)?),
                )
                .await?;
            if no_wait {
                print_json(&value)?;
                return Ok(0);
            }
            let generation = value["generation"]
                .as_str()
                .context("missing probe generation")?
                .to_owned();
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3660);
            loop {
                anyhow::ensure!(
                    tokio::time::Instant::now() < deadline,
                    "probe wait timed out; inspect builder capabilities or cancel the queued probe"
                );
                let values = api
                    .request(
                        Method::GET,
                        &format!("builders/{}/capabilities", component(&name)?),
                        None,
                    )
                    .await?;
                let current = values
                    .as_array()
                    .context("invalid capability list")?
                    .iter()
                    .find(|v| v["system"] == system)
                    .context("probe was removed")?;
                anyhow::ensure!(
                    current["generation"] == generation,
                    "probe was superseded; inspect builder capabilities"
                );
                if !matches!(current["status"].as_str(), Some("queued" | "running")) {
                    print_json(current)?;
                    return Ok(if current["ready"] == true { 0 } else { 1 });
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
        BuilderCommand::Hostkey { name } => {
            api.request(
                Method::POST,
                &format!("builders/{}/hostkey", component(&name)?),
                None,
            )
            .await?
        }
        BuilderCommand::Remove { name } => {
            api.request(
                Method::DELETE,
                &format!("builders/{}", component(&name)?),
                None,
            )
            .await?
        }
    };
    print_json(&value)?;
    Ok(0)
}
