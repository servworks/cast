pub mod cli;
pub mod config;
pub mod exec;
pub mod http;
pub mod logs;
pub mod runs;
pub mod step;

use std::{collections::BTreeMap, io::Write, process::ExitCode};

use anyhow::{Context, Result, bail, ensure};
use cli::{
    ArtifactCommand, AuthCommand, BuilderCommand, BuilderProbeCommand, BuilderSystemCommand, Cli,
    Command, ConfigCommand, CredCommand, ExecArgs, JobCommand, PinCommand, PublishCommand,
    PublishQueueCommand, RepoCommand, RepoScheduleCommand, RunCommand, SecretCommand,
    SshKeyCommand, SystemCommand, TokenCommand, WebhookCommand,
};
use config::{APP, SSH_NAMESPACE};
use http::{Api, component, repo_path};
use oath::cli::{
    AuthLoginArgs, GlobalArgs, OutputFormat, Table, emit_output, exit_code_for_error, print_kv,
    print_whoami_human, run_standard_login, run_standard_logout, run_standard_migrate_secrets,
    run_standard_profile, run_standard_status,
};
use reqwest::Method;
use serde_json::{Map, Value, json};

use crate::server::{
    core::api::AddRepo,
    token::{Access, Permissions},
};

pub async fn run(cli: Cli) -> ExitCode {
    let result = tokio::select! {
        result = execute(cli) => result,
        signal = tokio::signal::ctrl_c() => signal.context("handling interrupt").map(|()| 130),
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::from(exit_code_for_error(&error) as u8)
        }
    }
}

async fn execute(cli: Cli) -> Result<u8> {
    let g = &cli.global;
    match cli.command {
        Command::Exec(args)
        | Command::Run {
            command: RunCommand::Exec(args),
        } => run_exec(g, args).await,
        Command::Login(args) => {
            run_login(g, &args).await?;
            Ok(0)
        }
        Command::Logout(args) => {
            run_standard_logout(APP, g, &args).await?;
            Ok(0)
        }
        Command::Whoami => {
            let api = Api::from_global(g).await?;
            let val = api.request(Method::GET, "auth/whoami", None).await?;
            emit_output(g, &val, |fmt| print_whoami_human(&val, fmt))?;
            Ok(0)
        }
        Command::Auth { command } => run_auth(g, command).await,
        Command::Repo { command } => {
            let api = Api::from_global(g).await?;
            repo(&api, g, command).await
        }
        Command::Run { command } => {
            let api = Api::from_global(g).await?;
            runs::execute(&api, g, command).await
        }
        Command::Builder { command } => {
            let api = Api::from_global(g).await?;
            builder(&api, g, command).await
        }
        Command::Publish { command } => {
            let api = Api::from_global(g).await?;
            publish(&api, g, command).await
        }
        Command::Config { command } => {
            let api = Api::from_global(g).await?;
            config_cmd(&api, g, command).await
        }
        Command::System { command } => {
            let api = Api::from_global(g).await?;
            system_cmd(&api, g, command).await
        }
        Command::Serve(_) | Command::Admin { .. } | Command::Forge | Command::Step(_) => {
            unreachable!("handled in main")
        }
    }
}

async fn run_exec(global: &GlobalArgs, args: ExecArgs) -> Result<u8> {
    let use_remote = if args.local {
        false
    } else {
        args.remote
            || args.builder.is_some()
            || std::env::var("CAST_REMOTE")
                .ok()
                .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes"))
    };
    let api = if use_remote && !args.list {
        Some(Api::from_global(global).await?)
    } else {
        None
    };
    exec::exec(
        exec::Options {
            targets: args.targets,
            list: args.list,
            json: global.is_json(),
            remote: use_remote,
            repo: args.repo,
            system: args.system,
            builder: args.builder,
            labels: args.labels,
            shell: args.shell,
            packages: args.packages,
            cache: args.cache,
            cache_key: args.cache_key,
            artifacts: args.artifacts,
            sh: args.sh,
            no_network: args.no_network,
            timeout: args.timeout,
            memory: args.memory,
            cpus: args.cpus,
            extract: args.extract,
            out: args.out,
            out_link: args.out_link,
            no_cache: args.no_cache,
            watch: args.watch,
            event: args.event,
            tag: args.tag,
            inputs: args.inputs,
            secrets: args.secrets,
            only: args.only,
            sandbox: !args.no_sandbox,
            command: args.command,
        },
        api,
    )
    .await
}

async fn run_login(global: &GlobalArgs, args: &AuthLoginArgs) -> Result<()> {
    if let Some(ref name) = args.name {
        ensure!(!name.is_empty(), "server name cannot be empty");
    }
    if let Some(ref raw_url) = args.url {
        let mut parsed = url::Url::parse(raw_url).context("parsing server URL")?;
        config::validate_url(&mut parsed)?;
        config::ensure_transport(&parsed, args.insecure_http)?;
    }
    if let Some(ref raw_issuer) = args.issuer {
        let mut parsed = url::Url::parse(raw_issuer).context("parsing --issuer URL")?;
        config::validate_url(&mut parsed)?;
        config::ensure_transport(&parsed, args.insecure_http)?;
    }
    if let Some(ref tok) = args.token
        && tok != "-"
    {
        config::validate_token(tok)?;
    }
    run_standard_login(APP, global, args, SSH_NAMESPACE, false).await
}

async fn run_auth(global: &GlobalArgs, command: AuthCommand) -> Result<u8> {
    match command {
        AuthCommand::Login(args) => {
            run_login(global, &args).await?;
            Ok(0)
        }
        AuthCommand::Logout(args) => {
            run_standard_logout(APP, global, &args).await?;
            Ok(0)
        }
        AuthCommand::Whoami => {
            let api = Api::from_global(global).await?;
            let val = api.request(Method::GET, "auth/whoami", None).await?;
            emit_output(global, &val, |fmt| print_whoami_human(&val, fmt))?;
            Ok(0)
        }
        AuthCommand::Status => {
            run_standard_status(APP, global, "cast").await?;
            Ok(0)
        }
        AuthCommand::Profile { command } => {
            run_standard_profile(APP, global, &command)?;
            Ok(0)
        }
        AuthCommand::SshKey { command } => {
            let api = Api::from_global(global).await?;
            ssh_key(&api, global, command).await?;
            Ok(0)
        }
        AuthCommand::Token { command } => {
            let api = Api::from_global(global).await?;
            token_cmd(&api, global, command).await?;
            Ok(0)
        }
        AuthCommand::MigrateSecrets => {
            run_standard_migrate_secrets(APP, global)?;
            Ok(0)
        }
    }
}

fn parse_repo_scope_spec(spec: &str) -> Result<(String, Permissions)> {
    let (pattern, perms_str) = match spec.split_once(':') {
        Some((pat, perms)) => (pat.trim(), perms.trim()),
        None => (spec.trim(), "read"),
    };
    ensure!(!pattern.is_empty(), "repository pattern cannot be empty");
    let mut perms = Permissions::default();
    for item in perms_str
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match item {
            "read" => perms.read = true,
            "trigger" => perms.trigger = true,
            "control" => perms.control = true,
            "register" => perms.register = true,
            "exec" => perms.exec = true,
            "admin" => perms.admin = true,
            other => bail!(
                "unknown permission {other:?} in --repo {spec:?}; expected read,trigger,control,register,exec,admin"
            ),
        }
    }
    Ok((pattern.to_owned(), perms))
}

async fn ssh_key(api: &Api, global: &GlobalArgs, command: SshKeyCommand) -> Result<()> {
    match command {
        SshKeyCommand::Add {
            name,
            pubkey,
            admin,
            claims_json,
            repos,
            allow_exec,
            ttl,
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
            if claims_json.is_some() || !repos.is_empty() || allow_exec {
                let mut access: Access = match claims_json {
                    Some(raw_json) => serde_json::from_str(&raw_json)
                        .context("--claims-json must be valid CastAccess JSON")?,
                    None => Access::default(),
                };
                if allow_exec {
                    access.exec = true;
                }
                for spec in repos {
                    let (pat, perms) = parse_repo_scope_spec(&spec)?;
                    access.repos.entry(pat).or_default().merge_or(&perms);
                }
                body.insert("permissions".into(), serde_json::to_value(access)?);
            }
            if let Some(d) = ttl {
                body.insert("ttl_secs".into(), json!(d.as_secs()));
            }
            let val = api
                .request(Method::POST, "auth/ssh-keys", Some(Value::Object(body)))
                .await?;
            emit_output(global, &val, |fmt| {
                print_kv(
                    &[
                        ("ID", val["id"].as_str().unwrap_or("-").to_owned()),
                        ("Name", val["name"].as_str().unwrap_or("-").to_owned()),
                        ("Subject", val["subject"].as_str().unwrap_or("-").to_owned()),
                        (
                            "Fingerprint",
                            val["fingerprint"].as_str().unwrap_or("-").to_owned(),
                        ),
                    ],
                    fmt,
                );
            })
        }
        SshKeyCommand::Ls { subject } => {
            let query: Vec<(&str, &str)> = subject
                .as_deref()
                .map(|s| vec![("subject", s)])
                .unwrap_or_default();
            let val = api
                .query(Method::GET, "auth/ssh-keys", &query, None)
                .await?;
            emit_output(global, &val, |fmt| {
                let mut t = Table::new(&["ID", "SUBJECT", "NAME", "ADMIN", "FINGERPRINT"]);
                if let Some(arr) = val.get("ssh_keys").and_then(Value::as_array) {
                    for k in arr {
                        t.row([
                            k["id"].as_str().unwrap_or("-"),
                            k["subject"].as_str().unwrap_or("-"),
                            k["name"].as_str().unwrap_or("-"),
                            if k["admin"] == true { "true" } else { "false" },
                            k["fingerprint"].as_str().unwrap_or("-"),
                        ]);
                    }
                }
                t.print(fmt);
            })
        }
        SshKeyCommand::Rm { id } => {
            let _ = api
                .request(
                    Method::DELETE,
                    &format!("auth/ssh-keys/{}", component(&id)?),
                    None,
                )
                .await?;
            let val = json!({ "id": id, "revoked": true });
            emit_output(global, &val, |fmt| {
                print_kv(&[("Removed SSH key", id.clone())], fmt);
            })
        }
    }
}

async fn token_cmd(api: &Api, global: &GlobalArgs, command: TokenCommand) -> Result<()> {
    match command {
        TokenCommand::Ls => {
            let val = api.request(Method::GET, "tokens", None).await?;
            emit_output(global, &val, |fmt| {
                let mut t = Table::new(&["JTI", "SUBJECT", "NAME", "EXPIRES", "REVOKED"]);
                if let Some(arr) = val.get("tokens").and_then(Value::as_array) {
                    for tok in arr {
                        let exp = tok["expires_at"].to_string();
                        t.row([
                            tok["jti"].as_str().unwrap_or("-"),
                            tok["subject"].as_str().unwrap_or("-"),
                            tok["name"].as_str().unwrap_or("-"),
                            exp.as_str(),
                            if tok["revoked"] == true {
                                "true"
                            } else {
                                "false"
                            },
                        ]);
                    }
                }
                t.print(fmt);
            })
        }
        TokenCommand::Show { jti } => {
            let val = api
                .request(Method::GET, &format!("tokens/{}", component(&jti)?), None)
                .await?;
            emit_output(global, &val, |fmt| {
                print_kv(
                    &[
                        ("JTI", val["jti"].as_str().unwrap_or("-").to_owned()),
                        ("Subject", val["subject"].as_str().unwrap_or("-").to_owned()),
                        ("Name", val["name"].as_str().unwrap_or("-").to_owned()),
                        ("Expires", val["expires_at"].to_string()),
                        ("Revoked", val["revoked"].to_string()),
                        (
                            "Issued by",
                            val["issued_by"].as_str().unwrap_or("-").to_owned(),
                        ),
                    ],
                    fmt,
                );
            })
        }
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
            let val = api
                .request(Method::POST, "tokens", Some(Value::Object(body)))
                .await?;
            emit_output(global, &val, |fmt| {
                print_kv(
                    &[
                        ("JTI", val["jti"].as_str().unwrap_or("-").to_owned()),
                        ("Subject", val["subject"].as_str().unwrap_or("-").to_owned()),
                        ("Alg", val["alg"].as_str().unwrap_or("-").to_owned()),
                        ("Expires", val["expires_at"].to_string()),
                        ("Token", val["token"].as_str().unwrap_or("-").to_owned()),
                    ],
                    fmt,
                );
            })
        }
        TokenCommand::Rotate {
            jti,
            validity,
            alg,
            admin,
        } => {
            let mut body = Map::new();
            if let Some(v) = validity {
                body.insert("validity_secs".into(), json!(v.as_secs()));
            }
            if let Some(a) = alg {
                body.insert("alg".into(), json!(a));
            }
            if let Some(a) = admin {
                body.insert("admin".into(), json!(a));
            }
            let payload = (!body.is_empty()).then_some(Value::Object(body));
            let val = api
                .request(
                    Method::POST,
                    &format!("tokens/{}/rotate", component(&jti)?),
                    payload,
                )
                .await?;
            emit_output(global, &val, |fmt| {
                print_kv(
                    &[
                        ("New JTI", val["jti"].as_str().unwrap_or("-").to_owned()),
                        (
                            "Replaced",
                            val["replaced_jti"].as_str().unwrap_or("-").to_owned(),
                        ),
                        ("Subject", val["subject"].as_str().unwrap_or("-").to_owned()),
                        ("Expires", val["expires_at"].to_string()),
                        ("Token", val["token"].as_str().unwrap_or("-").to_owned()),
                    ],
                    fmt,
                );
            })
        }
        TokenCommand::Revoke { jti } => {
            let val = api
                .request(
                    Method::DELETE,
                    &format!("tokens/{}", component(&jti)?),
                    None,
                )
                .await?;
            emit_output(global, &val, |fmt| {
                print_kv(&[("Revoked JTI", jti.clone())], fmt);
            })
        }
    }
}

pub(crate) async fn job(api: &Api, global: &GlobalArgs, command: JobCommand) -> Result<u8> {
    match command {
        JobCommand::Show { id } => {
            let val = api
                .request(Method::GET, &format!("jobs/{}", component(&id)?), None)
                .await?;
            emit_output(global, &val, |fmt| {
                print_kv(
                    &[
                        ("Job", val["id"].as_str().unwrap_or("-").to_owned()),
                        ("Run", val["run_id"].as_str().unwrap_or("-").to_owned()),
                        ("Attr", val["attr"].as_str().unwrap_or("-").to_owned()),
                        ("System", val["system"].as_str().unwrap_or("-").to_owned()),
                        ("Status", val["status"].as_str().unwrap_or("-").to_owned()),
                        ("Builder", val["builder"].as_str().unwrap_or("-").to_owned()),
                    ],
                    fmt,
                );
            })?;
            Ok(0)
        }
        JobCommand::Cancel { id } => {
            let val = api
                .request(
                    Method::POST,
                    &format!("jobs/{}/cancel", component(&id)?),
                    None,
                )
                .await?;
            emit_output(global, &val, |fmt| {
                print_kv(
                    &[
                        ("Job", id.clone()),
                        ("Status", val["status"].as_str().unwrap_or("-").to_owned()),
                    ],
                    fmt,
                );
            })?;
            Ok(0)
        }
        JobCommand::Nar {
            id,
            archive_format,
            output,
            output_name,
        } => {
            let mut q = vec![("format", archive_format.as_str())];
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
            Ok(0)
        }
        JobCommand::Provenance { id } => {
            let val = api
                .request(
                    Method::GET,
                    &format!("jobs/{}/provenance", component(&id)?),
                    None,
                )
                .await?;
            emit_output(global, &val, |fmt| runs::print_provenance_table(&val, fmt))?;
            Ok(0)
        }
        JobCommand::Restart { id } => {
            let val = api
                .request(
                    Method::POST,
                    &format!("jobs/{}/restart", component(&id)?),
                    None,
                )
                .await?;
            emit_output(global, &val, |fmt| {
                print_kv(
                    &[
                        ("Job", id.clone()),
                        ("Run", val["run_id"].as_str().unwrap_or("-").to_owned()),
                        ("Status", val["status"].as_str().unwrap_or("-").to_owned()),
                    ],
                    fmt,
                );
            })?;
            Ok(0)
        }
        JobCommand::Attempts { id } => {
            let val = api
                .request(
                    Method::GET,
                    &format!("jobs/{}/attempts", component(&id)?),
                    None,
                )
                .await?;
            emit_output(global, &val, |fmt| {
                let mut t = Table::new(&["ID", "ORDINAL", "MODE", "STATUS", "COMPLETE"]);
                if let Some(arr) = val.as_array() {
                    for a in arr {
                        let ord = a["ordinal"].to_string();
                        t.row([
                            a["id"].as_str().unwrap_or("-"),
                            ord.as_str(),
                            a["mode"].as_str().unwrap_or("-"),
                            a["status"].as_str().unwrap_or("-"),
                            if a["observations_complete"] == true {
                                "true"
                            } else {
                                "false"
                            },
                        ]);
                    }
                }
                t.print(fmt);
            })?;
            Ok(0)
        }
        JobCommand::Observations {
            attempt,
            after,
            limit,
        } => {
            let val = api
                .request(
                    Method::GET,
                    &format!(
                        "attempts/{}/observations?after={after}&limit={limit}",
                        component(&attempt)?
                    ),
                    None,
                )
                .await?;
            emit_output(global, &val, |fmt| {
                let mut t = Table::new(&["SEQ", "KIND", "AUTHORIZED", "ENDPOINT"]);
                if let Some(arr) = val.get("records").and_then(Value::as_array) {
                    for o in arr {
                        let seq = o["sequence"].to_string();
                        t.row([
                            seq.as_str(),
                            o["kind"].as_str().unwrap_or("-"),
                            if o["authorized"] == true {
                                "true"
                            } else {
                                "false"
                            },
                            o["endpoint"].as_str().unwrap_or("-"),
                        ]);
                    }
                }
                t.print(fmt);
            })?;
            Ok(0)
        }
        JobCommand::Log {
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
                api,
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
            Ok(0)
        }
        JobCommand::Artifact { command } => match command {
            ArtifactCommand::Ls { job } => {
                let val = api
                    .request(
                        Method::GET,
                        &format!("jobs/{}/artifacts", component(&job)?),
                        None,
                    )
                    .await?;
                emit_output(global, &val, |fmt| {
                    let mut t = Table::new(&["NAME", "SIZE", "FILES"]);
                    if let Some(arr) = val.as_array() {
                        for a in arr {
                            let sz = a["size"].to_string();
                            let fl = a["files"].to_string();
                            t.row([a["name"].as_str().unwrap_or("-"), sz.as_str(), fl.as_str()]);
                        }
                    }
                    t.print(fmt);
                })?;
                Ok(0)
            }
            ArtifactCommand::Get { job, name, output } => {
                let path = format!("jobs/{}/artifacts/{}", component(&job)?, component(&name)?);
                let mut response = api.response(Method::GET, &path, &[], None, true).await?;
                let mut sink: Box<dyn Write> = match &output {
                    Some(path) => Box::new(std::fs::File::create(path)?),
                    None => Box::new(std::io::stdout().lock()),
                };
                while let Some(chunk) = response.chunk().await? {
                    sink.write_all(&chunk)?;
                }
                sink.flush()?;
                Ok(0)
            }
        },
    }
}

async fn repo(api: &Api, global: &GlobalArgs, command: RepoCommand) -> Result<u8> {
    match command {
        RepoCommand::Ls => {
            let val = api.request(Method::GET, "repos", None).await?;
            emit_output(global, &val, |fmt| {
                let mut t = Table::new(&["REPO", "BRANCH", "ENABLED", "PRIVATE", "URL"]);
                if let Some(arr) = val.as_array() {
                    for r in arr {
                        let full = format!(
                            "{}/{}",
                            r["owner"].as_str().unwrap_or(""),
                            r["name"].as_str().unwrap_or("")
                        );
                        t.row([
                            full.as_str(),
                            r["default_branch"].as_str().unwrap_or("-"),
                            if r["enabled"] == true { "yes" } else { "no" },
                            if r["private"] == true { "yes" } else { "no" },
                            r["url"].as_str().unwrap_or("-"),
                        ]);
                    }
                }
                t.print(fmt);
            })?;
        }
        RepoCommand::Show { repo } => {
            let val = api.request(Method::GET, &repo_path(&repo)?, None).await?;
            emit_output(global, &val, |fmt| print_repo_kv(&val, fmt))?;
        }
        RepoCommand::Add {
            repo_url: url,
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
            let val = api
                .request(Method::POST, "repos", Some(serde_json::to_value(input)?))
                .await?;
            emit_output(global, &val, |fmt| print_repo_kv(&val, fmt))?;
        }
        RepoCommand::Edit {
            repo,
            repo_url,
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
            if let Some(v) = repo_url {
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
            let val = api
                .request(Method::PATCH, &repo_path(&repo)?, Some(Value::Object(body)))
                .await?;
            emit_output(global, &val, |fmt| print_repo_kv(&val, fmt))?;
        }
        RepoCommand::Rm { repo } => {
            let _ = api
                .request(Method::DELETE, &repo_path(&repo)?, None)
                .await?;
            let val = json!({ "repo": repo, "deleted": true });
            emit_output(global, &val, |fmt| {
                print_kv(&[("Removed repo", repo.clone())], fmt);
            })?;
        }
        RepoCommand::Enable { repo } => {
            let val = api
                .request(
                    Method::PATCH,
                    &repo_path(&repo)?,
                    Some(json!({"enabled": true})),
                )
                .await?;
            emit_output(global, &val, |fmt| print_repo_kv(&val, fmt))?;
        }
        RepoCommand::Disable { repo } => {
            let val = api
                .request(
                    Method::PATCH,
                    &repo_path(&repo)?,
                    Some(json!({"enabled": false})),
                )
                .await?;
            emit_output(global, &val, |fmt| print_repo_kv(&val, fmt))?;
        }
        RepoCommand::Refs {
            repo,
            kind,
            query: needle,
            limit,
            offset,
        } => {
            let path = format!("{}/refs", repo_path(&repo)?);
            let mut query: Vec<(String, String)> = Vec::new();
            if let Some(k) = kind {
                query.push(("kind".into(), k));
            }
            if let Some(q) = needle {
                query.push(("q".into(), q));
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
            let val = api.query(Method::GET, &path, &refs, None).await?;
            emit_output(global, &val, |fmt| {
                let mut t = Table::new(&["KIND", "NAME", "COMMIT", "STATUS"]);
                if let Some(arr) = val.get("items").and_then(Value::as_array) {
                    for r in arr {
                        let oid = r["commit_oid"].as_str().unwrap_or("-");
                        t.row([
                            r["kind"].as_str().unwrap_or("-"),
                            r["name"].as_str().unwrap_or("-"),
                            &oid[..oid.len().min(10)],
                            r["latest_run_status"].as_str().unwrap_or("-"),
                        ]);
                    }
                }
                t.print(fmt);
            })?;
        }
        RepoCommand::FlakeInputs { repo, reference } => {
            let path = format!("{}/flake-inputs", repo_path(&repo)?);
            let query: Vec<(&str, &str)> = reference
                .as_deref()
                .map(|r| vec![("ref", r)])
                .unwrap_or_default();
            let val = api.query(Method::GET, &path, &query, None).await?;
            emit_output(global, &val, |fmt| runs::print_flake_inputs(&val, fmt))?;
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
            let val = api.query(Method::GET, &path, &query, None).await?;
            emit_output(global, &val, |fmt| {
                let mut t = Table::new(&["ATTR", "SYSTEM", "STATUS", "OUT_PATH"]);
                if let Some(arr) = val.get("items").and_then(Value::as_array) {
                    for item in arr {
                        t.row([
                            item["attr"].as_str().unwrap_or("-"),
                            item["system"].as_str().unwrap_or("-"),
                            item["last_status"].as_str().unwrap_or("-"),
                            item["out_path"].as_str().unwrap_or("-"),
                        ]);
                    }
                }
                t.print(fmt);
            })?;
        }
        RepoCommand::Caches {
            repo,
            clear,
            caches,
        } => {
            let path = format!("{}/caches", repo_path(&repo)?);
            let val = if clear || (caches.len() == 1 && caches[0] == "clear") {
                api.request(Method::DELETE, &path, None).await?
            } else if caches.is_empty() {
                api.request(Method::GET, &path, None).await?
            } else {
                api.request(Method::PUT, &path, Some(json!({"caches": caches})))
                    .await?
            };
            emit_output(global, &val, |fmt| {
                let list = val
                    .get("caches")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_else(|| "-".into());
                print_kv(
                    &[
                        ("Repo", repo.clone()),
                        ("Default", val["default"].to_string()),
                        ("Caches", list),
                    ],
                    fmt,
                );
            })?;
        }
        RepoCommand::Settings { repo, set } => {
            let path = format!("{}/settings", repo_path(&repo)?);
            let val = match set {
                None => api.request(Method::GET, &path, None).await?,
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
                    api.request(Method::PUT, &path, Some(body)).await?
                }
            };
            emit_output(global, &val, |_| {
                if let Ok(pretty) = serde_json::to_string_pretty(&val) {
                    println!("{pretty}");
                }
            })?;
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
            let val = api
                .request(Method::POST, &path, Some(Value::Object(body)))
                .await?;
            emit_output(global, &val, |fmt| {
                print_kv(
                    &[
                        ("Run", val["run_id"].as_str().unwrap_or("-").to_owned()),
                        ("Status", val["status"].as_str().unwrap_or("-").to_owned()),
                    ],
                    fmt,
                );
            })?;
        }
        RepoCommand::Dispatch { repo, inputs } => {
            let path = format!("{}/dispatch", repo_path(&repo)?);
            let inputs: BTreeMap<_, _> = inputs.into_iter().collect();
            let val = api
                .request(Method::POST, &path, Some(json!({"inputs": inputs})))
                .await?;
            emit_output(global, &val, |fmt| {
                print_kv(
                    &[
                        ("Run", val["run_id"].as_str().unwrap_or("-").to_owned()),
                        ("Status", val["status"].as_str().unwrap_or("-").to_owned()),
                    ],
                    fmt,
                );
            })?;
        }
        RepoCommand::Schedule { command } => match command {
            RepoScheduleCommand::Ls { repo, all } => {
                let val = match repo {
                    Some(r) if !all => {
                        api.request(Method::GET, &format!("{}/schedules", repo_path(&r)?), None)
                            .await?
                    }
                    _ => api.request(Method::GET, "schedules", None).await?,
                };
                emit_output(global, &val, |fmt| {
                    let mut t = Table::new(&["REPO", "NAME", "CRON", "PAUSED", "LAST_STATUS"]);
                    if let Some(arr) = val.get("items").and_then(Value::as_array) {
                        for s in arr {
                            t.row([
                                s["repo"].as_str().unwrap_or("-"),
                                s["name"].as_str().unwrap_or("-"),
                                s["cron"].as_str().unwrap_or("-"),
                                if s["paused"] == true { "yes" } else { "no" },
                                s["last_run_status"].as_str().unwrap_or("-"),
                            ]);
                        }
                    }
                    t.print(fmt);
                })?;
            }
            RepoScheduleCommand::Pause { repo, name } => {
                let val = api
                    .request(
                        Method::POST,
                        &format!(
                            "{}/schedules/{}/pause",
                            repo_path(&repo)?,
                            component(&name)?
                        ),
                        None,
                    )
                    .await?;
                emit_output(global, &val, |fmt| {
                    print_kv(&[("Repo", repo.clone()), ("Paused", name.clone())], fmt);
                })?;
            }
            RepoScheduleCommand::Resume { repo, name } => {
                let val = api
                    .request(
                        Method::POST,
                        &format!(
                            "{}/schedules/{}/resume",
                            repo_path(&repo)?,
                            component(&name)?
                        ),
                        None,
                    )
                    .await?;
                emit_output(global, &val, |fmt| {
                    print_kv(&[("Repo", repo.clone()), ("Resumed", name.clone())], fmt);
                })?;
            }
            RepoScheduleCommand::Fire { repo, name } => {
                let val = api
                    .request(
                        Method::POST,
                        &format!("{}/schedules/{}/fire", repo_path(&repo)?, component(&name)?),
                        None,
                    )
                    .await?;
                emit_output(global, &val, |fmt| {
                    print_kv(
                        &[
                            ("Repo", repo.clone()),
                            ("Schedule", name.clone()),
                            ("Run", val["run_id"].as_str().unwrap_or("-").to_owned()),
                        ],
                        fmt,
                    );
                })?;
            }
        },
    }
    Ok(0)
}

fn print_repo_kv(val: &Value, fmt: OutputFormat) {
    let full = format!(
        "{}/{}",
        val["owner"].as_str().unwrap_or(""),
        val["name"].as_str().unwrap_or("")
    );
    print_kv(
        &[
            ("Repo", full),
            ("URL", val["url"].as_str().unwrap_or("-").to_owned()),
            (
                "Branch",
                val["default_branch"].as_str().unwrap_or("-").to_owned(),
            ),
            ("Enabled", val["enabled"].to_string()),
            ("Private", val["private"].to_string()),
            ("Poll interval", val["poll_interval"].to_string()),
        ],
        fmt,
    );
}

async fn builder(api: &Api, global: &GlobalArgs, command: BuilderCommand) -> Result<u8> {
    match command {
        BuilderCommand::Ls => {
            let val = api.request(Method::GET, "builders", None).await?;
            emit_output(global, &val, |fmt| {
                let mut t = Table::new(&["NAME", "ADDRESS", "JOBS", "ENABLED", "DRAINING"]);
                if let Some(arr) = val.as_array() {
                    for b in arr {
                        let jobs = b["jobs"].to_string();
                        t.row([
                            b["name"].as_str().unwrap_or("-"),
                            b["address"].as_str().unwrap_or("-"),
                            jobs.as_str(),
                            if b["enabled"] == true { "yes" } else { "no" },
                            if b["draining"] == true { "yes" } else { "no" },
                        ]);
                    }
                }
                t.print(fmt);
            })?;
            Ok(0)
        }
        BuilderCommand::Show { name, include } => {
            let path = format!("builders/{}", component(&name)?);
            let query: Vec<(&str, &str)> = include
                .as_deref()
                .map(|i| vec![("include", i)])
                .unwrap_or_default();
            let val = api.query(Method::GET, &path, &query, None).await?;
            emit_output(global, &val, |fmt| print_builder_kv(&val, fmt))?;
            Ok(0)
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
            let val = api
                .request(Method::POST, "builders", Some(serde_json::to_value(input)?))
                .await?;
            emit_output(global, &val, |fmt| print_builder_kv(&val, fmt))?;
            Ok(0)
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
            let val = api
                .request(
                    Method::PATCH,
                    &format!("builders/{}", component(&name)?),
                    Some(Value::Object(body)),
                )
                .await?;
            emit_output(global, &val, |fmt| print_builder_kv(&val, fmt))?;
            Ok(0)
        }
        BuilderCommand::Rm { name } => {
            let _ = api
                .request(
                    Method::DELETE,
                    &format!("builders/{}", component(&name)?),
                    None,
                )
                .await?;
            let val = json!({ "name": name, "deleted": true });
            emit_output(global, &val, |fmt| {
                print_kv(&[("Removed builder", name.clone())], fmt);
            })?;
            Ok(0)
        }
        BuilderCommand::Drain { name } => {
            let val = api
                .request(
                    Method::POST,
                    &format!("builders/{}/drain", component(&name)?),
                    None,
                )
                .await?;
            emit_output(global, &val, |fmt| print_builder_kv(&val, fmt))?;
            Ok(0)
        }
        BuilderCommand::Undrain { name } => {
            let val = api
                .request(
                    Method::POST,
                    &format!("builders/{}/undrain", component(&name)?),
                    None,
                )
                .await?;
            emit_output(global, &val, |fmt| print_builder_kv(&val, fmt))?;
            Ok(0)
        }
        BuilderCommand::Check { name } => {
            let val = api
                .request(
                    Method::POST,
                    &format!("builders/{}/check", component(&name)?),
                    None,
                )
                .await?;
            let reachable = val["reachable"]
                .as_bool()
                .context("missing builder check result")?;
            emit_output(global, &val, |fmt| {
                print_kv(
                    &[
                        ("Builder", name.clone()),
                        ("Reachable", reachable.to_string()),
                        ("Error", val["error"].as_str().unwrap_or("-").to_owned()),
                    ],
                    fmt,
                );
            })?;
            Ok(if reachable { 0 } else { 1 })
        }
        BuilderCommand::Inspect { name } => {
            let val = api
                .request(
                    Method::POST,
                    &format!("builders/{}/inspect", component(&name)?),
                    None,
                )
                .await?;
            let status = val["inspection_status"]
                .as_str()
                .context("missing inspection result")?;
            ensure!(
                matches!(status, "available" | "unavailable"),
                "invalid inspection result"
            );
            emit_output(global, &val, |fmt| {
                print_kv(
                    &[
                        ("Builder", name.clone()),
                        ("Status", status.to_owned()),
                        ("Error", val["error"].as_str().unwrap_or("-").to_owned()),
                    ],
                    fmt,
                );
            })?;
            Ok(u8::from(status != "available"))
        }
        BuilderCommand::Probe { command } => match command {
            BuilderProbeCommand::Jobs { name } => {
                let val = api
                    .request(
                        Method::POST,
                        &format!("builders/{}/job-probe", component(&name)?),
                        None,
                    )
                    .await?;
                emit_output(global, &val, |fmt| {
                    print_kv(
                        &[("Builder", name.clone()), ("Result", val.to_string())],
                        fmt,
                    );
                })?;
                Ok(0)
            }
            BuilderProbeCommand::Cancel { name, system } => {
                let val = api
                    .request(
                        Method::POST,
                        &format!(
                            "builders/{}/probe/{}/cancel",
                            component(&name)?,
                            component(&system)?
                        ),
                        None,
                    )
                    .await?;
                emit_output(global, &val, |fmt| {
                    print_kv(
                        &[
                            ("Builder", name.clone()),
                            ("Cancelled system", system.clone()),
                        ],
                        fmt,
                    );
                })?;
                Ok(0)
            }
            BuilderProbeCommand::Run {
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
                let val = api
                    .request(
                        Method::POST,
                        &format!("builders/{}/probe", component(&name)?),
                        Some(serde_json::to_value(request)?),
                    )
                    .await?;
                if no_wait {
                    emit_output(global, &val, |fmt| {
                        print_kv(
                            &[
                                ("Builder", name.clone()),
                                ("System", system.clone()),
                                ("Status", val["status"].as_str().unwrap_or("-").to_owned()),
                            ],
                            fmt,
                        );
                    })?;
                    return Ok(0);
                }
                let generation = val["generation"]
                    .as_str()
                    .context("missing probe generation")?
                    .to_owned();
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3660);
                loop {
                    ensure!(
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
                    ensure!(
                        current["generation"] == generation,
                        "probe was superseded; inspect builder capabilities"
                    );
                    if !matches!(current["status"].as_str(), Some("queued" | "running")) {
                        emit_output(global, current, |fmt| {
                            print_kv(
                                &[
                                    ("Builder", name.clone()),
                                    ("System", system.clone()),
                                    (
                                        "Status",
                                        current["status"].as_str().unwrap_or("-").to_owned(),
                                    ),
                                    ("Ready", current["ready"].to_string()),
                                ],
                                fmt,
                            );
                        })?;
                        return Ok(if current["ready"] == true { 0 } else { 1 });
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
            }
        },
        BuilderCommand::Capabilities { name } => {
            let val = api
                .request(
                    Method::GET,
                    &format!("builders/{}/capabilities", component(&name)?),
                    None,
                )
                .await?;
            emit_output(global, &val, |fmt| {
                let mut t = Table::new(&["SYSTEM", "STATUS", "READY", "GENERATION"]);
                if let Some(arr) = val.as_array() {
                    for c in arr {
                        t.row([
                            c["system"].as_str().unwrap_or("-"),
                            c["status"].as_str().unwrap_or("-"),
                            if c["ready"] == true { "yes" } else { "no" },
                            c["generation"].as_str().unwrap_or("-"),
                        ]);
                    }
                }
                t.print(fmt);
            })?;
            Ok(0)
        }
        BuilderCommand::Hostkey { name } => {
            let val = api
                .request(
                    Method::POST,
                    &format!("builders/{}/hostkey", component(&name)?),
                    None,
                )
                .await?;
            emit_output(global, &val, |fmt| {
                print_kv(
                    &[
                        ("Builder", name.clone()),
                        (
                            "Host key",
                            val["host_key"].as_str().unwrap_or("-").to_owned(),
                        ),
                    ],
                    fmt,
                );
            })?;
            Ok(0)
        }
        BuilderCommand::Policy {
            name,
            trusted,
            labels,
            slots,
        } => {
            let path = format!("builders/{}/policy", component(&name)?);
            let val = if trusted.is_none() && labels.is_empty() && slots.is_none() {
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
                let _ = api
                    .request(
                        Method::PUT,
                        &path,
                        Some(
                            json!({"trusted": effective_trusted, "labels": labels, "slots": slots}),
                        ),
                    )
                    .await?;
                json!({
                    "builder": name,
                    "trusted": effective_trusted,
                    "labels": labels,
                    "slots": slots,
                })
            };
            emit_output(global, &val, |fmt| {
                let lbls = val
                    .get("labels")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(",")
                    })
                    .unwrap_or_default();
                print_kv(
                    &[
                        ("Trusted", val["trusted"].to_string()),
                        ("Labels", if lbls.is_empty() { "-".into() } else { lbls }),
                        ("Slots", val["slots"].to_string()),
                    ],
                    fmt,
                );
            })?;
            Ok(0)
        }
        BuilderCommand::System { command } => match command {
            BuilderSystemCommand::Ls => {
                let val = api.request(Method::GET, "systems", None).await?;
                emit_output(global, &val, |fmt| {
                    let mut t = Table::new(&["SYSTEM", "BUILDER", "FALLBACKS"]);
                    if let Some(arr) = val.as_array() {
                        for s in arr {
                            t.row([
                                s["system"].as_str().unwrap_or("-"),
                                s["builder_name"]
                                    .as_str()
                                    .or_else(|| s["builder"].as_str())
                                    .unwrap_or("-"),
                                &fallbacks(s),
                            ]);
                        }
                    }
                    t.print(fmt);
                })?;
                Ok(0)
            }
            BuilderSystemCommand::Set {
                system,
                builders,
                overflow,
            } => {
                for name in &overflow {
                    ensure!(
                        builders.iter().skip(1).any(|builder| builder == name),
                        "--overflow {name} is not one of the fallbacks"
                    );
                }
                let choices: Vec<Value> = builders
                    .iter()
                    .map(|name| json!({"name": name, "overflow": overflow.contains(name)}))
                    .collect();
                api.request(
                    Method::PUT,
                    &format!("systems/{}", component(&system)?),
                    Some(json!({ "builders": choices })),
                )
                .await?;
                let out = json!({ "system": system, "builder": builders[0], "builders": choices });
                emit_output(global, &out, |fmt| {
                    print_kv(
                        &[
                            ("System", system.clone()),
                            ("Builder", builders[0].clone()),
                            ("Fallbacks", fallbacks(&out)),
                        ],
                        fmt,
                    );
                })?;
                Ok(0)
            }
            BuilderSystemCommand::Rm { system, builder } => {
                let mut path = format!("systems/{}", component(&system)?);
                if let Some(name) = &builder {
                    path.push_str(&format!("/builders/{}", component(name)?));
                }
                api.request(Method::DELETE, &path, None).await?;
                let val = json!({ "system": system, "builder": builder, "deleted": true });
                emit_output(global, &val, |fmt| {
                    let mut rows = vec![("Removed system", system.clone())];
                    if let Some(name) = &builder {
                        rows = vec![
                            ("System", system.clone()),
                            ("Removed builder", name.clone()),
                        ];
                    }
                    print_kv(&rows, fmt);
                })?;
                Ok(0)
            }
        },
    }
}

/// The builders after the first choice of a system, marking those that take overflow.
fn fallbacks(system: &Value) -> String {
    let names: Vec<String> = system["builders"]
        .as_array()
        .into_iter()
        .flatten()
        .skip(1)
        .map(|choice| {
            let name = choice["name"].as_str().unwrap_or("-");
            match choice["overflow"].as_bool() {
                Some(true) => format!("{name} (overflow)"),
                _ => name.to_owned(),
            }
        })
        .collect();
    if names.is_empty() {
        "-".into()
    } else {
        names.join(", ")
    }
}

fn print_builder_kv(val: &Value, fmt: OutputFormat) {
    print_kv(
        &[
            ("Name", val["name"].as_str().unwrap_or("-").to_owned()),
            ("Address", val["address"].as_str().unwrap_or("-").to_owned()),
            ("User", val["user"].as_str().unwrap_or("-").to_owned()),
            ("Jobs", val["jobs"].to_string()),
            ("Enabled", val["enabled"].to_string()),
            ("Draining", val["draining"].to_string()),
        ],
        fmt,
    );
}

async fn publish(api: &Api, global: &GlobalArgs, command: PublishCommand) -> Result<u8> {
    match command {
        PublishCommand::Queue { command } => match command {
            PublishQueueCommand::Ls {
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
                let refs: Vec<(&str, &str)> =
                    q.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                let val = api.query(Method::GET, "publications", &refs, None).await?;
                emit_output(global, &val, |fmt| {
                    let mut t = Table::new(&["ID", "REPO", "CACHE", "PIN", "STATUS", "ATTEMPTS"]);
                    if let Some(arr) = val.get("items").and_then(Value::as_array) {
                        for p in arr {
                            let att = p["attempts"].to_string();
                            t.row([
                                p["id"].as_str().unwrap_or("-"),
                                p["repo"].as_str().unwrap_or("-"),
                                p["target_cache"].as_str().unwrap_or("-"),
                                p["pin_name"].as_str().unwrap_or("-"),
                                p["status"].as_str().unwrap_or("-"),
                                att.as_str(),
                            ]);
                        }
                    }
                    t.print(fmt);
                })?;
            }
            PublishQueueCommand::Retry { id } => {
                let val = api
                    .request(
                        Method::POST,
                        &format!("publications/{}/retry", component(&id)?),
                        None,
                    )
                    .await?;
                emit_output(global, &val, |fmt| {
                    print_kv(
                        &[
                            ("Publication", id.clone()),
                            ("Status", val["status"].as_str().unwrap_or("-").to_owned()),
                        ],
                        fmt,
                    );
                })?;
            }
            PublishQueueCommand::RetryFailed { repo, run_id } => {
                let mut body = Map::new();
                if let Some(v) = repo {
                    body.insert("repo".into(), json!(v));
                }
                if let Some(v) = run_id {
                    body.insert("run_id".into(), json!(v));
                }
                let payload = (!body.is_empty()).then_some(Value::Object(body));
                let val = api
                    .request(Method::POST, "publications/retry-failed", payload)
                    .await?;
                emit_output(global, &val, |fmt| {
                    print_kv(&[("Retried", val["retried"].to_string())], fmt);
                })?;
            }
            PublishQueueCommand::Cancel { id } => {
                let val = api
                    .request(
                        Method::POST,
                        &format!("publications/{}/cancel", component(&id)?),
                        None,
                    )
                    .await?;
                emit_output(global, &val, |fmt| {
                    print_kv(
                        &[
                            ("Publication", id.clone()),
                            ("Status", val["status"].as_str().unwrap_or("-").to_owned()),
                        ],
                        fmt,
                    );
                })?;
            }
            PublishQueueCommand::CancelFailed { repo, run_id } => {
                let mut body = Map::new();
                if let Some(v) = repo {
                    body.insert("repo".into(), json!(v));
                }
                if let Some(v) = run_id {
                    body.insert("run_id".into(), json!(v));
                }
                let payload = (!body.is_empty()).then_some(Value::Object(body));
                let val = api
                    .request(Method::POST, "publications/cancel-failed", payload)
                    .await?;
                emit_output(global, &val, |fmt| {
                    print_kv(&[("Cancelled", val["cancelled"].to_string())], fmt);
                })?;
            }
            PublishQueueCommand::Override { id } => {
                let val = api
                    .request(
                        Method::POST,
                        &format!("publications/{}/override", component(&id)?),
                        None,
                    )
                    .await?;
                emit_output(global, &val, |fmt| {
                    print_kv(
                        &[
                            ("Publication", id.clone()),
                            ("Overridden", val["overridden"].to_string()),
                            ("Status", val["status"].as_str().unwrap_or("-").to_owned()),
                        ],
                        fmt,
                    );
                })?;
            }
            PublishQueueCommand::Rm { id } => {
                let val = api
                    .request(
                        Method::DELETE,
                        &format!("publications/{}", component(&id)?),
                        None,
                    )
                    .await?;
                let out = if val.is_null() {
                    json!({ "id": id, "deleted": true })
                } else {
                    val
                };
                emit_output(global, &out, |fmt| {
                    print_kv(&[("Removed publication", id.clone())], fmt);
                })?;
            }
        },
        PublishCommand::Pin { command } => match command {
            PinCommand::Ls => {
                let val = api.request(Method::GET, "pins", None).await?;
                emit_output(global, &val, |fmt| {
                    let mut t = Table::new(&["NAME", "REPO", "ENDPOINT", "KEY"]);
                    if let Some(arr) = val.as_array() {
                        for p in arr {
                            t.row([
                                p["name"].as_str().unwrap_or("-"),
                                p["repo"].as_str().unwrap_or("-"),
                                p["endpoint"].as_str().unwrap_or("-"),
                                p["key"].as_str().unwrap_or("-"),
                            ]);
                        }
                    }
                    t.print(fmt);
                })?;
            }
            PinCommand::Release { target } => {
                let key = resolve_pin_key(api, &target).await?;
                let _ = api
                    .request(Method::DELETE, &format!("pins/{}", component(&key)?), None)
                    .await?;
                let val = json!({ "key": key, "target": target, "released": true });
                emit_output(global, &val, |fmt| {
                    print_kv(&[("Released pin", target.clone())], fmt);
                })?;
            }
            PinCommand::Transfer { target, repo } => {
                let key = resolve_pin_key(api, &target).await?;
                let val = api
                    .request(
                        Method::POST,
                        &format!("pins/{}/transfer", component(&key)?),
                        Some(json!({"repo": repo})),
                    )
                    .await?;
                let out = if val.is_null() {
                    json!({ "key": key, "target": target, "repo": repo, "transferred": true })
                } else {
                    val
                };
                emit_output(global, &out, |fmt| {
                    print_kv(
                        &[("Pin", target.clone()), ("Transferred to", repo.clone())],
                        fmt,
                    );
                })?;
            }
        },
    }
    Ok(0)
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

async fn config_cmd(api: &Api, global: &GlobalArgs, command: ConfigCommand) -> Result<u8> {
    match command {
        ConfigCommand::Secret { command } => {
            let scope = |repo: &Option<String>| -> Result<String> {
                Ok(match repo {
                    Some(repo) => format!("{}/secrets", repo_path(repo)?),
                    None => "secrets".into(),
                })
            };
            match command {
                SecretCommand::Ls { repo } => {
                    let val = api.request(Method::GET, &scope(&repo)?, None).await?;
                    emit_output(global, &val, |fmt| {
                        let mut t = Table::new(&["NAME", "SCOPE", "REFS", "ENV", "DESCRIPTION"]);
                        if let Some(arr) = val.as_array() {
                            for s in arr {
                                let refs = s
                                    .get("refs")
                                    .and_then(Value::as_array)
                                    .map(|r| {
                                        r.iter()
                                            .filter_map(Value::as_str)
                                            .collect::<Vec<_>>()
                                            .join(",")
                                    })
                                    .unwrap_or_default();
                                t.row([
                                    s["name"].as_str().unwrap_or("-"),
                                    s["scope"].as_str().unwrap_or("-"),
                                    if refs.is_empty() { "-" } else { refs.as_str() },
                                    s["environment"].as_str().unwrap_or("-"),
                                    s["description"].as_str().unwrap_or("-"),
                                ]);
                            }
                        }
                        t.print(fmt);
                    })?;
                }
                SecretCommand::Set {
                    name,
                    repo,
                    refs,
                    environment,
                    description,
                } => {
                    let value = config::read_secret_stdin(std::io::stdin().lock())?;
                    let path = format!("{}/{}", scope(&repo)?, component(&name)?);
                    let mut body = Map::new();
                    body.insert("value".into(), json!(value));
                    body.insert("refs".into(), json!(refs));
                    if let Some(e) = environment {
                        body.insert("environment".into(), json!(e));
                    }
                    if let Some(d) = description {
                        body.insert("description".into(), json!(d));
                    }
                    let _ = api
                        .request(Method::PUT, &path, Some(Value::Object(body)))
                        .await?;
                    let val = json!({ "name": name, "repo": repo, "set": true });
                    emit_output(global, &val, |fmt| {
                        print_kv(&[("Secret set", name.clone())], fmt);
                    })?;
                }
                SecretCommand::Edit {
                    name,
                    repo,
                    refs,
                    environment,
                    clear_environment,
                    description,
                    clear_description,
                } => {
                    let path = format!("{}/{}", scope(&repo)?, component(&name)?);
                    let mut body = Map::new();
                    if let Some(r) = refs {
                        body.insert("refs".into(), json!(r));
                    }
                    if clear_environment {
                        body.insert("environment".into(), Value::Null);
                    } else if let Some(e) = environment {
                        body.insert("environment".into(), json!(e));
                    }
                    if clear_description {
                        body.insert("description".into(), Value::Null);
                    } else if let Some(d) = description {
                        body.insert("description".into(), json!(d));
                    }
                    ensure!(!body.is_empty(), "supply at least one field to edit");
                    let val = api
                        .request(Method::PATCH, &path, Some(Value::Object(body)))
                        .await?;
                    emit_output(global, &val, |fmt| {
                        print_kv(
                            &[
                                ("Name", val["name"].as_str().unwrap_or("-").to_owned()),
                                ("Scope", val["scope"].as_str().unwrap_or("-").to_owned()),
                                (
                                    "Environment",
                                    val["environment"].as_str().unwrap_or("-").to_owned(),
                                ),
                                (
                                    "Description",
                                    val["description"].as_str().unwrap_or("-").to_owned(),
                                ),
                            ],
                            fmt,
                        );
                    })?;
                }
                SecretCommand::Rm { name, repo } => {
                    let path = format!("{}/{}", scope(&repo)?, component(&name)?);
                    let _ = api.request(Method::DELETE, &path, None).await?;
                    let val = json!({ "name": name, "repo": repo, "deleted": true });
                    emit_output(global, &val, |fmt| {
                        print_kv(&[("Removed secret", name.clone())], fmt);
                    })?;
                }
                SecretCommand::RotateKey => {
                    let val = api
                        .request(Method::POST, "secrets/rotate-key", None)
                        .await?;
                    emit_output(global, &val, |fmt| {
                        print_kv(&[("Rotated secrets", val["rotated"].to_string())], fmt);
                    })?;
                }
            }
        }
        ConfigCommand::Cred { command } => match command {
            CredCommand::Ls => {
                let val = api.request(Method::GET, "daemon/credentials", None).await?;
                emit_output(global, &val, |fmt| {
                    let mut t = Table::new(&["NAME", "CONFIGURED", "KEY_ID", "UPDATED_AT"]);
                    if let Some(arr) = val.as_array() {
                        for c in arr {
                            let upd = c["updated_at"].to_string();
                            t.row([
                                c["name"].as_str().unwrap_or("-"),
                                if c["configured"] == true { "yes" } else { "no" },
                                c["key_id"].as_str().unwrap_or("-"),
                                upd.as_str(),
                            ]);
                        }
                    }
                    t.print(fmt);
                })?;
            }
            CredCommand::Show { name } => {
                let val = api
                    .request(
                        Method::GET,
                        &format!("daemon/credentials/{}", component(&name)?),
                        None,
                    )
                    .await?;
                emit_output(global, &val, |fmt| {
                    print_kv(
                        &[
                            ("Name", val["name"].as_str().unwrap_or("-").to_owned()),
                            ("Configured", val["configured"].to_string()),
                            ("Key ID", val["key_id"].as_str().unwrap_or("-").to_owned()),
                            ("Updated at", val["updated_at"].to_string()),
                        ],
                        fmt,
                    );
                })?;
            }
            CredCommand::Set { name, value } => {
                let secret_val = match value.as_deref() {
                    Some("-") | None => config::read_secret_stdin(std::io::stdin().lock())?,
                    Some(v) => v.to_owned(),
                };
                let val = api
                    .request(
                        Method::PUT,
                        &format!("daemon/credentials/{}", component(&name)?),
                        Some(json!({ "value": secret_val })),
                    )
                    .await?;
                emit_output(global, &val, |fmt| {
                    print_kv(
                        &[
                            ("Credential", val["name"].as_str().unwrap_or("-").to_owned()),
                            ("Configured", val["configured"].to_string()),
                        ],
                        fmt,
                    );
                })?;
            }
            CredCommand::Rm { name } => {
                let _ = api
                    .request(
                        Method::DELETE,
                        &format!("daemon/credentials/{}", component(&name)?),
                        None,
                    )
                    .await?;
                let val = json!({ "name": name, "deleted": true });
                emit_output(global, &val, |fmt| {
                    print_kv(&[("Removed credential", name.clone())], fmt);
                })?;
            }
        },
        ConfigCommand::Webhook { command } => match command {
            WebhookCommand::Ls { repo } => {
                let query: Vec<(&str, &str)> = repo
                    .as_deref()
                    .map(|r| vec![("repo", r)])
                    .unwrap_or_default();
                let val = api.query(Method::GET, "webhooks", &query, None).await?;
                emit_output(global, &val, |fmt| {
                    let mut t = Table::new(&["ID", "REPO", "FORMAT", "ENABLED", "URL"]);
                    if let Some(arr) = val.get("items").and_then(Value::as_array) {
                        for w in arr {
                            t.row([
                                w["id"].as_str().unwrap_or("-"),
                                w["repo"].as_str().unwrap_or("global"),
                                w["format"].as_str().unwrap_or("-"),
                                if w["enabled"] == true { "yes" } else { "no" },
                                w["url"].as_str().unwrap_or("-"),
                            ]);
                        }
                    }
                    t.print(fmt);
                })?;
            }
            WebhookCommand::Show { id } => {
                let val = api
                    .request(Method::GET, &format!("webhooks/{}", component(&id)?), None)
                    .await?;
                emit_output(global, &val, |fmt| print_webhook_kv(&val, fmt))?;
            }
            WebhookCommand::Add {
                webhook_url: url,
                repo,
                payload_format,
                events,
                secret,
                disabled,
            } => {
                let mut body = Map::new();
                body.insert("url".into(), json!(url));
                body.insert("format".into(), json!(payload_format));
                body.insert("events".into(), json!(events));
                body.insert("enabled".into(), json!(!disabled));
                if let Some(r) = repo {
                    body.insert("repo".into(), json!(r));
                }
                if let Some(s) = secret {
                    body.insert("secret".into(), json!(s));
                }
                let val = api
                    .request(Method::POST, "webhooks", Some(Value::Object(body)))
                    .await?;
                emit_output(global, &val, |fmt| print_webhook_kv(&val, fmt))?;
            }
            WebhookCommand::Edit {
                id,
                webhook_url,
                payload_format,
                events,
                secret,
                clear_secret,
                enabled,
            } => {
                let mut body = Map::new();
                if let Some(v) = webhook_url {
                    body.insert("url".into(), json!(v));
                }
                if let Some(v) = payload_format {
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
                let val = api
                    .request(
                        Method::PATCH,
                        &format!("webhooks/{}", component(&id)?),
                        Some(Value::Object(body)),
                    )
                    .await?;
                emit_output(global, &val, |fmt| print_webhook_kv(&val, fmt))?;
            }
            WebhookCommand::Rm { id } => {
                let _ = api
                    .request(
                        Method::DELETE,
                        &format!("webhooks/{}", component(&id)?),
                        None,
                    )
                    .await?;
                let val = json!({ "id": id, "deleted": true });
                emit_output(global, &val, |fmt| {
                    print_kv(&[("Removed webhook", id.clone())], fmt);
                })?;
            }
            WebhookCommand::Deliveries { id, limit, offset } => {
                let mut q: Vec<(String, String)> = Vec::new();
                if let Some(l) = limit {
                    q.push(("limit".into(), l.to_string()));
                }
                if let Some(o) = offset {
                    q.push(("offset".into(), o.to_string()));
                }
                let refs: Vec<(&str, &str)> =
                    q.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                let val = api
                    .query(
                        Method::GET,
                        &format!("webhooks/{}/deliveries", component(&id)?),
                        &refs,
                        None,
                    )
                    .await?;
                emit_output(global, &val, |fmt| {
                    let mut t = Table::new(&["ID", "EVENT", "STATUS", "OK", "ATTEMPTS"]);
                    if let Some(arr) = val.get("items").and_then(Value::as_array) {
                        for d in arr {
                            let code = d["status_code"].to_string();
                            let att = d["attempts"].to_string();
                            t.row([
                                d["id"].as_str().unwrap_or("-"),
                                d["event"].as_str().unwrap_or("-"),
                                code.as_str(),
                                if d["succeeded"] == true { "yes" } else { "no" },
                                att.as_str(),
                            ]);
                        }
                    }
                    t.print(fmt);
                })?;
            }
            WebhookCommand::Replay { id, delivery_id } => {
                let val = api
                    .request(
                        Method::POST,
                        &format!(
                            "webhooks/{}/deliveries/{}/replay",
                            component(&id)?,
                            component(&delivery_id)?
                        ),
                        None,
                    )
                    .await?;
                emit_output(global, &val, |fmt| {
                    print_kv(
                        &[
                            ("Delivery", val["id"].as_str().unwrap_or("-").to_owned()),
                            ("Succeeded", val["succeeded"].to_string()),
                            ("Status", val["status_code"].to_string()),
                        ],
                        fmt,
                    );
                })?;
            }
            WebhookCommand::Test { id } => {
                let val = api
                    .request(
                        Method::POST,
                        &format!("webhooks/{}/test", component(&id)?),
                        None,
                    )
                    .await?;
                emit_output(global, &val, |fmt| {
                    print_kv(
                        &[
                            ("Event", val["event"].as_str().unwrap_or("-").to_owned()),
                            ("Succeeded", val["succeeded"].to_string()),
                            ("Status", val["status_code"].to_string()),
                        ],
                        fmt,
                    );
                })?;
            }
        },
    }
    Ok(0)
}

fn print_webhook_kv(val: &Value, fmt: OutputFormat) {
    let events = val
        .get("events")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_else(|| "-".into());
    print_kv(
        &[
            ("ID", val["id"].as_str().unwrap_or("-").to_owned()),
            ("Repo", val["repo"].as_str().unwrap_or("global").to_owned()),
            ("URL", val["url"].as_str().unwrap_or("-").to_owned()),
            ("Format", val["format"].as_str().unwrap_or("-").to_owned()),
            ("Events", events),
            ("Enabled", val["enabled"].to_string()),
            ("Has secret", val["has_secret"].to_string()),
        ],
        fmt,
    );
}

async fn system_cmd(api: &Api, global: &GlobalArgs, command: SystemCommand) -> Result<u8> {
    match command {
        SystemCommand::Queue => {
            let val = api.request(Method::GET, "queues", None).await?;
            emit_output(global, &val, |fmt| {
                print_kv(
                    &[
                        ("Eval queued", val["eval_queue"]["count"].to_string()),
                        ("Build queued", val["build_queue"]["queued"].to_string()),
                        ("Build active", val["build_queue"]["building"].to_string()),
                        ("Publish failed", val["publish_queue"]["failed"].to_string()),
                    ],
                    fmt,
                );
                if let Some(arr) = val.get("builders").and_then(Value::as_array)
                    && !arr.is_empty()
                {
                    let mut t = Table::new(&["BUILDER", "ACTIVE", "MAX", "FREE", "REACHABLE"]);
                    for b in arr {
                        let active = b["active_jobs"].to_string();
                        let max = b["max_jobs"].to_string();
                        let free = b["free_slots"].to_string();
                        t.row([
                            b["name"].as_str().unwrap_or("-"),
                            active.as_str(),
                            max.as_str(),
                            free.as_str(),
                            if b["reachable"] == true { "yes" } else { "no" },
                        ]);
                    }
                    t.print(fmt);
                }
            })?;
        }
        SystemCommand::Feed { after, limit, wait } => {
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
            let val = api.query(Method::GET, "feed", &refs, None).await?;
            emit_output(global, &val, |fmt| {
                let mut t = Table::new(&["SEQ", "KIND", "RUN_ID", "CREATED_AT"]);
                if let Some(arr) = val.get("events").and_then(Value::as_array) {
                    for ev in arr {
                        let seq = ev["seq"].to_string();
                        let ts = ev["created_at"].to_string();
                        t.row([
                            seq.as_str(),
                            ev["kind"].as_str().unwrap_or("-"),
                            ev["run_id"].as_str().unwrap_or("-"),
                            ts.as_str(),
                        ]);
                    }
                }
                t.print(fmt);
            })?;
        }
        SystemCommand::Analytics { repo, days } => {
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
            let val = api
                .query(Method::GET, &path, &[("days", days_s.as_str())], None)
                .await?;
            emit_output(global, &val, |fmt| {
                print_kv(
                    &[
                        ("Window days", val["window_days"].to_string()),
                        ("Total runs", val["totals"]["runs"].to_string()),
                        ("Total jobs", val["totals"]["jobs"].to_string()),
                        ("Jobs reused", val["totals"]["jobs_reused"].to_string()),
                        (
                            "Cached jobs",
                            val["cache_hit_rates"]["cached_jobs"].to_string(),
                        ),
                    ],
                    fmt,
                );
            })?;
        }
        SystemCommand::Gc { dry_run } => {
            let val = api
                .request(Method::POST, "gc", Some(json!({"dry_run": dry_run})))
                .await?;
            emit_output(global, &val, |fmt| {
                print_kv(
                    &[
                        ("Dry run", val["dry_run"].to_string()),
                        ("Runs", val["runs"].to_string()),
                        ("Logs", val["logs"].to_string()),
                        ("Directories", val["directories"].to_string()),
                        ("Feed", val["feed"].to_string()),
                        ("Artifacts", val["artifacts"].to_string()),
                    ],
                    fmt,
                );
            })?;
        }
        SystemCommand::Health => {
            let val = api.request(Method::GET, "health", None).await?;
            emit_output(global, &val, |fmt| {
                print_kv(
                    &[
                        ("Status", val["status"].as_str().unwrap_or("-").to_owned()),
                        ("Service", val["service"].as_str().unwrap_or("-").to_owned()),
                        ("Version", val["version"].as_str().unwrap_or("-").to_owned()),
                    ],
                    fmt,
                );
            })?;
        }
        SystemCommand::Schema => {
            let val = api.request(Method::GET, "schema", None).await?;
            println!("{}", serde_json::to_string_pretty(&val)?);
        }
        SystemCommand::Completions { .. } => unreachable!("handled in main"),
    }
    Ok(0)
}
