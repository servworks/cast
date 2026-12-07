use std::{
    process::{ExitStatus, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
};

pub struct Process {
    pub child: Child,
    group: Pid,
}

impl Process {
    pub fn spawn(command: &mut Command) -> Result<Self> {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        let child = command.spawn().context("spawning subprocess")?;
        let group = Pid::from_raw(child.id().context("subprocess has no PID")? as i32);
        Ok(Self { child, group })
    }

    pub fn kill_group(&self) {
        let _ = killpg(self.group, Signal::SIGKILL);
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.kill_group();
    }
}

pub struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

async fn read_bounded(reader: impl AsyncRead + Unpin, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(
        bytes.len() <= limit,
        "subprocess output exceeded {limit} bytes"
    );
    Ok(bytes)
}

pub async fn output(command: &mut Command, timeout: Duration, limit: usize) -> Result<Output> {
    let mut process = Process::spawn(command)?;
    let stdout = process.child.stdout.take().context("missing stdout")?;
    let stderr = process.child.stderr.take().context("missing stderr")?;
    let result = tokio::time::timeout(timeout, async {
        tokio::try_join!(
            read_bounded(stdout, limit),
            read_bounded(stderr, limit),
            async { Ok::<_, anyhow::Error>(process.child.wait().await?) }
        )
    })
    .await
    .context("subprocess timed out")??;
    Ok(Output {
        stdout: result.0,
        stderr: result.1,
        status: result.2,
    })
}

pub async fn prefix(
    command: &mut Command,
    timeout: Duration,
    limit: usize,
) -> Result<(Output, bool)> {
    let mut process = Process::spawn(command)?;
    let stdout = process.child.stdout.take().context("missing stdout")?;
    let stderr = process.child.stderr.take().context("missing stderr")?;
    tokio::time::timeout(timeout, async {
        let diagnostics = tokio::spawn(read_bounded(stderr, 64 * 1024));
        let mut bytes = Vec::new();
        stdout
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
        let complete = bytes.len() <= limit;
        if !complete {
            process.kill_group();
            bytes.truncate(limit);
        }
        let status = process.child.wait().await?;
        let stderr = diagnostics.await?.unwrap_or_default();
        Ok((
            Output {
                stdout: bytes,
                stderr,
                status,
            },
            complete,
        ))
    })
    .await
    .context("subprocess timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn prefixes_stop_reading_and_kill_at_the_limit() -> Result<()> {
        let (output, complete) = prefix(
            Command::new("sh").args(["-c", "while :; do printf 1234567890; done"]),
            Duration::from_secs(5),
            25,
        )
        .await?;
        assert!(!complete);
        assert_eq!(output.stdout, b"1234567890123456789012345");
        let (output, complete) = prefix(
            Command::new("printf").arg("short"),
            Duration::from_secs(5),
            25,
        )
        .await?;
        assert!(complete && output.status.success());
        assert_eq!(output.stdout, b"short");
        Ok(())
    }

    #[tokio::test]
    async fn captures_both_streams_and_rejects_unbounded_output() -> Result<()> {
        let output = output(
            Command::new("sh").args(["-c", "printf hello; printf warning >&2"]),
            Duration::from_secs(5),
            100,
        )
        .await?;
        assert!(output.status.success());
        assert_eq!(output.stdout, b"hello");
        assert_eq!(output.stderr, b"warning");
        assert!(
            super::output(
                Command::new("sh").args(["-c", "while :; do printf 1234567890; done"]),
                Duration::from_secs(5),
                20
            )
            .await
            .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn timeout_kills_descendants_not_only_shell() -> Result<()> {
        let root = tempfile::tempdir()?;
        let sentinel = root.path().join("survived");
        let mut command = Command::new("sh");
        command
            .args(["-c", "(sleep 1; touch \"$1\") & wait", "sh"])
            .arg(&sentinel);
        assert!(
            output(&mut command, Duration::from_millis(100), 100)
                .await
                .is_err()
        );
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(!sentinel.exists());
        Ok(())
    }
}
