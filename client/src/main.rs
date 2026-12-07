mod cli;
mod config;
mod exec;
mod http;
mod logs;
mod runs;

use std::process::ExitCode;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use cli::{
    Args, ArtifactCommand, BuilderCommand, Command, JobCommand, RepoCommand, SecretCommand,
    SystemCommand,
};
use config::{Config, Server};
use http::{Api, component, print_json, repo_path};
use muros::api::AddRepo;
use reqwest::Method;
use serde_json::{Value, json};

fn main() -> ExitCode {
    if let Some(result) = muros::lua_worker::worker_entry() {
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error:#}");
                ExitCode::from(2)
            }
        };
    }
    match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime.block_on(run()),
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::from(2)
        }
    }
}

async fn run() -> ExitCode {
    let args = Args::parse();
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
        job,
        event,
        tag,
        inputs,
        secrets,
        only,
        no_sandbox,
    } = args.command
    {
        return exec::exec(exec::Options {
            job,
            event,
            tag,
            inputs,
            secrets,
            only,
            sandbox: !no_sandbox,
        })
        .await;
    }
    let path = args.config.map(Ok).unwrap_or_else(config::default_path)?;
    let mut config = Config::load(&path)?;
    let command = match args.command {
        Command::Login {
            name,
            url,
            token,
            insecure_http,
        } => {
            ensure!(!name.is_empty(), "server name cannot be empty");
            config::ensure_transport(&url, insecure_http)?;
            let token = match token.as_deref() {
                Some("-") => Some(config::read_token(std::io::stdin().lock())?),
                Some(_) => {
                    eprintln!(
                        "warning: a token passed as an argument is visible in shell history and process listings; use - or MUROS_TOKEN"
                    );
                    token
                }
                None => match std::env::var("MUROS_TOKEN") {
                    Ok(token) if !token.is_empty() => Some(token),
                    _ => config::prompt_token()?,
                },
            };
            config
                .servers
                .insert(name.clone(), Server::new(url, token)?);
            config.default_server = Some(name);
            config.save(&path)?;
            return Ok(0);
        }
        Command::Use { name } => {
            config.selected(Some(&name))?;
            config.default_server = Some(name);
            config.save(&path)?;
            return Ok(0);
        }
        command => command,
    };
    let api = Api::new(config.selected(args.server.as_deref())?)?;
    let value = match command {
        Command::Health => api.request(Method::GET, "health", None).await?,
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
                    let body: Value = serde_json::from_str(&payload)
                        .context("settings must be valid JSON")?;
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
            let input = muros::builder::Builder {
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
            let request = muros::worker::ProbeRequest {
                system: system.clone(),
                mode: if emulated_on.is_some() {
                    muros::worker::ExecutionMode::Emulated
                } else {
                    muros::worker::ExecutionMode::Native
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
