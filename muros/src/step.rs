use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    process::Command,
};

use crate::job_protocol::{self, Frame};

const CERTIFICATES: &str = "/etc/ssl/certs/ca-certificates.crt";

pub fn validate_environment(path: &str, store: &Path) -> Result<PathBuf> {
    let name = path
        .strip_prefix(&format!("{}/", store.display()))
        .context("job environment must be a store path")?;
    let (hash, rest) = name
        .split_at_checked(32)
        .context("invalid job environment")?;
    ensure!(
        hash.bytes()
            .all(|byte| byte.is_ascii_digit() || byte.is_ascii_lowercase())
            && rest.starts_with("-muros-env-")
            && !rest.contains('/'),
        "invalid job environment {path}"
    );
    let path = PathBuf::from(path);
    ensure!(
        path.join("rc.sh").is_file() && path.join("shell").exists(),
        "job environment {} is not present on this worker",
        path.display()
    );
    Ok(path)
}

fn command(environment: &Path, workspace: &Path, script: &str, args: &[&Path]) -> Command {
    let mut command = Command::new(environment.join("shell"));
    command
        .arg("-c")
        .arg(format!("source \"$1/rc.sh\"; {script}"))
        .arg("muros-step")
        .arg(environment)
        .args(args)
        .env_clear()
        .env("HOME", workspace.join("home"))
        .env("TMPDIR", workspace.join("tmp"))
        .env("MUROS_WORKSPACE", workspace.join("source"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    if Path::new(CERTIFICATES).exists() {
        command
            .env("SSL_CERT_FILE", CERTIFICATES)
            .env("NIX_SSL_CERT_FILE", CERTIFICATES);
    }
    command
}

fn kill(child: &tokio::process::Child) {
    if let Some(id) = child.id() {
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(id as i32),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
}

pub async fn serve(
    mut input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
    workspace: &Path,
    store: &Path,
) -> Result<()> {
    let result = run(&mut input, &mut output, workspace, store).await;
    let frame = match result {
        Ok(code) => Frame::Result { code, error: None },
        Err(error) => Frame::Result {
            code: None,
            error: Some(format!("{error:#}")),
        },
    };
    job_protocol::write(&mut output, &frame, b"").await
}

async fn run(
    input: &mut (impl AsyncRead + Unpin),
    output: &mut (impl AsyncWrite + Unpin),
    workspace: &Path,
    store: &Path,
) -> Result<Option<i32>> {
    let (frame, _) = job_protocol::read(input)
        .await?
        .context("the server sent no job specification")?;
    let Frame::Spec {
        version,
        job,
        script,
        environment,
        timeout_seconds,
        inputs,
        artifacts,
        secrets,
    } = frame
    else {
        bail!("the first job frame must be a specification");
    };
    ensure!(
        version == job_protocol::VERSION,
        "job protocol {version} is not supported; this worker speaks {}",
        job_protocol::VERSION
    );
    let environment = validate_environment(&environment, store)?;
    for directory in ["source", "home", "tmp", "secrets"] {
        tokio::fs::create_dir_all(workspace.join(directory)).await?;
    }
    for (name, value) in &secrets {
        use std::os::unix::fs::OpenOptionsExt;
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_'),
            "invalid secret name {name:?}"
        );
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(workspace.join("secrets").join(name))?;
        std::io::Write::write_all(&mut file, value.as_bytes())?;
    }
    let source = workspace.join("source");
    receive(input, &environment, workspace, &source, true).await?;
    for name in &inputs {
        crate::repo_config::validate_recipe_name(name)?;
        let target = source.join(".muros/needs").join(name);
        tokio::fs::create_dir_all(&target).await?;
        receive(input, &environment, workspace, &target, false).await?;
    }
    let path = workspace.join("script.sh");
    tokio::fs::write(&path, &script).await?;
    job_protocol::write(
        output,
        &Frame::Log,
        format!("[muros: running job {job}]\n").as_bytes(),
    )
    .await?;
    let mut child = command(
        &environment,
        workspace,
        "cd \"$2\"; set -euo pipefail; source \"$3\"",
        &[&source, &path],
    )
    .envs(&secrets)
    .env("MUROS_SECRETS", workspace.join("secrets"))
    .spawn()?;
    drop(child.stdin.take());
    let mut stdout = child.stdout.take().context("job stdout")?;
    let mut stderr = child.stderr.take().context("job stderr")?;
    let (mut out, mut err) = ([0; 16 * 1024], [0; 16 * 1024]);
    let (mut out_open, mut err_open) = (true, true);
    let deadline = tokio::time::sleep(Duration::from_secs(timeout_seconds));
    tokio::pin!(deadline);
    let mut status = None;
    while out_open || err_open || status.is_none() {
        let bytes = tokio::select! {
            read = stdout.read(&mut out), if out_open => { let count = read?; out_open = count > 0; out[..count].to_vec() }
            read = stderr.read(&mut err), if err_open => { let count = read?; err_open = count > 0; err[..count].to_vec() }
            exit = child.wait(), if status.is_none() => { status = Some(exit?); Vec::new() }
            frame = job_protocol::read(input) => {
                match frame? {
                    Some((Frame::Cancel, _)) | None => { kill(&child); bail!("job cancelled"); }
                    Some((other, _)) => bail!("unexpected frame while the job runs: {other:?}"),
                }
            }
            _ = &mut deadline => { kill(&child); bail!("job timed out after {timeout_seconds}s"); }
        };
        if !bytes.is_empty() {
            job_protocol::write(output, &Frame::Log, &bytes).await?;
        }
    }
    let code = status.and_then(|status| status.code());
    if code == Some(0) && !artifacts.is_empty() {
        upload(output, &environment, workspace, &source, &artifacts).await?;
    }
    Ok(code)
}

async fn receive(
    input: &mut (impl AsyncRead + Unpin),
    environment: &Path,
    workspace: &Path,
    target: &Path,
    source: bool,
) -> Result<()> {
    let mut unpack = command(environment, workspace, "exec tar -x -C \"$2\"", &[target]).spawn()?;
    let mut stdin = unpack.stdin.take().context("tar stdin")?;
    loop {
        let (frame, payload) = job_protocol::read(input)
            .await?
            .context("the server closed the session during a transfer")?;
        match frame {
            Frame::Source | Frame::Input if payload.is_empty() => break,
            Frame::Source if source => stdin.write_all(&payload).await?,
            Frame::Input if !source => stdin.write_all(&payload).await?,
            Frame::Cancel => {
                kill(&unpack);
                bail!("job cancelled");
            }
            other => bail!("unexpected frame during a transfer: {other:?}"),
        }
    }
    drop(stdin);
    let unpacked = unpack.wait_with_output().await?;
    ensure!(
        unpacked.status.success(),
        "unpacking a transfer failed: {}",
        String::from_utf8_lossy(&unpacked.stderr)
    );
    Ok(())
}

pub fn validate_pattern(pattern: &str) -> Result<()> {
    ensure!(
        !pattern.is_empty()
            && pattern.len() <= 256
            && !pattern.starts_with('/')
            && !pattern.split('/').any(|part| part == "..")
            && !pattern.chars().any(|character| character.is_control()),
        "invalid artifact pattern {pattern:?}"
    );
    Ok(())
}

async fn upload(
    output: &mut (impl AsyncWrite + Unpin),
    environment: &Path,
    workspace: &Path,
    source: &Path,
    patterns: &[String],
) -> Result<()> {
    for pattern in patterns {
        validate_pattern(pattern)?;
    }
    let mut args: Vec<&Path> = vec![source];
    args.extend(patterns.iter().map(Path::new));
    let mut archive = command(
        environment,
        workspace,
        "cd \"$2\"; shopt -s globstar nullglob; files=(); for pattern in \"${@:3}\"; do files+=($pattern); done; [ ${#files[@]} -gt 0 ] || { echo 'no files match the artifact patterns' >&2; exit 1; }; exec tar -c -- \"${files[@]}\"",
        &args,
    )
    .spawn()?;
    drop(archive.stdin.take());
    let mut stdout = archive.stdout.take().context("artifact stdout")?;
    let mut chunk = vec![0; job_protocol::PAYLOAD_LIMIT];
    loop {
        let count = stdout.read(&mut chunk).await?;
        if count == 0 {
            break;
        }
        job_protocol::write(output, &Frame::Artifact, &chunk[..count]).await?;
    }
    let finished = archive.wait_with_output().await?;
    ensure!(
        finished.status.success(),
        "collecting artifacts failed: {}",
        String::from_utf8_lossy(&finished.stderr)
    );
    job_protocol::write(output, &Frame::Artifact, b"").await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn which(name: &str) -> PathBuf {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|directory| directory.join(name))
            .find(|path| path.is_file())
            .expect("tool in PATH")
    }

    async fn session(script: &str, timeout_seconds: u64) -> Result<(Vec<u8>, Frame, Vec<u8>)> {
        let store = tempfile::tempdir()?;
        let environment = store
            .path()
            .join(format!("{}-muros-env-test", "a".repeat(32)));
        std::fs::create_dir_all(&environment)?;
        std::fs::write(
            environment.join("rc.sh"),
            format!(
                "declare -x PATH=\"{}\"\ndeclare -x GREETING=\"from-env\"\n",
                std::env::var("PATH")?
            ),
        )?;
        std::os::unix::fs::symlink(which("bash"), environment.join("shell"))?;
        let source = tempfile::tempdir()?;
        std::fs::write(source.path().join("input.txt"), "from-source")?;
        let tar = std::process::Command::new(which("tar"))
            .args(["-c", "-C"])
            .arg(source.path())
            .arg(".")
            .output()?;
        let (mut server, worker) = tokio::io::duplex(8 * 1024 * 1024);
        let (worker_in, worker_out) = tokio::io::split(worker);
        let workspace = tempfile::tempdir()?;
        let store_path = store.path().to_owned();
        let runtime = tokio::spawn(async move {
            serve(worker_in, worker_out, workspace.path(), &store_path).await
        });
        let spec = Frame::Spec {
            version: job_protocol::VERSION,
            job: "test".into(),
            script: script.into(),
            environment: environment.display().to_string(),
            timeout_seconds,
            inputs: Vec::new(),
            artifacts: vec!["input.txt".into()],
            secrets: std::collections::BTreeMap::from([("TOKEN".into(), "value-of-token".into())]),
        };
        job_protocol::write(&mut server, &spec, b"").await?;
        for chunk in tar.stdout.chunks(1000) {
            job_protocol::write(&mut server, &Frame::Source, chunk).await?;
        }
        job_protocol::write(&mut server, &Frame::Source, b"").await?;
        let mut logs = Vec::new();
        let mut artifact = Vec::new();
        loop {
            let (frame, payload) = job_protocol::read(&mut server).await?.context("closed")?;
            match frame {
                Frame::Log => logs.extend(payload),
                Frame::Artifact => artifact.extend(payload),
                result @ Frame::Result { .. } => {
                    runtime.await??;
                    return Ok((logs, result, artifact));
                }
                other => bail!("unexpected {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn jobs_run_in_their_environment_and_report_exit_codes() -> Result<()> {
        let (logs, result, artifact) =
            session("cat input.txt; echo \" $GREETING\"; echo oops >&2; test \"$TOKEN\" = value-of-token; test \"$(cat \"$MUROS_SECRETS/TOKEN\")\" = value-of-token; test \"$(stat -c %a \"$MUROS_SECRETS/TOKEN\")\" = 600", 30).await?;
        let text = String::from_utf8(logs)?;
        assert!(
            text.contains("from-source from-env") && text.contains("oops"),
            "{text}"
        );
        assert_eq!(
            result,
            Frame::Result {
                code: Some(0),
                error: None
            }
        );
        let listing = tempfile::tempdir()?;
        std::fs::write(listing.path().join("artifact.tar"), &artifact)?;
        let names = std::process::Command::new(which("tar"))
            .arg("-tf")
            .arg(listing.path().join("artifact.tar"))
            .output()?;
        assert_eq!(String::from_utf8(names.stdout)?.trim(), "input.txt");
        let (_, result, artifact) = session("false; echo unreachable", 30).await?;
        assert!(artifact.is_empty());
        assert_eq!(
            result,
            Frame::Result {
                code: Some(1),
                error: None
            }
        );
        let (_, result, _) = session("sleep 30", 1).await?;
        assert!(
            matches!(result, Frame::Result { code: None, error: Some(ref error) } if error.contains("timed out")),
            "{result:?}"
        );
        Ok(())
    }

    #[test]
    fn environments_must_be_named_store_paths() {
        let store = Path::new("/nix/store");
        for path in [
            "/tmp/x",
            "/nix/store/short-muros-env-x",
            &format!("/nix/store/{}-other", "a".repeat(32)),
        ] {
            assert!(validate_environment(path, store).is_err(), "{path}");
        }
    }
}
