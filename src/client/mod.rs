pub mod cli;
pub mod config;
pub mod exec;
pub mod http;
pub mod logs;
pub mod runs;
pub mod step;

use std::{path::PathBuf, process::ExitCode};

use crate::server::core::api::AddRepo;
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use cli::{
    Args, ArtifactCommand, BuilderCommand, Command, JobCommand, RepoCommand, SecretCommand,
    SshKeyCommand, SystemCommand,
};
use config::{Config, Server};
use http::{Api, component, print_json, repo_path};
use reqwest::Method;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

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
            let server = cfg.resolve(args.server.as_deref())?;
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
        } => {
            ensure!(!name.is_empty(), "server name cannot be empty");
            config::ensure_transport(&url, insecure_http)?;
            let token = if web {
                Some(login_web(&url, insecure_http).await?)
            } else if ssh {
                Some(login_ssh(&url, identity, insecure_http).await?)
            } else {
                match token.as_deref() {
                    Some("-") => Some(config::read_token(std::io::stdin().lock())?),
                    Some(_) => {
                        eprintln!(
                            "warning: a token passed as an argument is visible in shell history and process listings; use - or CAST_TOKEN"
                        );
                        token
                    }
                    None => match std::env::var("CAST_TOKEN") {
                        Ok(token) if !token.is_empty() => Some(token),
                        _ => config::prompt_token()?,
                    },
                }
            };
            let mut server = Server::new(url, token)?;
            server.insecure_http = insecure_http;
            config.servers.insert(name.clone(), server);
            if set_default || config.default_server.is_none() {
                config.default_server = Some(name);
            }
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
    let server = config.resolve(args.server.as_deref())?;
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

async fn receive_callback(
    listener: &tokio::net::TcpListener,
    port: u16,
    timeout: std::time::Duration,
) -> Result<(String, String)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline
            .checked_duration_since(tokio::time::Instant::now())
            .context("timed out waiting for browser login callback")?;
        let (mut stream, _) = tokio::time::timeout(remaining, listener.accept())
            .await
            .context("timed out waiting for browser login callback")??;
        let mut buf = Vec::with_capacity(1024);
        let read_res = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut chunk = [0u8; 1024];
            let mut limited = (&mut stream).take(8192);
            loop {
                let n = limited.read(&mut chunk).await?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(2).any(|w| w == b"\r\n") || buf.contains(&b'\n') {
                    break;
                }
            }
            Ok::<_, std::io::Error>(())
        })
        .await;
        if read_res.is_err() || matches!(read_res, Ok(Err(_))) || buf.is_empty() {
            continue;
        }
        let line_end = buf.iter().position(|&b| b == b'\n').unwrap_or(buf.len());
        let Ok(request_line) = std::str::from_utf8(&buf[..line_end]) else {
            continue;
        };
        let Some(target) = request_line.split_whitespace().nth(1) else {
            continue;
        };
        let Ok(parsed) = url::Url::parse(&format!("http://127.0.0.1:{port}{target}")) else {
            continue;
        };
        if parsed.path() != "/callback" {
            let reply = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(reply.as_bytes()).await;
            let _ = stream.shutdown().await;
            continue;
        }
        let mut code = None;
        let mut got_state = None;
        for (k, v) in parsed.query_pairs() {
            match k.as_ref() {
                "code" => code = Some(v.into_owned()),
                "state" => got_state = Some(v.into_owned()),
                _ => {}
            }
        }
        let body = "<!doctype html><p>Signed in to cast. You may close this tab.</p>";
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(reply.as_bytes()).await;
        let _ = stream.shutdown().await;
        let code = code.context("callback missing code parameter")?;
        let got_state = got_state.context("callback missing state parameter")?;
        return Ok((code, got_state));
    }
}

async fn login_web(url: &url::Url, insecure_http: bool) -> Result<String> {
    let mut server = Server::new(url.clone(), None)?;
    server.insecure_http = insecure_http;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let mut state_bytes = [0u8; 32];
    getrandom::fill(&mut state_bytes)
        .map_err(|error| anyhow::anyhow!("random entropy failed: {error}"))?;
    let state = URL_SAFE_NO_PAD.encode(state_bytes);
    let callback = format!("http://127.0.0.1:{port}/callback");
    let mut login_url = server.url.join("api/v1/auth/cli-login")?;
    login_url
        .query_pairs_mut()
        .append_pair("callback", &callback)
        .append_pair("state", &state);
    eprintln!("Open this URL in your browser to sign in:\n  {login_url}");
    let _ = std::process::Command::new("xdg-open")
        .arg(login_url.as_str())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();

    let (code, got_state) =
        receive_callback(&listener, port, std::time::Duration::from_secs(300)).await?;
    ensure!(
        got_state.len() == state.len() && bool::from(got_state.as_bytes().ct_eq(state.as_bytes())),
        "browser login state mismatch"
    );

    let api = Api::new(&server)?;
    let exchanged = api
        .request(
            Method::POST,
            "auth/cli-exchange",
            Some(json!({"code": code, "state": state})),
        )
        .await?;
    exchanged["token"]
        .as_str()
        .map(str::to_owned)
        .context("cli-exchange response missing token")
}

async fn login_ssh(
    url: &url::Url,
    identity: Option<PathBuf>,
    insecure_http: bool,
) -> Result<String> {
    use tokio::io::AsyncWriteExt;
    let identity = match identity {
        Some(path) => path,
        None => {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .context("set HOME or pass --identity")?;
            let ssh_dir = home.join(".ssh");
            ["id_ed25519", "id_ecdsa", "id_rsa"]
                .into_iter()
                .map(|name| ssh_dir.join(name))
                .find(|path| path.is_file())
                .context("no default SSH key found in ~/.ssh; pass --identity")?
        }
    };
    let mut pub_os = identity.as_os_str().to_owned();
    pub_os.push(".pub");
    let pub_path = PathBuf::from(pub_os);
    let public_key = if pub_path.is_file() {
        std::fs::read_to_string(&pub_path)
            .with_context(|| format!("reading {}", pub_path.display()))?
            .trim()
            .to_owned()
    } else {
        let output = tokio::process::Command::new("ssh-keygen")
            .args(["-y", "-f"])
            .arg(&identity)
            .output()
            .await
            .context("running ssh-keygen -y")?;
        ensure!(
            output.status.success(),
            "ssh-keygen -y failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .context("invalid UTF-8 from ssh-keygen")?
            .trim()
            .to_owned()
    };

    let mut server = Server::new(url.clone(), None)?;
    server.insecure_http = insecure_http;
    let api = Api::new(&server)?;
    let challenge_res = api
        .request(Method::POST, "auth/ssh/challenge", Some(json!({})))
        .await?;
    let challenge_id = challenge_res["challenge_id"]
        .as_str()
        .context("missing challenge_id")?;
    let challenge = challenge_res["challenge"]
        .as_str()
        .context("missing challenge")?;
    let namespace = challenge_res["namespace"]
        .as_str()
        .context("missing namespace")?;
    let expected_namespace = oath::flows::ssh_login_namespace("cast")?;
    ensure!(
        namespace == expected_namespace,
        "unexpected SSH signing namespace {namespace:?}"
    );
    ensure!(
        challenge.len() == 64 && challenge.bytes().all(|b| b.is_ascii_hexdigit()),
        "unexpected SSH challenge format"
    );

    let mut child = tokio::process::Command::new("ssh-keygen")
        .args(["-Y", "sign", "-f"])
        .arg(&identity)
        .args(["-n", namespace])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("spawning ssh-keygen -Y sign")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(challenge.as_bytes()).await?;
    }
    let output = child.wait_with_output().await?;
    ensure!(
        output.status.success(),
        "ssh-keygen -Y sign failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let signature = String::from_utf8(output.stdout).context("invalid UTF-8 from ssh-keygen")?;

    let verified = api
        .request(
            Method::POST,
            "auth/ssh/verify",
            Some(json!({
                "challenge_id": challenge_id,
                "public_key": public_key,
                "signature": signature,
            })),
        )
        .await?;
    verified["token"]
        .as_str()
        .map(str::to_owned)
        .context("ssh/verify response missing token")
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn web_callback_ignores_stray_requests_and_reads_callback() -> Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let port = addr.port();
        let server = tokio::spawn(async move {
            receive_callback(&listener, port, std::time::Duration::from_secs(5)).await
        });

        let mut stray = tokio::net::TcpStream::connect(addr).await?;
        stray
            .write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await?;
        let mut stray_reply = Vec::new();
        stray.read_to_end(&mut stray_reply).await?;
        assert!(String::from_utf8_lossy(&stray_reply).starts_with("HTTP/1.1 404"));

        let mut good = tokio::net::TcpStream::connect(addr).await?;
        good.write_all(
            b"GET /callback?code=abc123&state=xyz789 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        )
        .await?;
        let mut good_reply = Vec::new();
        good.read_to_end(&mut good_reply).await?;
        assert!(String::from_utf8_lossy(&good_reply).starts_with("HTTP/1.1 200"));

        let (code, state) = server.await??;
        assert_eq!(code, "abc123");
        assert_eq!(state, "xyz789");
        Ok(())
    }
}
