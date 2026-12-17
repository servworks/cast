use std::{path::Path, time::Duration};

use crate::server::core::api::RunStatus;
use anyhow::{Context, Result, ensure};
use reqwest::Method;
use serde_json::{Value, json};
use tokio::process::Command;

use crate::client::{
    cli::RunCommand,
    http::{Api, component, print_json, repo_path},
};

pub async fn execute(api: &Api, command: RunCommand) -> Result<u8> {
    let value = match command {
        RunCommand::List { repo, branch, all } => {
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
            api.query(Method::GET, &path, &query, None).await?
        }
        RunCommand::Show { id } => show(api, &id).await?,
        RunCommand::Manifests { id } => {
            api.request(
                Method::GET,
                &format!("runs/{}/manifests", component(&id)?),
                None,
            )
            .await?
        }
        RunCommand::Watch { id, interval } => {
            let mut previous = Value::Null;
            loop {
                let value = show(api, &id).await?;
                let status: RunStatus = serde_json::from_value(value["run"]["status"].clone())
                    .context("invalid run status")?;
                if value != previous {
                    print_json(&value)?;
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
            api.request(
                Method::POST,
                &format!("runs/{}/restart", component(&id)?),
                body,
            )
            .await?
        }
        RunCommand::Cancel { id } => {
            api.request(
                Method::POST,
                &format!("runs/{}/cancel", component(&id)?),
                None,
            )
            .await?
        }
        RunCommand::Compare { from, to } => {
            api.query(
                Method::GET,
                "runs/compare",
                &[("from", component(&from)?), ("to", component(&to)?)],
                None,
            )
            .await?
        }
        RunCommand::Priority { id, priority } => {
            api.request(
                Method::POST,
                &format!("runs/{}/priority", component(&id)?),
                Some(json!({"priority": priority})),
            )
            .await?
        }
        RunCommand::CancelAll { repo } => {
            let body = repo.map(|r| json!({"repo": r}));
            api.request(Method::POST, "runs/cancel-all", body).await?
        }
        RunCommand::Delete { id } => {
            api.request(Method::DELETE, &format!("runs/{}", component(&id)?), None)
                .await?
        }
        RunCommand::Provenance { id } => {
            api.request(
                Method::GET,
                &format!("runs/{}/provenance", component(&id)?),
                None,
            )
            .await?
        }
    };
    print_json(&value)?;
    Ok(0)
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
