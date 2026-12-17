pub mod cli;
pub mod config;
pub mod exec;
pub mod http;
pub mod logs;
pub mod runs;
pub mod step;

use std::{collections::BTreeMap, process::ExitCode};

use crate::server::core::api::AddRepo;
use anyhow::{Context, Result, bail, ensure};
use cli::{
    ApiCommand, Args, ArtifactCommand, BuilderCommand, Command, JobCommand, PinCommand, PubCommand,
    RepoCommand, RepoScheduleAction, SecretCommand, SshKeyCommand, SystemCommand, TokenCommand,
    WebhookCommand,
};
use config::Config;
use http::{Api, component, print_json, repo_path};
use reqwest::Method;
use serde_json::{Map, Value, json};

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
    let json_flag = args.json;
    if let Command::Exec {
        targets,
        list,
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
                json: json_flag,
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
        Command::Job { command } => return job(&api, command).await,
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
        Command::Log {
            id,
            follow,
            eval,
            tail,
            head,
            grep,
            timestamps,
            download,
        } => {
            logs::execute(
                &api,
                &id,
                logs::LogOptions {
                    follow,
                    eval,
                    tail,
                    head,
                    grep,
                    timestamps,
                    download,
                },
            )
            .await?;
            return Ok(0);
        }
        Command::Builder { command } => return builder(&api, command).await,
        Command::Secret { command } => secret(&api, command).await?,
        Command::System { command } => match command {
            SystemCommand::List => api.request(Method::GET, "systems", None).await?,
            SystemCommand::Set { system, builder } => {
                component(&builder)?;
                api.request(
                    Method::PUT,
                    &format!("systems/{}", component(&system)?),
                    Some(json!({"builder": builder})),
                )
                .await?
            }
            SystemCommand::Rm { system } => {
                api.request(
                    Method::DELETE,
                    &format!("systems/{}", component(&system)?),
                    None,
                )
                .await?
            }
        },
        Command::Pub { command } => publication(&api, command).await?,
        Command::Pin { command } => pin(&api, command).await?,
        Command::Queue => api.request(Method::GET, "queues", None).await?,
        Command::Feed { after, limit, wait } => {
            let mut q: Vec<(String, String)> = Vec::new();
            if let Some(a) = after {
                q.push(("after".into(), a.to_string()));
            }
            if let Some(l) = limit {
                q.push(("limit".into(), l.to_string()));
            }
            if let Some(w) = wait {
                q.push(("wait".into(), w));
            }
            let refs: Vec<(&str, &str)> = q.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            api.query(Method::GET, "feed", &refs, None).await?
        }
        Command::Token { command } => token_cmd(&api, command).await?,
        Command::Webhook { command } => webhook_cmd(&api, command).await?,
        Command::Analytics { repo, days } => {
            let days_s = days.to_string();
            let path = match repo {
                Some(r) => {
                    let (owner, name) = r
                        .rsplit_once('/')
                        .context("repository must be owner/name")?;
                    crate::server::core::api::validate_repo_owner(owner)?;
                    crate::server::core::api::validate_repo_component(name)?;
                    format!("analytics/repos/{}/{name}", owner.replace('/', "%2F"))
                }
                None => "analytics/overview".into(),
            };
            api.query(Method::GET, &path, &[("days", days_s.as_str())], None)
                .await?
        }
        Command::Gc { dry_run } => {
            api.request(Method::POST, "gc", Some(json!({"dry_run": dry_run})))
                .await?
        }
        Command::Api {
            command: ApiCommand::Schema,
        } => api.request(Method::GET, "schema", None).await?,
        Command::Login { .. } | Command::Use { .. } | Command::Exec { .. } => unreachable!(),
    };
    print_json(&value)?;
    Ok(0)
}

async fn job(api: &Api, command: JobCommand) -> Result<u8> {
    let value = match command {
        JobCommand::Show { id } => {
            api.request(Method::GET, &format!("jobs/{}", component(&id)?), None)
                .await?
        }
        JobCommand::Cancel { id } => {
            api.request(
                Method::POST,
                &format!("jobs/{}/cancel", component(&id)?),
                None,
            )
            .await?
        }
        JobCommand::Nar {
            id,
            format,
            output,
            output_name,
        } => {
            use std::io::Write;
            let mut q = vec![("format", format.as_str())];
            if let Some(ref name) = output_name {
                q.push(("output", name.as_str()));
            }
            let path = format!("jobs/{}/nar", component(&id)?);
            let mut response = api.response(Method::GET, &path, &q, None, true).await?;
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
        JobCommand::Provenance { id } => {
            api.request(
                Method::GET,
                &format!("jobs/{}/provenance", component(&id)?),
                None,
            )
            .await?
        }
        JobCommand::Restart { id } => {
            api.request(
                Method::POST,
                &format!("jobs/{}/restart", component(&id)?),
                None,
            )
            .await?
        }
        JobCommand::Attempts { id } => {
            api.request(
                Method::GET,
                &format!("jobs/{}/attempts", component(&id)?),
                None,
            )
            .await?
        }
        JobCommand::Observations {
            attempt,
            after,
            limit,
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
    };
    print_json(&value)?;
    Ok(0)
}

async fn ssh_key(api: &Api, command: SshKeyCommand) -> Result<Value> {
    match command {
        SshKeyCommand::Add {
            name,
            pubkey,
            admin,
            permissions,
        } => {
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
            let mut body = Map::new();
            body.insert("name".into(), json!(name));
            body.insert("public_key".into(), json!(public_key));
            if admin {
                body.insert("admin".into(), json!(true));
            }
            if let Some(perms_raw) = permissions {
                let perms: Value =
                    serde_json::from_str(&perms_raw).context("--permissions must be valid JSON")?;
                body.insert("permissions".into(), perms);
            }
            api.request(Method::POST, "auth/ssh-keys", Some(Value::Object(body)))
                .await
        }
        SshKeyCommand::List { subject } => {
            let query: Vec<(&str, &str)> = subject
                .as_deref()
                .map(|s| vec![("subject", s)])
                .unwrap_or_default();
            api.query(Method::GET, "auth/ssh-keys", &query, None).await
        }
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
        RepoCommand::Show { repo } => api.request(Method::GET, &repo_path(&repo)?, None).await,
        RepoCommand::Edit {
            repo,
            url,
            branch,
            poll_interval,
            credentials,
            clear_credentials,
            enabled,
            private,
            forge,
            description,
            priority,
            build_timeout,
            eval_timeout,
            max_concurrent,
            retention_age,
            retention_runs,
        } => {
            let mut body = Map::new();
            if let Some(v) = url {
                body.insert("url".into(), json!(v));
            }
            if let Some(v) = branch {
                body.insert("default_branch".into(), json!(v));
            }
            if let Some(v) = poll_interval {
                body.insert("poll_interval_secs".into(), json!(v.as_secs()));
            }
            if clear_credentials {
                body.insert("credentials_ref".into(), Value::Null);
            } else if let Some(v) = credentials {
                body.insert("credentials_ref".into(), json!(v));
            }
            if let Some(v) = enabled {
                body.insert("enabled".into(), json!(v));
            }
            if let Some(v) = private {
                body.insert("private".into(), json!(v));
            }
            if let Some(v) = forge {
                body.insert("forge".into(), json!(v));
            }
            if let Some(v) = description {
                body.insert("description".into(), json!(v));
            }
            if let Some(v) = priority {
                body.insert("default_priority".into(), json!(v));
            }
            if let Some(v) = build_timeout {
                body.insert("build_timeout_secs".into(), json!(v.as_secs() as i64));
            }
            if let Some(v) = eval_timeout {
                body.insert("eval_timeout_secs".into(), json!(v.as_secs() as i64));
            }
            if let Some(v) = max_concurrent {
                body.insert("max_concurrent_jobs".into(), json!(v));
            }
            if let Some(v) = retention_age {
                body.insert("retention_run_age_secs".into(), json!(v.as_secs() as i64));
            }
            if let Some(v) = retention_runs {
                body.insert("retention_runs_per_repo".into(), json!(v));
            }
            ensure!(!body.is_empty(), "supply at least one field to edit");
            api.request(Method::PATCH, &repo_path(&repo)?, Some(Value::Object(body)))
                .await
        }
        RepoCommand::Refs {
            repo,
            kind,
            q,
            limit,
            offset,
        } => {
            let path = format!("{}/refs", repo_path(&repo)?);
            let mut query: Vec<(String, String)> = Vec::new();
            if let Some(k) = kind {
                query.push(("kind".into(), k));
            }
            if let Some(needle) = q {
                query.push(("q".into(), needle));
            }
            if let Some(l) = limit {
                query.push(("limit".into(), l.to_string()));
            }
            if let Some(o) = offset {
                query.push(("offset".into(), o.to_string()));
            }
            let refs: Vec<(&str, &str)> = query
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            api.query(Method::GET, &path, &refs, None).await
        }
        RepoCommand::FlakeInputs { repo, reference } => {
            let path = format!("{}/flake-inputs", repo_path(&repo)?);
            let query: Vec<(&str, &str)> = reference
                .as_deref()
                .map(|r| vec![("ref", r)])
                .unwrap_or_default();
            api.query(Method::GET, &path, &query, None).await
        }
        RepoCommand::Outputs {
            repo,
            reference,
            run_id,
            system,
        } => {
            let path = format!("{}/outputs", repo_path(&repo)?);
            let mut query: Vec<(&str, &str)> = Vec::new();
            if let Some(ref r) = reference {
                query.push(("ref", r.as_str()));
            }
            if let Some(ref id) = run_id {
                query.push(("run_id", id.as_str()));
            }
            if let Some(ref s) = system {
                query.push(("system", s.as_str()));
            }
            api.query(Method::GET, &path, &query, None).await
        }
        RepoCommand::Schedules { repo, action } => {
            let base = format!("{}/schedules", repo_path(&repo)?);
            match action {
                None => api.request(Method::GET, &base, None).await,
                Some(RepoScheduleAction::Pause { name }) => {
                    api.request(
                        Method::POST,
                        &format!("{base}/{}/pause", component(&name)?),
                        None,
                    )
                    .await
                }
                Some(RepoScheduleAction::Resume { name }) => {
                    api.request(
                        Method::POST,
                        &format!("{base}/{}/resume", component(&name)?),
                        None,
                    )
                    .await
                }
                Some(RepoScheduleAction::Fire { name }) => {
                    api.request(
                        Method::POST,
                        &format!("{base}/{}/fire", component(&name)?),
                        None,
                    )
                    .await
                }
            }
        }
        RepoCommand::Trigger {
            repo,
            reference,
            branch,
            tag,
            commit,
            attrs,
            inputs,
            priority,
            force,
        } => {
            let path = format!("{}/trigger", repo_path(&repo)?);
            let mut body = Map::new();
            if let Some(v) = reference {
                body.insert("ref".into(), json!(v));
            }
            if let Some(v) = branch {
                body.insert("branch".into(), json!(v));
            }
            if let Some(v) = tag {
                body.insert("tag".into(), json!(v));
            }
            if let Some(v) = commit {
                body.insert("commit".into(), json!(v));
            }
            if !attrs.is_empty() {
                body.insert("attributes".into(), json!(attrs));
            }
            if !inputs.is_empty() {
                let map: BTreeMap<_, _> = inputs.into_iter().collect();
                body.insert("inputs".into(), json!(map));
            }
            if let Some(v) = priority {
                body.insert("priority".into(), json!(v));
            }
            if force {
                body.insert("force_rebuild".into(), json!(true));
            }
            api.request(Method::POST, &path, Some(Value::Object(body)))
                .await
        }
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
            let inputs: BTreeMap<_, _> = inputs.into_iter().collect();
            api.request(Method::POST, &path, Some(json!({"inputs": inputs})))
                .await
        }
        RepoCommand::Caches {
            repo,
            clear,
            caches,
        } => {
            let path = format!("{}/caches", repo_path(&repo)?);
            if clear || (caches.len() == 1 && caches[0] == "clear") {
                api.request(Method::DELETE, &path, None).await
            } else if caches.is_empty() {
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
                private: false,
                forge: None,
                description: None,
                default_priority: None,
                build_timeout_secs: None,
                eval_timeout_secs: None,
                max_concurrent_jobs: None,
                retention_run_age_secs: None,
                retention_runs_per_repo: None,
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
            if trusted.is_none() && labels.is_empty() && slots.is_none() {
                api.request(Method::GET, &path, None).await?
            } else {
                let effective_trusted = match trusted {
                    Some(v) => v,
                    None => api
                        .request(Method::GET, &path, None)
                        .await
                        .ok()
                        .and_then(|cur| cur["trusted"].as_bool())
                        .unwrap_or(false),
                };
                api.request(
                    Method::PUT,
                    &path,
                    Some(json!({"trusted": effective_trusted, "labels": labels, "slots": slots})),
                )
                .await?
            }
        }
        BuilderCommand::ProbeJobs { name } => {
            let path = format!("builders/{}/job-probe", component(&name)?);
            api.request(Method::POST, &path, None).await?
        }
        BuilderCommand::List => api.request(Method::GET, "builders", None).await?,
        BuilderCommand::Show { name, include } => {
            let path = format!("builders/{}", component(&name)?);
            let query: Vec<(&str, &str)> = include
                .as_deref()
                .map(|i| vec![("include", i)])
                .unwrap_or_default();
            api.query(Method::GET, &path, &query, None).await?
        }
        BuilderCommand::Edit {
            name,
            address,
            user,
            jobs,
            speed,
            systems,
            features,
            host_key,
            enabled,
            draining,
        } => {
            let mut body = Map::new();
            if let Some(v) = address {
                body.insert("address".into(), json!(v));
            }
            if let Some(v) = user {
                body.insert("user".into(), json!(v));
            }
            if let Some(v) = jobs {
                body.insert("jobs".into(), json!(v));
            }
            if let Some(v) = speed {
                body.insert("speed".into(), json!(v));
            }
            if let Some(v) = systems {
                body.insert("systems".into(), json!(v));
            }
            if let Some(v) = features {
                body.insert("features".into(), json!(v));
            }
            if let Some(v) = host_key {
                body.insert("host_key".into(), json!(v));
            }
            if let Some(v) = enabled {
                body.insert("enabled".into(), json!(v));
            }
            if let Some(v) = draining {
                body.insert("draining".into(), json!(v));
            }
            ensure!(!body.is_empty(), "supply at least one field to edit");
            api.request(
                Method::PATCH,
                &format!("builders/{}", component(&name)?),
                Some(Value::Object(body)),
            )
            .await?
        }
        BuilderCommand::Drain { name } => {
            api.request(
                Method::POST,
                &format!("builders/{}/drain", component(&name)?),
                None,
            )
            .await?
        }
        BuilderCommand::Undrain { name } => {
            api.request(
                Method::POST,
                &format!("builders/{}/undrain", component(&name)?),
                None,
            )
            .await?
        }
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

async fn publication(api: &Api, command: PubCommand) -> Result<Value> {
    match command {
        PubCommand::List {
            status,
            repo,
            run_id,
            endpoint,
            limit,
            offset,
        } => {
            let mut q: Vec<(String, String)> = Vec::new();
            if let Some(v) = status {
                q.push(("status".into(), v));
            }
            if let Some(v) = repo {
                q.push(("repo".into(), v));
            }
            if let Some(v) = run_id {
                q.push(("run_id".into(), v));
            }
            if let Some(v) = endpoint {
                q.push(("endpoint".into(), v));
            }
            if let Some(v) = limit {
                q.push(("limit".into(), v.to_string()));
            }
            if let Some(v) = offset {
                q.push(("offset".into(), v.to_string()));
            }
            let refs: Vec<(&str, &str)> = q.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            api.query(Method::GET, "publications", &refs, None).await
        }
        PubCommand::Retry { id } => {
            api.request(
                Method::POST,
                &format!("publications/{}/retry", component(&id)?),
                None,
            )
            .await
        }
        PubCommand::RetryFailed { repo, run_id } => {
            let mut body = Map::new();
            if let Some(v) = repo {
                body.insert("repo".into(), json!(v));
            }
            if let Some(v) = run_id {
                body.insert("run_id".into(), json!(v));
            }
            let payload = (!body.is_empty()).then_some(Value::Object(body));
            api.request(Method::POST, "publications/retry-failed", payload)
                .await
        }
    }
}

async fn resolve_pin_key(api: &Api, target: &str) -> Result<String> {
    if target.len() == 64 && target.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(target.to_owned());
    }
    let pins = api.request(Method::GET, "pins", None).await?;
    let list = pins.as_array().context("invalid pins list")?;
    let matches: Vec<&str> = list
        .iter()
        .filter(|p| p["key"].as_str() == Some(target) || p["name"].as_str() == Some(target))
        .filter_map(|p| p["key"].as_str())
        .collect();
    match matches.as_slice() {
        [key] => Ok((*key).to_owned()),
        [] => bail!("pin {target:?} not found"),
        _ => bail!("multiple pins match {target:?}; specify the 64-char pin key"),
    }
}

async fn pin(api: &Api, command: PinCommand) -> Result<Value> {
    match command {
        PinCommand::List => api.request(Method::GET, "pins", None).await,
        PinCommand::Release { target } => {
            let key = resolve_pin_key(api, &target).await?;
            api.request(Method::DELETE, &format!("pins/{}", component(&key)?), None)
                .await
        }
        PinCommand::Transfer { target, repo } => {
            let key = resolve_pin_key(api, &target).await?;
            api.request(
                Method::POST,
                &format!("pins/{}/transfer", component(&key)?),
                Some(json!({"repo": repo})),
            )
            .await
        }
    }
}

async fn token_cmd(api: &Api, command: TokenCommand) -> Result<Value> {
    match command {
        TokenCommand::List => api.request(Method::GET, "tokens", None).await,
        TokenCommand::Create {
            sub,
            name,
            validity,
            read,
            trigger,
            control,
            register,
            exec,
            allow_exec,
            admin,
            server_admin,
            alg,
        } => {
            let mut body = Map::new();
            body.insert("subject".into(), json!(sub));
            if let Some(n) = name {
                body.insert("name".into(), json!(n));
            }
            body.insert("validity_secs".into(), json!(validity.as_secs()));
            if server_admin {
                body.insert("admin".into(), json!(true));
            }
            if !read.is_empty() {
                body.insert("read".into(), json!(read));
            }
            if !trigger.is_empty() {
                body.insert("trigger".into(), json!(trigger));
            }
            if !control.is_empty() {
                body.insert("control".into(), json!(control));
            }
            if !register.is_empty() {
                body.insert("register".into(), json!(register));
            }
            if !exec.is_empty() {
                body.insert("exec".into(), json!(exec));
            }
            if allow_exec {
                body.insert("allow_exec".into(), json!(true));
            }
            if !admin.is_empty() {
                body.insert("repo_admin".into(), json!(admin));
            }
            if let Some(a) = alg {
                body.insert("alg".into(), json!(a));
            }
            api.request(Method::POST, "tokens", Some(Value::Object(body)))
                .await
        }
        TokenCommand::Revoke { jti } => {
            api.request(
                Method::DELETE,
                &format!("tokens/{}", component(&jti)?),
                None,
            )
            .await
        }
    }
}

async fn webhook_cmd(api: &Api, command: WebhookCommand) -> Result<Value> {
    match command {
        WebhookCommand::List { repo } => {
            let query: Vec<(&str, &str)> = repo
                .as_deref()
                .map(|r| vec![("repo", r)])
                .unwrap_or_default();
            api.query(Method::GET, "webhooks", &query, None).await
        }
        WebhookCommand::Add {
            url,
            repo,
            format,
            events,
            secret,
            disabled,
        } => {
            let mut body = Map::new();
            body.insert("url".into(), json!(url));
            body.insert("format".into(), json!(format));
            body.insert("events".into(), json!(events));
            body.insert("enabled".into(), json!(!disabled));
            if let Some(r) = repo {
                body.insert("repo".into(), json!(r));
            }
            if let Some(s) = secret {
                body.insert("secret".into(), json!(s));
            }
            api.request(Method::POST, "webhooks", Some(Value::Object(body)))
                .await
        }
        WebhookCommand::Edit {
            id,
            url,
            format,
            events,
            secret,
            clear_secret,
            enabled,
        } => {
            let mut body = Map::new();
            if let Some(v) = url {
                body.insert("url".into(), json!(v));
            }
            if let Some(v) = format {
                body.insert("format".into(), json!(v));
            }
            if !events.is_empty() {
                body.insert("events".into(), json!(events));
            }
            if clear_secret {
                body.insert("secret".into(), Value::Null);
            } else if let Some(v) = secret {
                body.insert("secret".into(), json!(v));
            }
            if let Some(v) = enabled {
                body.insert("enabled".into(), json!(v));
            }
            ensure!(!body.is_empty(), "supply at least one field to edit");
            api.request(
                Method::PATCH,
                &format!("webhooks/{}", component(&id)?),
                Some(Value::Object(body)),
            )
            .await
        }
        WebhookCommand::Rm { id } => {
            api.request(
                Method::DELETE,
                &format!("webhooks/{}", component(&id)?),
                None,
            )
            .await
        }
        WebhookCommand::Deliveries { id, limit, offset } => {
            let mut q: Vec<(String, String)> = Vec::new();
            if let Some(l) = limit {
                q.push(("limit".into(), l.to_string()));
            }
            if let Some(o) = offset {
                q.push(("offset".into(), o.to_string()));
            }
            let refs: Vec<(&str, &str)> = q.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            api.query(
                Method::GET,
                &format!("webhooks/{}/deliveries", component(&id)?),
                &refs,
                None,
            )
            .await
        }
        WebhookCommand::Replay { id, delivery_id } => {
            api.request(
                Method::POST,
                &format!(
                    "webhooks/{}/deliveries/{}/replay",
                    component(&id)?,
                    component(&delivery_id)?
                ),
                None,
            )
            .await
        }
        WebhookCommand::Test { id } => {
            api.request(
                Method::POST,
                &format!("webhooks/{}/test", component(&id)?),
                None,
            )
            .await
        }
    }
}
