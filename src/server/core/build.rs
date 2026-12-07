use std::{collections::BTreeMap, path::PathBuf, process::ExitStatus, time::Duration};

use anyhow::{Context, Result, ensure};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    sync::{mpsc, watch},
    time::Instant,
};

use crate::server::core::{eval::validate_store_path, process::Process};

pub mod observation;

pub struct BuildSettings {
    pub machines: PathBuf,
    pub out_link: Option<PathBuf>,
    pub timeout: Duration,
    pub max_silent_time: Duration,
    pub extra_substituters: Vec<String>,
}

pub fn command(drv: &str, settings: &BuildSettings, substitute_only: bool) -> Result<Command> {
    validate_store_path(drv)?;
    ensure!(
        drv.ends_with(".drv"),
        "build installable must be a derivation"
    );
    ensure!(
        settings.machines.is_absolute(),
        "machines file must be absolute"
    );
    ensure!(
        !settings.timeout.is_zero() && !settings.max_silent_time.is_zero(),
        "build timeouts must be positive"
    );
    let mut command = Command::new("nix");
    command
        .args([
            "--extra-experimental-features",
            "nix-command flakes",
            "build",
            "--no-link",
            "--json",
            "--log-format",
            "raw-with-logs",
            "--max-jobs",
            "0",
            "--max-silent-time",
        ])
        .arg(settings.max_silent_time.as_secs().max(1).to_string())
        .arg("--timeout")
        .arg(settings.timeout.as_secs().max(1).to_string())
        .arg("--builders")
        .arg(if substitute_only {
            String::new()
        } else {
            format!(
                "@{}",
                settings
                    .machines
                    .to_str()
                    .context("machines path is not UTF-8")?
            )
        })
        .args([
            "--option",
            "builders-use-substitutes",
            "true",
            "--option",
            "accept-flake-config",
            "false",
            "--option",
            "system",
            "muros-controller",
            "--option",
            "extra-platforms",
            "",
        ]);
    if !substitute_only {
        command.arg("--fallback");
    }
    if !settings.extra_substituters.is_empty() {
        command.args([
            "--option",
            "extra-substituters",
            &settings.extra_substituters.join(" "),
        ]);
    }
    if let Some(root) = &settings.out_link {
        ensure!(root.is_absolute(), "build root must be absolute");
        command.arg("--out-link").arg(root);
    }
    command.arg(format!("{drv}^*")).env("NIX_REMOTE", "daemon");
    Ok(command)
}

#[derive(Debug)]
pub struct BuildResult {
    pub status: ExitStatus,
    pub outputs: Vec<String>,
    pub named_outputs: BTreeMap<String, String>,
    pub diagnostic: String,
    pub observations_complete: bool,
}

impl BuildResult {
    pub fn retryable(&self) -> bool {
        self.status.code() == Some(1) && infrastructure_error(&self.diagnostic)
    }
}

pub fn infrastructure_error(diagnostic: &str) -> bool {
    [
        "unexpected end-of-file",
        "error: unable to download",
        "Connection reset by peer",
        "Connection refused",
        "Connection timed out",
        "Temporary failure in name resolution",
        "SSL connection",
        "writing to file: Broken pipe",
    ]
    .iter()
    .any(|marker| diagnostic.contains(marker))
}

pub async fn run(
    command: Command,
    settings: &BuildSettings,
    events: mpsc::Sender<Vec<u8>>,
    cancelled: watch::Receiver<bool>,
) -> Result<BuildResult> {
    run_inner(command, settings, events, cancelled, None).await
}

pub async fn run_observed(
    mut command: Command,
    settings: &BuildSettings,
    events: mpsc::Sender<Vec<u8>>,
    cancelled: watch::Receiver<bool>,
    observations: mpsc::Sender<observation::Observation>,
) -> Result<BuildResult> {
    let observer = observation::Observer::new()?;
    command
        .args(["--option", "json-log-path"])
        .arg(observer.path());
    run_inner(
        command,
        settings,
        events,
        cancelled,
        Some((observer, observations)),
    )
    .await
}

async fn run_inner(
    mut command: Command,
    settings: &BuildSettings,
    events: mpsc::Sender<Vec<u8>>,
    mut cancelled: watch::Receiver<bool>,
    observer: Option<(
        observation::Observer,
        mpsc::Sender<observation::Observation>,
    )>,
) -> Result<BuildResult> {
    ensure!(!*cancelled.borrow(), "build cancelled before starting");
    let mut process = Process::spawn(&mut command)?;
    let mut collection =
        observer.map(|(observer, sender)| observer.start(process.child.id().unwrap(), sender));
    let mut collection_result = None;
    let mut drain_deadline = None;
    let mut stdout = process.child.stdout.take().context("build stdout")?;
    let mut stderr = process.child.stderr.take().context("build stderr")?;
    let deadline = Instant::now() + settings.timeout;
    let mut silent = Instant::now() + settings.max_silent_time;
    let mut out = [0; 8192];
    let mut err = [0; 8192];
    let mut output = Vec::new();
    let mut diagnostic = Vec::new();
    let mut out_open = true;
    let mut err_open = true;
    let mut status = None;
    let result = async {
        loop {
            if !out_open && !err_open && status.is_some() {
                if collection.is_none() || collection_result.is_some() { break; }
                drain_deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(2));
            }
            let bytes = tokio::select! {
                biased;
                changed = cancelled.changed() => { let _ = changed; anyhow::bail!("build cancelled"); }
                _ = tokio::time::sleep_until(deadline) => anyhow::bail!("build timed out"),
                _ = tokio::time::sleep_until(silent) => anyhow::bail!("build exceeded max silent time"),
                _ = tokio::time::sleep_until(drain_deadline.unwrap_or(deadline)), if drain_deadline.is_some() => {
                    collection_result = Some(Err(anyhow::anyhow!("Nix activity stream did not finish; use a controller Nix with json-log-path support")));
                    None
                }
                result = async { collection.as_mut().unwrap().result().await }, if collection.is_some() && collection_result.is_none() => {
                    collection_result = Some(result);
                    None
                }
                result = process.child.wait(), if status.is_none() => { status = Some(result?); None }
                result = stdout.read(&mut out), if out_open => {
                    let count = result?; out_open = count != 0;
                    ensure!(output.len() + count <= 1024 * 1024, "build output paths exceed 1 MiB");
                    output.extend_from_slice(&out[..count]);
                    (count != 0).then(|| out[..count].to_vec())
                }
                result = stderr.read(&mut err), if err_open => {
                    let count = result?; err_open = count != 0;
                    diagnostic.extend_from_slice(&err[..count]);
                    let excess = diagnostic.len().saturating_sub(65536);
                    diagnostic.drain(..excess);
                    (count != 0).then(|| err[..count].to_vec())
                }
            };
            if let Some(bytes) = bytes {
                tokio::select! {
                    biased;
                    _ = cancelled.changed() => anyhow::bail!("build cancelled"),
                    _ = tokio::time::sleep_until(deadline) => anyhow::bail!("build timed out"),
                    result = events.send(bytes) => result.context("build log receiver closed")?,
                }
                silent = Instant::now() + settings.max_silent_time;
            }
        }
        let status = status.context("build did not exit")?;
        let observations_complete = matches!(collection_result, Some(Ok(())));
        if status.success() && collection.is_some() {
            collection_result.context("missing Nix activity stream")??;
        } else if let Some(Err(error)) = collection_result {
            diagnostic.extend_from_slice(format!("\n[muros: incomplete execution observations: {error:#}]\n").as_bytes());
        }
        let named_outputs = if status.success() { parse_outputs(&output)? } else { BTreeMap::new() };
        let outputs = named_outputs.values().cloned().collect();
        Ok(BuildResult { status, outputs, named_outputs, diagnostic: String::from_utf8_lossy(&diagnostic).into_owned(), observations_complete })
    }.await;
    if result.is_err() {
        process.kill_group();
        let _ = process.child.wait().await;
    }
    result
}

fn parse_outputs(bytes: &[u8]) -> Result<BTreeMap<String, String>> {
    #[derive(serde::Deserialize)]
    struct Realized {
        outputs: BTreeMap<String, String>,
    }
    let mut results: Vec<Realized> = serde_json::from_slice(bytes)?;
    ensure!(
        results.len() == 1,
        "build must realize exactly one derivation"
    );
    let outputs = results.remove(0).outputs;
    ensure!(
        !outputs.is_empty(),
        "successful build returned no output paths"
    );
    for path in outputs.values() {
        validate_store_path(path)?;
    }
    Ok(outputs)
}

#[cfg(test)]
mod tests {
    use super::*;
    const DRV: &str = "/nix/store/00000000000000000000000000000000-test.drv";
    const OUT: &str = "/nix/store/11111111111111111111111111111111-test";

    fn settings() -> BuildSettings {
        BuildSettings {
            machines: "/tmp/machines".into(),
            out_link: None,
            timeout: Duration::from_secs(5),
            max_silent_time: Duration::from_secs(2),
            extra_substituters: vec![],
        }
    }

    #[test]
    fn commands_never_build_locally_or_fallback_for_cached_jobs() -> Result<()> {
        for substitute_only in [false, true] {
            let command = command(DRV, &settings(), substitute_only)?;
            let args: Vec<_> = command
                .as_std()
                .get_args()
                .map(|arg| arg.to_string_lossy())
                .collect();
            assert!(args.windows(2).any(|pair| pair == ["--max-jobs", "0"]));
            assert!(
                args.windows(2)
                    .any(|arguments| arguments == ["--log-format", "raw-with-logs"])
            );
            assert!(args.windows(2).any(|pair| pair
                == [
                    "--builders",
                    if substitute_only {
                        ""
                    } else {
                        "@/tmp/machines"
                    }
                ]));
            assert_eq!(args.last().unwrap(), &format!("{DRV}^*"));
            assert_eq!(args.iter().any(|arg| arg == "--fallback"), !substitute_only);
        }
        assert!(command("/tmp/test.drv", &settings(), false).is_err());
        Ok(())
    }

    async fn test_run(
        command: Command,
        settings: &BuildSettings,
        cancel: watch::Receiver<bool>,
    ) -> Result<BuildResult> {
        let (sender, mut receiver) = mpsc::channel(2);
        let drain = tokio::spawn(async move { while receiver.recv().await.is_some() {} });
        let result = run(command, settings, sender, cancel).await;
        drain.await?;
        result
    }

    #[tokio::test]
    async fn streams_outputs_and_classifies_only_infrastructure_errors() -> Result<()> {
        let (_cancel, receiver) = watch::channel(false);
        let mut command = Command::new("sh");
        command.args([
            "-c",
            &format!(
                "printf '%s\\n' '[{{\"outputs\":{{\"out\":\"{OUT}\"}}}}]'; printf 'log\\n' >&2"
            ),
        ]);
        let result = test_run(command, &settings(), receiver.clone()).await?;
        assert_eq!(result.outputs, [OUT]);
        assert_eq!(result.named_outputs.get("out").unwrap(), OUT);
        assert_eq!(result.diagnostic, "log\n");
        assert!(!result.retryable());
        for (code, retry) in [(1, true), (100, false)] {
            let mut command = Command::new("sh");
            command.args([
                "-c",
                &format!("printf 'Connection reset by peer' >&2; exit {code}"),
            ]);
            assert_eq!(
                test_run(command, &settings(), receiver.clone())
                    .await?
                    .retryable(),
                retry
            );
        }
        Ok(())
    }

    #[test]
    fn named_realized_outputs_do_not_guess_primary_from_path_order() -> Result<()> {
        let outputs = parse_outputs(
            serde_json::to_string(&serde_json::json!([
                {"outputs": {"dev": DRV, "out": OUT}}
            ]))?
            .as_bytes(),
        )?;
        assert_eq!(outputs["out"], OUT);
        assert!(parse_outputs(b"[]").is_err());
        assert!(parse_outputs(b"[{\"outputs\":{}}]").is_err());
        assert!(parse_outputs(b"[{\"outputs\":{\"out\":\"/tmp/bad\"}}]").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn silence_and_cancellation_kill_descendants() -> Result<()> {
        let root = tempfile::tempdir()?;
        for cancel in [false, true] {
            let sentinel = root
                .path()
                .join(if cancel { "cancelled" } else { "silent" });
            let mut command = Command::new("sh");
            command
                .args(["-c", "(sleep 1; touch \"$1\") & wait", "sh"])
                .arg(&sentinel);
            let mut settings = settings();
            settings.max_silent_time = Duration::from_millis(100);
            let (sender, receiver) = watch::channel(false);
            let trigger = tokio::spawn(async move {
                if cancel {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    sender.send(true).unwrap();
                } else {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            });
            let error = test_run(command, &settings, receiver).await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(if cancel { "cancelled" } else { "silent" }),
                "{error}"
            );
            tokio::time::sleep(Duration::from_millis(1100)).await;
            assert!(!sentinel.exists());
            trigger.abort();
        }
        Ok(())
    }

    #[tokio::test]
    async fn overall_deadline_survives_active_output_and_log_backpressure() -> Result<()> {
        let (_cancel, receiver) = watch::channel(false);
        let mut settings = settings();
        settings.timeout = Duration::from_millis(120);
        for stalled_reader in [false, true] {
            let mut command = Command::new("sh");
            command.args(["-c", "while :; do printf heartbeat >&2; sleep 0.01; done"]);
            let error = if stalled_reader {
                let (sender, _undrained) = mpsc::channel(1);
                run(command, &settings, sender, receiver.clone())
                    .await
                    .unwrap_err()
            } else {
                test_run(command, &settings, receiver.clone())
                    .await
                    .unwrap_err()
            };
            assert!(error.to_string().contains("timed out"), "{error}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn slow_log_consumer_does_not_count_as_build_silence() -> Result<()> {
        let (_cancel, receiver) = watch::channel(false);
        let mut settings = settings();
        settings.max_silent_time = Duration::from_millis(150);
        let mut command = Command::new("sh");
        command.args([
            "-c",
            &format!(
                "for i in 1 2 3 4 5 6; do printf tick >&2; sleep 0.05; done; printf '%s\\n' '[{{\"outputs\":{{\"out\":\"{OUT}\"}}}}]'"
            ),
        ]);
        let (sender, mut logs) = mpsc::channel(1);
        let drain = tokio::spawn(async move {
            while logs.recv().await.is_some() {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        });
        let result = run(command, &settings, sender, receiver).await?;
        drain.await?;
        assert!(result.status.success());
        Ok(())
    }

    #[tokio::test]
    async fn pre_cancelled_build_never_spawns() -> Result<()> {
        let root = tempfile::tempdir()?;
        let sentinel = root.path().join("spawned");
        let (_cancel, receiver) = watch::channel(true);
        let mut command = Command::new("touch");
        command.arg(&sentinel);
        let error = test_run(command, &settings(), receiver).await.unwrap_err();
        assert!(error.to_string().contains("before starting"));
        assert!(!sentinel.exists());
        Ok(())
    }
}
