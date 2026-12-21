use std::{io::Read, path::Path, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use oath::cli::{GlobalArgs, OutputFormat, Table, emit_output, print_kv};
use reqwest::Method;
use serde_json::{Map, Value, json};
use tokio::process::Command;

use crate::{
    client::{
        cli::{RunCommand, RunProvenanceCommand},
        http::{Api, component, print_json, repo_path},
        job,
    },
    server::core::api::RunStatus,
};

pub async fn execute(api: &Api, global: &GlobalArgs, command: RunCommand) -> Result<u8> {
    match command {
        RunCommand::Ls { repo, branch, all } => {
            let repo = if repo.is_some() || all {
                repo
            } else {
                checkout_repo(api).await?
            };
            let path = repo
                .as_deref()
                .map(repo_path)
                .transpose()?
                .map(|path| format!("{path}/runs"))
                .unwrap_or_else(|| "runs".into());
            let query = branch
                .as_deref()
                .map(|branch| vec![("branch", branch)])
                .unwrap_or_default();
            let val = api.query(Method::GET, &path, &query, None).await?;
            emit_output(global, &val, |fmt| print_runs_table(&val, fmt))?;
            Ok(0)
        }
        RunCommand::Show { id } => {
            let val = show(api, &id).await?;
            emit_output(global, &val, |fmt| print_run_detail(&val, fmt))?;
            Ok(0)
        }
        RunCommand::Manifests { id } => {
            let val = api
                .request(
                    Method::GET,
                    &format!("runs/{}/manifests", component(&id)?),
                    None,
                )
                .await?;
            emit_output(global, &val, |fmt| {
                let mut t = Table::new(&["ID", "RUN_ID", "CREATED_AT"]);
                if let Some(arr) = val.as_array() {
                    for m in arr {
                        let created = m["created_at"].to_string();
                        t.row([
                            m["id"].as_str().unwrap_or("-"),
                            m["run_id"].as_str().unwrap_or("-"),
                            created.as_str(),
                        ]);
                    }
                }
                t.print(fmt);
            })?;
            Ok(0)
        }
        RunCommand::FlakeInputs { id } => {
            let val = api
                .request(
                    Method::GET,
                    &format!("runs/{}/flake-inputs", component(&id)?),
                    None,
                )
                .await?;
            emit_output(global, &val, |fmt| print_flake_inputs(&val, fmt))?;
            Ok(0)
        }
        RunCommand::Watch { id, interval } => {
            let mut previous = Value::Null;
            loop {
                let value = show(api, &id).await?;
                let status: RunStatus = serde_json::from_value(value["run"]["status"].clone())
                    .context("invalid run status")?;
                if value != previous {
                    if global.is_json() {
                        print_json(&value)?;
                    } else if !global.quiet {
                        print_run_detail(&value, global.effective_format());
                    }
                    previous = value;
                }
                if status.is_terminal() {
                    return Ok(match status {
                        RunStatus::Succeeded => 0,
                        RunStatus::Failed => 1,
                        RunStatus::Cancelled => 3,
                        _ => unreachable!(),
                    });
                }
                tokio::time::sleep(interval).await;
            }
        }
        RunCommand::Restart {
            id,
            failed_only,
            priority,
        } => {
            let body = if failed_only || priority.is_some() {
                Some(json!({
                    "failed_only": failed_only,
                    "priority": priority,
                }))
            } else {
                None
            };
            let val = api
                .request(
                    Method::POST,
                    &format!("runs/{}/restart", component(&id)?),
                    body,
                )
                .await?;
            emit_output(global, &val, |fmt| {
                print_kv(
                    &[
                        ("Run", val["id"].as_str().unwrap_or("-").to_owned()),
                        ("Status", val["status"].as_str().unwrap_or("-").to_owned()),
                        ("Attempt", val["attempt"].to_string()),
                    ],
                    fmt,
                );
            })?;
            Ok(0)
        }
        RunCommand::Cancel { id } => {
            let _ = api
                .request(
                    Method::POST,
                    &format!("runs/{}/cancel", component(&id)?),
                    None,
                )
                .await?;
            let val = json!({ "id": id, "status": "cancelled" });
            emit_output(global, &val, |fmt| {
                print_kv(&[("Cancelled run", id.clone())], fmt);
            })?;
            Ok(0)
        }
        RunCommand::Compare { from, to } => {
            let val = api
                .query(
                    Method::GET,
                    "runs/compare",
                    &[("from", component(&from)?), ("to", component(&to)?)],
                    None,
                )
                .await?;
            emit_output(global, &val, |fmt| {
                print_kv(
                    &[
                        ("From", from.clone()),
                        ("To", to.clone()),
                        ("Summary", val["summary"].to_string()),
                    ],
                    fmt,
                );
            })?;
            Ok(0)
        }
        RunCommand::Priority { id, priority } => {
            let val = api
                .request(
                    Method::POST,
                    &format!("runs/{}/priority", component(&id)?),
                    Some(json!({"priority": priority})),
                )
                .await?;
            emit_output(global, &val, |fmt| {
                print_kv(
                    &[
                        ("Run", id.clone()),
                        ("Priority", val["priority"].to_string()),
                    ],
                    fmt,
                );
            })?;
            Ok(0)
        }
        RunCommand::CancelAll { repo } => {
            let body = repo.map(|r| json!({"repo": r}));
            let val = api.request(Method::POST, "runs/cancel-all", body).await?;
            emit_output(global, &val, |fmt| {
                print_kv(&[("Cancelled", val["cancelled"].to_string())], fmt);
            })?;
            Ok(0)
        }
        RunCommand::Rm { id } => {
            let _ = api
                .request(Method::DELETE, &format!("runs/{}", component(&id)?), None)
                .await?;
            let val = json!({ "id": id, "deleted": true });
            emit_output(global, &val, |fmt| {
                print_kv(&[("Deleted run", id.clone())], fmt);
            })?;
            Ok(0)
        }
        RunCommand::Provenance { command } => match command {
            RunProvenanceCommand::Show { id } => {
                let val = api
                    .request(
                        Method::GET,
                        &format!("runs/{}/provenance", component(&id)?),
                        None,
                    )
                    .await?;
                emit_output(global, &val, |fmt| print_provenance_table(&val, fmt))?;
                Ok(0)
            }
            RunProvenanceCommand::Verify {
                job_id,
                provenance_id,
                envelope,
                pubkey,
            } => {
                let mut body = Map::new();
                if let Some(j) = job_id {
                    body.insert("job_id".into(), json!(j));
                }
                if let Some(p) = provenance_id {
                    body.insert("provenance_id".into(), json!(p));
                }
                if let Some(raw_env) = envelope {
                    let text = read_arg_or_file(&raw_env)?;
                    let env_val: Value =
                        serde_json::from_str(&text).context("--envelope must be valid JSON")?;
                    body.insert("envelope".into(), env_val);
                }
                if let Some(raw_pk) = pubkey {
                    let pk = read_arg_or_file(&raw_pk)?;
                    body.insert("pubkey".into(), json!(pk.trim()));
                }
                if !body.contains_key("job_id")
                    && !body.contains_key("provenance_id")
                    && !body.contains_key("envelope")
                {
                    bail!("supply one of --job, --provenance, or --envelope");
                }
                let val = api
                    .request(Method::POST, "provenance/verify", Some(Value::Object(body)))
                    .await?;
                let valid = val["valid"].as_bool().unwrap_or(false);
                emit_output(global, &val, |fmt| {
                    print_kv(
                        &[
                            ("Valid", valid.to_string()),
                            ("Key ID", val["key_id"].as_str().unwrap_or("-").to_owned()),
                            (
                                "Subject",
                                val["subject_digest"].as_str().unwrap_or("-").to_owned(),
                            ),
                            ("Detail", val["detail"].as_str().unwrap_or("-").to_owned()),
                        ],
                        fmt,
                    );
                })?;
                Ok(if valid { 0 } else { 1 })
            }
        },
        RunCommand::Job { command } => job(api, global, command).await,
        RunCommand::Exec(_) => unreachable!("handled before API setup"),
    }
}

fn read_arg_or_file(raw: &str) -> Result<String> {
    if raw == "-" {
        let mut buf = String::new();
        std::io::stdin().lock().read_to_string(&mut buf)?;
        Ok(buf)
    } else if let Some(path) = raw.strip_prefix('@') {
        std::fs::read_to_string(path).with_context(|| format!("reading {path}"))
    } else {
        Ok(raw.to_owned())
    }
}

fn print_runs_table(val: &Value, fmt: OutputFormat) {
    let mut t = Table::new(&["ID", "BRANCH", "STATUS", "COMMIT", "PRIORITY"]);
    let items = val
        .as_array()
        .or_else(|| val.get("items").and_then(Value::as_array));
    if let Some(arr) = items {
        for r in arr {
            let commit = r["commit"].as_str().unwrap_or("-");
            let short = &commit[..commit.len().min(10)];
            let prio = r["priority"].to_string();
            t.row([
                r["id"].as_str().unwrap_or("-"),
                r["branch"].as_str().unwrap_or("-"),
                r["status"].as_str().unwrap_or("-"),
                short,
                prio.as_str(),
            ]);
        }
    }
    t.print(fmt);
}

fn print_run_detail(val: &Value, fmt: OutputFormat) {
    let run = &val["run"];
    let commit = run["commit"].as_str().unwrap_or("-");
    print_kv(
        &[
            ("Run", run["id"].as_str().unwrap_or("-").to_owned()),
            ("Branch", run["branch"].as_str().unwrap_or("-").to_owned()),
            ("Commit", commit[..commit.len().min(12)].to_owned()),
            ("Status", run["status"].as_str().unwrap_or("-").to_owned()),
            ("Priority", run["priority"].to_string()),
        ],
        fmt,
    );
    if let Some(jobs) = val.get("jobs").and_then(Value::as_array)
        && !jobs.is_empty()
    {
        let mut t = Table::new(&["JOB_ID", "ATTR", "SYSTEM", "STATUS", "CACHE"]);
        for j in jobs {
            t.row([
                j["id"].as_str().unwrap_or("-"),
                j["attr"].as_str().unwrap_or("-"),
                j["system"].as_str().unwrap_or("-"),
                j["status"].as_str().unwrap_or("-"),
                j["cache_status"].as_str().unwrap_or("-"),
            ]);
        }
        t.print(fmt);
    }
}

pub(crate) fn print_flake_inputs(val: &Value, fmt: OutputFormat) {
    print_kv(
        &[
            ("Run", val["run_id"].as_str().unwrap_or("-").to_owned()),
            ("Branch", val["branch"].as_str().unwrap_or("-").to_owned()),
            ("Commit", val["commit"].as_str().unwrap_or("-").to_owned()),
        ],
        fmt,
    );
    if let Some(map) = val.get("inputs").and_then(Value::as_object)
        && !map.is_empty()
    {
        let mut t = Table::new(&["INPUT", "REV", "TYPE"]);
        for (name, info) in map {
            let rev = info["rev"].as_str().unwrap_or("-");
            t.row([
                name.as_str(),
                &rev[..rev.len().min(12)],
                info["type"].as_str().unwrap_or("-"),
            ]);
        }
        t.print(fmt);
    }
}

pub(crate) fn print_provenance_table(val: &Value, fmt: OutputFormat) {
    let mut t = Table::new(&["ID", "JOB_ID", "DIGEST", "KEY_ID"]);
    if let Some(arr) = val.get("records").and_then(Value::as_array) {
        for r in arr {
            t.row([
                r["id"].as_str().unwrap_or("-"),
                r["job_id"].as_str().unwrap_or("-"),
                r["subject_digest"].as_str().unwrap_or("-"),
                r["signer_key_id"].as_str().unwrap_or("-"),
            ]);
        }
    }
    t.print(fmt);
}

async fn show(api: &Api, id: &str) -> Result<Value> {
    let path = format!("runs/{}", component(id)?);
    let run = api.request(Method::GET, &path, None).await?;
    let jobs = api
        .request(Method::GET, &format!("{path}/jobs"), None)
        .await?;
    Ok(json!({"run": run, "jobs": jobs}))
}

async fn git(args: &[&str]) -> Result<crate::server::core::process::Output> {
    crate::server::core::process::output(
        Command::new("git").args(args),
        Duration::from_secs(5),
        64 * 1024,
    )
    .await
}

async fn checkout_repo(api: &Api) -> Result<Option<String>> {
    let Ok(inside) = git(&["rev-parse", "--is-inside-work-tree"]).await else {
        return Ok(None);
    };
    if !inside.status.success() || inside.stdout != b"true\n" {
        return Ok(None);
    }
    let remote = git(&["remote", "get-url", "origin"]).await?;
    ensure!(
        remote.status.success(),
        "checkout has no origin remote; pass owner/name or --all"
    );
    let remote = String::from_utf8(remote.stdout).context("origin URL is not UTF-8")?;
    let top = git(&["rev-parse", "--show-toplevel"]).await?;
    ensure!(top.status.success(), "cannot resolve the checkout root");
    let top = String::from_utf8(top.stdout).context("checkout path is not UTF-8")?;
    let key = remote_key(remote.trim(), Path::new(top.trim_end_matches('\n')))
        .context("unsupported origin URL; pass owner/name")?;
    let repos = api.request(Method::GET, "repos", None).await?;
    let matches = repos
        .as_array()
        .context("invalid repository list")?
        .iter()
        .filter(|repo| {
            repo["url"]
                .as_str()
                .and_then(|url| remote_key(url, Path::new(".")).ok())
                .as_ref()
                == Some(&key)
        })
        .collect::<Vec<_>>();
    ensure!(
        matches.len() == 1,
        "origin must match exactly one registered repository; pass owner/name or --all"
    );
    let owner = matches[0]["owner"]
        .as_str()
        .context("missing repository owner")?;
    let name = matches[0]["name"]
        .as_str()
        .context("missing repository name")?;
    let repo = format!("{owner}/{name}");
    repo_path(&repo)?;
    Ok(Some(repo))
}

fn remote_key(remote: &str, base: &Path) -> Result<(String, Option<u16>, String)> {
    let url = if remote.contains("://") {
        url::Url::parse(remote)?
    } else if let Some((host, path)) = remote
        .split_once(':')
        .filter(|(host, _)| !host.contains('/'))
    {
        url::Url::parse(&format!("ssh://{host}/{path}"))?
    } else {
        url::Url::from_file_path(std::fs::canonicalize(base.join(remote))?)
            .map_err(|_| anyhow::anyhow!("invalid file remote"))?
    };
    ensure!(
        matches!(url.scheme(), "http" | "https" | "ssh" | "git" | "file"),
        "unsupported remote scheme"
    );
    let port = url
        .port()
        .filter(|port| !(url.scheme() == "ssh" && *port == 22));
    let path = url.path().trim_end_matches('/');
    Ok((
        url.host_str().unwrap_or("").to_ascii_lowercase(),
        port,
        path.strip_suffix(".git").unwrap_or(path).into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn origins_match_transports_not_unrelated_hosts_or_ports() -> Result<()> {
        let base = Path::new(".");
        let key = remote_key("https://example.org/team/project.git", base)?;
        for remote in [
            "git@example.org:team/project.git",
            "ssh://git@example.org:22/team/project",
            "https://example.org/team/project/",
        ] {
            assert_eq!(remote_key(remote, base)?, key);
        }
        assert_ne!(remote_key("https://other.org/team/project", base)?, key);
        assert_ne!(
            remote_key("ssh://git@example.org:2222/team/project", base)?,
            key
        );
        Ok(())
    }
}
