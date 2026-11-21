use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use muros::recipes::{Limits, Report, RunContext};
use nix::sys::resource::{Resource, setrlimit};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

const REQUEST_LIMIT: usize = 1024 * 1024;
const REPORT_LIMIT: usize = 2 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    source: String,
    context: RunContext,
    limits: Limits,
    #[serde(default)]
    separate_config: bool,
}

pub fn worker_entry() -> Option<Result<()>> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--lua-worker")) {
        return None;
    }
    Some((|| {
        let request = args.next().context("Lua worker requires a request file")?;
        ensure!(args.next().is_none(), "unexpected Lua worker argument");
        worker(Path::new(&request))
    })())
}

fn worker(path: &Path) -> Result<()> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(REQUEST_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= REQUEST_LIMIT,
        "Lua worker request exceeds 1 MiB"
    );
    let request: Request = serde_json::from_slice(&bytes)?;
    request.limits.validate()?;
    let address_space = (request.limits.memory_bytes as u64).saturating_mul(2) + 64 * 1024 * 1024;
    let cpu_seconds = request.limits.timeout_ms.div_ceil(1000) + 1;
    for (resource, limit) in [
        (Resource::RLIMIT_AS, address_space),
        (Resource::RLIMIT_CPU, cpu_seconds),
        (Resource::RLIMIT_CORE, 0),
        (Resource::RLIMIT_NOFILE, 128),
        (Resource::RLIMIT_FSIZE, 1024 * 1024),
    ] {
        setrlimit(resource, limit, limit)?;
    }
    let config = if request.separate_config {
        "/config"
    } else {
        "/worktree"
    };
    let report = muros::recipes::evaluate_with(
        Path::new(config),
        Path::new("/worktree"),
        &request.source,
        &request.context,
        &request.limits,
    );
    let bytes = serde_json::to_vec(&report)?;
    ensure!(
        bytes.len() <= REPORT_LIMIT,
        "Lua worker report exceeds 2 MiB"
    );
    std::io::stdout().write_all(&bytes)?;
    Ok(())
}

pub fn command(
    worktree: &Path,
    config: Option<&Path>,
    executable: &Path,
    request: &Path,
) -> Result<Command> {
    let worktree = worktree.canonicalize()?;
    let executable = executable.canonicalize()?;
    let request = request.canonicalize()?;
    let mut command = Command::new(muros::eval::executable("bwrap")?);
    command
        .args([
            "--unshare-all",
            "--unshare-user",
            "--die-with-parent",
            "--new-session",
            "--cap-drop",
            "ALL",
            "--ro-bind",
            "/nix/store",
            "/nix/store",
            "--dev",
            "/dev",
            "--tmpfs",
            "/tmp",
            "--ro-bind",
        ])
        .arg(worktree)
        .arg("/worktree")
        .arg("--ro-bind")
        .arg(executable)
        .arg("/muros-worker")
        .arg("--ro-bind")
        .arg(request)
        .arg("/request.json");
    if let Some(config) = config {
        command
            .arg("--ro-bind")
            .arg(config.canonicalize()?)
            .arg("/config");
    }
    command
        .args([
            "--chdir",
            "/worktree",
            "--",
            "/muros-worker",
            "--lua-worker",
            "/request.json",
        ])
        .env_clear()
        .env("HOME", "/tmp")
        .env("LANG", "C.UTF-8");
    Ok(command)
}

pub async fn load(
    worktree: &Path,
    context: RunContext,
    limits: Limits,
    executable: &Path,
) -> Result<Report> {
    load_with(None, worktree, context, limits, executable).await
}

pub async fn load_with(
    config: Option<&Path>,
    worktree: &Path,
    context: RunContext,
    limits: Limits,
    executable: &Path,
) -> Result<Report> {
    let Some(source) = muros::recipes::source_name(config.unwrap_or(worktree))? else {
        return Ok(Report {
            plan: Some(muros::repo_config::RepoConfig::default().snapshot()?),
            diagnostics: Vec::new(),
            error: None,
        });
    };
    limits.validate()?;
    let request = Request {
        source: source.into(),
        context,
        limits,
        separate_config: config.is_some(),
    };
    let bytes = serde_json::to_vec(&request)?;
    ensure!(
        bytes.len() <= REQUEST_LIMIT,
        "Lua worker request exceeds 1 MiB"
    );
    let mut input = tempfile::NamedTempFile::new()?;
    input.write_all(&bytes)?;
    input.flush()?;
    let mut command = command(worktree, config, executable, input.path())?;
    let output = muros::process::output(
        &mut command,
        Duration::from_millis(request.limits.timeout_ms + 1000),
        REPORT_LIMIT,
    )
    .await?;
    ensure!(
        output.status.success(),
        "Lua worker exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let mut report: Report =
        serde_json::from_slice(&output.stdout).context("invalid Lua worker report")?;
    if report.error.is_none() {
        let checked = report.config().and_then(|config| {
            config.validate()?;
            config.validate_source()
        });
        if let Err(error) = checked {
            report.error = Some(format!("{error:#}"));
        }
    }
    Ok(report)
}

pub async fn check(worktree: PathBuf, branch: String, default_branch: String) -> Result<Report> {
    let git = muros::git::Git::default();
    let mut context = RunContext {
        branch,
        default_branch,
        commit: git.head(&worktree).await?,
        event: "check".into(),
        ..Default::default()
    };
    context.changes(git.changed_files(&worktree).await?);
    load(
        &worktree,
        context,
        Limits::default(),
        &std::env::current_exe()?,
    )
    .await
}
