use std::{
    collections::BTreeMap,
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, BufReader},
    process::Command,
    sync::mpsc,
};

use crate::server::core::{
    api::CacheStatus, cgroup::Cgroup, process::Process, repo_config::RepoConfig,
};

const LINE_LIMIT: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvalJob {
    pub attr: String,
    #[serde(default)]
    pub attr_path: Vec<String>,
    pub system: Option<String>,
    pub drv_path: Option<String>,
    #[serde(default)]
    pub outputs: BTreeMap<String, Option<String>>,
    pub cache_status: Option<CacheStatus>,
    pub error: Option<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub extra_value: ExecutionRequirements,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ExecutionRequirements {
    pub required_system_features: std::collections::BTreeSet<String>,
}

impl EvalJob {
    pub fn parse(line: &[u8]) -> Result<Self> {
        let job: Self = serde_json::from_slice(line).context("invalid nix-eval-jobs JSON")?;
        if job.error.is_none() {
            let drv = job
                .drv_path
                .as_deref()
                .context("eval job missing derivation")?;
            validate_store_path(drv)?;
            ensure!(drv.ends_with(".drv"), "eval job is not a derivation");
            ensure!(
                job.system.as_ref().is_some_and(|s| !s.is_empty()),
                "eval job missing system"
            );
            ensure!(job.cache_status.is_some(), "eval job missing cache status");
            ensure!(!job.outputs.is_empty(), "eval job has no outputs");
            for output in job.outputs.values().flatten() {
                validate_store_path(output)?;
            }
        }
        Ok(job)
    }
}

pub fn validate_store_path(path: &str) -> Result<()> {
    let name = path
        .strip_prefix("/nix/store/")
        .context("not a Nix store path")?;
    ensure!(
        name.is_ascii()
            && name.len() > 33
            && name.as_bytes()[32] == b'-'
            && name[..32]
                .bytes()
                .all(|c| b"0123456789abcdfghijklmnpqrsvwxyz".contains(&c))
            && name[33..]
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"+-._?=".contains(&c)),
        "invalid Nix store path"
    );
    Ok(())
}

pub enum EvalEvent {
    Job(EvalJob),
    Diagnostic(Vec<u8>),
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ProcfsMode {
    #[default]
    Private,
    ParentReadOnly,
}

fn sandbox_options(procfs: ProcfsMode) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "--unshare-all",
        "--unshare-user",
        "--share-net",
        "--die-with-parent",
        "--ro-bind",
        "/nix/store",
        "/nix/store",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
    ]
    .map(Into::into)
    .into();
    args.extend(
        match procfs {
            ProcfsMode::Private => &["--proc", "/proc"][..],
            ProcfsMode::ParentReadOnly => &["--ro-bind", "/proc", "/proc"][..],
        }
        .iter()
        .map(OsString::from),
    );
    args
}

#[derive(Clone)]
pub struct EvalSettings {
    pub revision: String,
    pub workers: usize,
    pub max_memory_size: u64,
    pub sandbox: bool,
    pub procfs: ProcfsMode,
    pub timeout: Duration,
    pub gc_roots: PathBuf,
    pub netrc_file: Option<PathBuf>,
    pub substituters: Vec<String>,
    pub trusted_public_keys: Vec<String>,
    pub lock_override: Option<PathBuf>,
}

pub fn executable(name: &str) -> Result<PathBuf> {
    for directory in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        let path = directory.join(name);
        if path.is_file() {
            return Ok(path.canonicalize()?);
        }
    }
    anyhow::bail!("{name} is not in PATH")
}

struct Prepared {
    worktree: PathBuf,
    lock: PathBuf,
    args: Vec<OsString>,
    reference: String,
}

fn prepare(
    worktree: &Path,
    config: &RepoConfig,
    settings: &EvalSettings,
    cgroup: Option<&Cgroup>,
    writable: Option<&Path>,
) -> Result<Prepared> {
    config.validate()?;
    ensure!(
        settings.workers > 0 && settings.max_memory_size > 0,
        "evaluation limits must be positive"
    );
    ensure!(
        !settings.sandbox || cgroup.is_some(),
        "sandboxed evaluation requires a delegated memory cgroup"
    );
    let worktree = worktree.canonicalize()?;
    let flake = worktree
        .join(&config.flake_dir)
        .canonicalize()
        .context("locating repository flake")?;
    ensure!(
        flake.starts_with(&worktree),
        "flake directory escapes worktree through a symlink"
    );
    let lock = flake.join(&config.lock_file);
    if lock.exists() {
        ensure!(
            lock.canonicalize()?.starts_with(&worktree),
            "lock file escapes worktree"
        );
    }
    let mut args: Vec<OsString> = Vec::new();
    if settings.sandbox {
        args.push(executable("bwrap")?.into_os_string());
        args.extend(sandbox_options(settings.procfs));
        for (flag, source, target) in [
            ("--ro-bind", worktree.as_path(), worktree.as_path()),
            (
                "--bind",
                settings.gc_roots.as_path(),
                settings.gc_roots.as_path(),
            ),
            (
                "--ro-bind",
                Path::new("/nix/var/nix/daemon-socket/socket"),
                Path::new("/nix/var/nix/daemon-socket/socket"),
            ),
        ] {
            args.extend([flag.into(), source.into(), target.into()]);
        }
        if let Some(directory) = writable {
            args.extend(["--bind".into(), directory.into(), directory.into()]);
        }
        if let Some(lock) = &settings.lock_override {
            args.extend(["--ro-bind".into(), lock.into(), lock.into()]);
        }
        for name in [
            "/etc/resolv.conf",
            "/etc/hosts",
            "/etc/nsswitch.conf",
            "/etc/passwd",
            "/etc/group",
            "/etc/ssl/certs/ca-certificates.crt",
        ] {
            let path = Path::new(name);
            if path.exists() {
                args.extend([
                    "--ro-bind".into(),
                    path.canonicalize()?.into_os_string(),
                    name.into(),
                ]);
            }
        }
        if let Some(netrc) = &settings.netrc_file {
            args.extend([
                "--ro-bind".into(),
                netrc.clone().into_os_string(),
                "/tmp/.netrc".into(),
            ]);
        }
        args.extend([
            "--chdir".into(),
            worktree.clone().into_os_string(),
            "--".into(),
        ]);
    }
    crate::server::core::git::validate_object_id(&settings.revision)?;
    let mut reference = url::Url::from_directory_path(&worktree)
        .map_err(|_| anyhow::anyhow!("invalid flake path"))?;
    reference
        .query_pairs_mut()
        .append_pair("ref", "HEAD")
        .append_pair("rev", &settings.revision)
        .append_pair("shallow", "1");
    if flake != worktree {
        reference.query_pairs_mut().append_pair(
            "dir",
            flake
                .strip_prefix(&worktree)?
                .to_str()
                .context("flake directory is not UTF-8")?,
        );
    }
    reference.set_fragment(config.attribute.as_deref());
    let reference = reference.as_str().replacen("file:", "git+file:", 1);
    Ok(Prepared {
        worktree,
        lock,
        args,
        reference,
    })
}

fn wrap(args: Vec<OsString>, worktree: &Path, cgroup: Option<&Cgroup>) -> Result<Command> {
    let mut command = if let Some(group) = cgroup {
        let mut command = Command::new(executable("sh")?);
        command
            .args([
                "-ec",
                "printf '%s' \"$$\" > \"$1/cgroup.procs\"; shift; exec \"$@\"",
                "muros-eval",
            ])
            .arg(group.path())
            .args(args);
        command
    } else {
        let mut command = Command::new(&args[0]);
        command.args(&args[1..]);
        command
    };
    command
        .env_clear()
        .current_dir(worktree)
        .env("HOME", "/tmp")
        .env("NIX_REMOTE", "daemon")
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("NIX_SSL_CERT_FILE", "/etc/ssl/certs/ca-certificates.crt");
    Ok(command)
}

fn reference_lock(
    prepared: &Prepared,
    config: &RepoConfig,
    settings: &EvalSettings,
) -> Option<PathBuf> {
    settings
        .lock_override
        .clone()
        .or_else(|| (config.lock_file != Path::new("flake.lock")).then(|| prepared.lock.clone()))
}

pub fn metadata_command(
    worktree: &Path,
    config: &RepoConfig,
    settings: &EvalSettings,
    cgroup: Option<&Cgroup>,
    reference: &str,
) -> Result<Command> {
    ensure!(
        reference.contains(':')
            && !reference
                .chars()
                .any(|character| character.is_whitespace() || character.is_control()),
        "invalid flake reference {reference:?}"
    );
    let mut plan = config.clone();
    plan.attribute = None;
    plan.recipes = None;
    plan.jobs = None;
    let prepared = prepare(worktree, &plan, settings, cgroup, None)?;
    let mut args = prepared.args.clone();
    args.extend([
        executable("nix")?.into_os_string(),
        "--extra-experimental-features".into(),
        "nix-command flakes".into(),
        "--option".into(),
        "accept-flake-config".into(),
        "false".into(),
        "flake".into(),
        "metadata".into(),
        "--json".into(),
        "--no-write-lock-file".into(),
        reference.into(),
    ]);
    wrap(args, &prepared.worktree, cgroup)
}

pub fn lock_command(
    worktree: &Path,
    config: &RepoConfig,
    settings: &EvalSettings,
    cgroup: Option<&Cgroup>,
    output: &Path,
) -> Result<Command> {
    let directory = output.parent().context("lock output has no directory")?;
    let prepared = prepare(worktree, config, settings, cgroup, Some(directory))?;
    let mut args = prepared.args.clone();
    let reference = prepared
        .reference
        .split('#')
        .next()
        .unwrap_or_default()
        .to_owned();
    args.extend([
        executable("nix")?.into_os_string(),
        "--extra-experimental-features".into(),
        "nix-command flakes".into(),
        "--option".into(),
        "accept-flake-config".into(),
        "false".into(),
        "--option".into(),
        "substituters".into(),
        settings.substituters.join(" ").into(),
        "--option".into(),
        "trusted-public-keys".into(),
        settings.trusted_public_keys.join(" ").into(),
        "flake".into(),
        "lock".into(),
        reference.into(),
        "--output-lock-file".into(),
        output.into(),
    ]);
    if let Some(lock) = reference_lock(&prepared, config, settings)
        && lock.exists()
    {
        args.extend(["--reference-lock-file".into(), lock.into_os_string()]);
    }
    wrap(args, &prepared.worktree, cgroup)
}

pub fn env_command(
    worktree: &Path,
    config: &RepoConfig,
    settings: &EvalSettings,
    cgroup: Option<&Cgroup>,
    select: &str,
    flake: bool,
) -> Result<Command> {
    let mut plan = config.clone();
    plan.attribute = None;
    plan.recipes = None;
    plan.jobs = None;
    let prepared = prepare(worktree, &plan, settings, cgroup, None)?;
    let reference = prepared.reference.clone();
    let mut args = prepared.args.clone();
    args.push(executable("nix-eval-jobs")?.into_os_string());
    if flake {
        args.extend([
            "--flake".into(),
            reference.into(),
            "--select".into(),
            select.into(),
        ]);
    } else {
        args.extend([
            "--expr".into(),
            crate::server::core::envs::standalone(select).into(),
        ]);
    }
    args.extend(common_options(settings));
    if flake && let Some(lock) = reference_lock(&prepared, &plan, settings) {
        args.extend(["--reference-lock-file".into(), lock.into_os_string()]);
    }
    wrap(args, &prepared.worktree, cgroup)
}

fn common_options(settings: &EvalSettings) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "--check-cache-status".into(),
        "--force-recurse".into(),
        "--workers".into(),
        settings.workers.to_string().into(),
        "--max-memory-size".into(),
        settings.max_memory_size.to_string().into(),
        "--gc-roots-dir".into(),
        settings.gc_roots.clone().into_os_string(),
    ];
    for (name, value) in [
        (
            "extra-experimental-features",
            "nix-command flakes".to_owned(),
        ),
        ("accept-flake-config", "false".into()),
        ("max-jobs", "0".into()),
        ("allow-import-from-derivation", "false".into()),
        ("builders", String::new()),
        ("substituters", settings.substituters.join(" ")),
        (
            "trusted-public-keys",
            settings.trusted_public_keys.join(" "),
        ),
    ] {
        args.extend(["--option".into(), name.into(), value.into()]);
    }
    args
}

pub fn command(
    worktree: &Path,
    config: &RepoConfig,
    settings: &EvalSettings,
    cgroup: Option<&Cgroup>,
) -> Result<Command> {
    let prepared = prepare(worktree, config, settings, cgroup, None)?;
    let mut args = prepared.args.clone();
    args.push(executable("nix-eval-jobs")?.into_os_string());
    args.extend([
        "--flake".into(),
        prepared.reference.clone().into(),
        "--check-cache-status".into(),
        "--force-recurse".into(),
        "--apply".into(),
        "d: { requiredSystemFeatures = d.requiredSystemFeatures or []; }".into(),
        "--workers".into(),
        settings.workers.to_string().into(),
        "--max-memory-size".into(),
        settings.max_memory_size.to_string().into(),
        "--gc-roots-dir".into(),
        settings.gc_roots.clone().into_os_string(),
        "--option".into(),
        "extra-experimental-features".into(),
        "nix-command flakes".into(),
        "--option".into(),
        "accept-flake-config".into(),
        "false".into(),
        "--option".into(),
        "max-jobs".into(),
        "0".into(),
        "--option".into(),
        "allow-import-from-derivation".into(),
        "false".into(),
        "--option".into(),
        "builders".into(),
        "".into(),
    ]);
    if let Some(expression) = config.discovery_expression() {
        args.extend(["--select".into(), expression.into()]);
    }
    args.extend([
        "--option".into(),
        "substituters".into(),
        settings.substituters.join(" ").into(),
        "--option".into(),
        "trusted-public-keys".into(),
        settings.trusted_public_keys.join(" ").into(),
    ]);
    if let Some(lock) = reference_lock(&prepared, config, settings) {
        args.extend(["--reference-lock-file".into(), lock.into_os_string()]);
    }
    wrap(args, &prepared.worktree, cgroup)
}

pub async fn read_line(
    reader: &mut (impl AsyncBufRead + Unpin),
    limit: usize,
) -> Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok((!line.is_empty()).then_some(line));
        }
        let end = available.iter().position(|&b| b == b'\n');
        let count = end.map_or(available.len(), |at| at + 1);
        ensure!(
            line.len() + count <= limit,
            "evaluator JSON line exceeds {limit} bytes"
        );
        line.extend_from_slice(&available[..count]);
        reader.consume(count);
        if end.is_some() {
            return Ok(Some(line));
        }
    }
}

pub async fn run(
    mut command: Command,
    timeout: Duration,
    events: mpsc::Sender<EvalEvent>,
    cgroup: Option<&Cgroup>,
) -> Result<()> {
    let mut process = Process::spawn(&mut command)?;
    let stdout = process.child.stdout.take().context("evaluator stdout")?;
    let mut stderr = process.child.stderr.take().context("evaluator stderr")?;
    let stream = async {
        let mut reader = BufReader::new(stdout);
        while let Some(line) = read_line(&mut reader, LINE_LIMIT).await? {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            events
                .send(EvalEvent::Job(EvalJob::parse(&line)?))
                .await
                .context("eval receiver closed")?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let diagnostics = async {
        let mut buffer = [0; 8192];
        loop {
            let length = stderr.read(&mut buffer).await?;
            if length == 0 {
                break;
            }
            events
                .send(EvalEvent::Diagnostic(buffer[..length].to_vec()))
                .await
                .context("eval receiver closed")?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let result = tokio::time::timeout(timeout, async {
        let (_, _, status) = tokio::try_join!(stream, diagnostics, async {
            Ok::<_, anyhow::Error>(process.child.wait().await?)
        })?;
        ensure!(status.success(), "nix-eval-jobs exited with {status}");
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("evaluation timed out")
    .and_then(|result| result);
    if let Some(group) = cgroup {
        ensure!(
            !group.oom_killed()?,
            "evaluation exhausted its memory cgroup (permanent failure)"
        );
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_modes_require_user_and_pid_isolation() {
        assert_eq!(ProcfsMode::default(), ProcfsMode::Private);
        for mode in [ProcfsMode::Private, ProcfsMode::ParentReadOnly] {
            let args = sandbox_options(mode);
            assert!(args.contains(&"--unshare-all".into()));
            assert!(args.contains(&"--unshare-user".into()));
            assert!(!args.contains(&"--unshare-user-try".into()));
            assert!(!args.contains(&"--share-pid".into()));
            assert_eq!(args.contains(&"--proc".into()), mode == ProcfsMode::Private);
            match mode {
                ProcfsMode::Private => assert!(args.ends_with(&["--proc".into(), "/proc".into()])),
                ProcfsMode::ParentReadOnly => {
                    assert!(args.ends_with(&["--ro-bind".into(), "/proc".into(), "/proc".into()]))
                }
            }
        }
    }

    #[tokio::test]
    async fn bounded_lines_preserve_partial_final_record() -> Result<()> {
        let mut reader = BufReader::with_capacity(2, &b"one\ntwo"[..]);
        assert_eq!(read_line(&mut reader, 4).await?, Some(b"one\n".to_vec()));
        assert_eq!(read_line(&mut reader, 4).await?, Some(b"two".to_vec()));
        assert_eq!(read_line(&mut reader, 4).await?, None);
        assert!(
            read_line(&mut BufReader::new(&b"too long"[..]), 4)
                .await
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn requires_known_cache_status_and_preserves_eval_errors() -> Result<()> {
        let job = EvalJob::parse(br#"{"attr":"bad","error":"broken","warnings":["warning"]}"#)?;
        assert_eq!(job.error.as_deref(), Some("broken"));
        assert_eq!(job.warnings, ["warning"]);
        assert!(EvalJob::parse(br#"{"attr":"missing"}"#).is_err());
        assert!(validate_store_path("/etc/passwd").is_err());
        assert!(validate_store_path(&format!("/nix/store/{}-invalid", "é".repeat(32))).is_err());
        assert!(
            validate_store_path("/nix/store/00000000000000000000000000000000-a/../../secret")
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn rejects_flake_and_lock_symlinks_outside_checkout() -> Result<()> {
        let root = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let settings = EvalSettings {
            revision: "a".repeat(40),
            workers: 1,
            max_memory_size: 128,
            sandbox: false,
            procfs: ProcfsMode::Private,
            timeout: Duration::from_secs(30),
            gc_roots: root.path().join("roots"),
            netrc_file: None,
            substituters: vec![],
            trusted_public_keys: vec![],
            lock_override: None,
        };
        std::os::unix::fs::symlink(outside.path(), root.path().join("flake"))?;
        let config = RepoConfig {
            flake_dir: "flake".into(),
            ..Default::default()
        };
        let error = command(root.path(), &config, &settings, None).unwrap_err();
        assert!(error.to_string().contains("escapes worktree"));
        std::fs::write(outside.path().join("lock"), "{}")?;
        std::os::unix::fs::symlink(outside.path().join("lock"), root.path().join("flake.lock"))?;
        let error = command(root.path(), &RepoConfig::default(), &settings, None).unwrap_err();
        assert!(error.to_string().contains("lock file escapes"));
        Ok(())
    }
}
