use std::{
    cell::Cell,
    collections::BTreeMap,
    ffi::OsString,
    io::Read,
    path::{Path, PathBuf},
    process::Stdio,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value as Json;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    process::Command,
    sync::mpsc,
};

use crate::server::core::{
    job_protocol::{self, Frame, LuaJob},
    recipes::runtime::{self, Program},
};

const CERTIFICATES: &str = "/etc/ssl/certs/ca-certificates.crt";
const CAPTURE_BYTES: usize = 1024 * 1024;
const DEFAULT_CACHE: &str = "/var/cache/muros-default";
const CACHE_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const CACHE_KEYS: usize = 8;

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

fn variables(workspace: &Path) -> Vec<(&'static str, OsString)> {
    let mut variables = vec![
        ("HOME", workspace.join("home").into_os_string()),
        ("TMPDIR", workspace.join("tmp").into_os_string()),
        ("MUROS_WORKSPACE", workspace.join("source").into_os_string()),
        ("MUROS_SECRETS", workspace.join("secrets").into_os_string()),
    ];
    if Path::new(CERTIFICATES).exists() {
        variables.push(("SSL_CERT_FILE", CERTIFICATES.into()));
        variables.push(("NIX_SSL_CERT_FILE", CERTIFICATES.into()));
    }
    variables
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
        .envs(variables(workspace))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    command
}

fn kill(child: &tokio::process::Child) {
    if let Some(id) = child.id() {
        kill_group(id as i32);
    }
}

fn kill_group(id: i32) {
    let _ = nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(id),
        nix::sys::signal::Signal::SIGKILL,
    );
}

#[derive(Clone, Debug, Default)]
pub struct Caches {
    pub own: Option<PathBuf>,
    pub fallback: Option<PathBuf>,
}

impl Caches {
    pub fn from_environment() -> Self {
        let own = std::env::var_os("CACHE_DIRECTORY")
            .and_then(|value| std::env::split_paths(&value).next())
            .filter(|path| path.is_dir());
        let fallback = Some(PathBuf::from(DEFAULT_CACHE)).filter(|path| path.is_dir());
        Self { own, fallback }
    }
}

pub async fn serve(
    input: impl AsyncRead + Unpin,
    output: impl AsyncWrite + Unpin,
    workspace: &Path,
    store: &Path,
) -> Result<()> {
    serve_with(input, output, workspace, store, &Caches::from_environment()).await
}

pub async fn serve_with(
    input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
    workspace: &Path,
    store: &Path,
    caches: &Caches,
) -> Result<()> {
    let mut input = job_protocol::Reader::new(input);
    let result = run(&mut input, &mut output, workspace, store, caches).await;
    let frame = match result {
        Ok(code) => Frame::Result { code, error: None },
        Err(error) => Frame::Result {
            code: None,
            error: Some(format!("{error:#}")),
        },
    };
    job_protocol::write(&mut output, &frame, b"").await
}

async fn expect(
    input: &mut job_protocol::Reader<impl AsyncRead + Unpin>,
    kind: &str,
) -> Result<(Frame, Vec<u8>)> {
    input
        .next()
        .await?
        .with_context(|| format!("the server closed the session before sending {kind}"))
}

fn write_secrets(workspace: &Path, secrets: &BTreeMap<String, String>) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    for (name, value) in secrets {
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
    Ok(())
}

async fn run(
    input: &mut job_protocol::Reader<impl AsyncRead + Unpin>,
    output: &mut (impl AsyncWrite + Unpin),
    workspace: &Path,
    store: &Path,
    caches: &Caches,
) -> Result<Option<i32>> {
    let (mut frame, mut script) = expect(input, "a job specification").await?;
    if let Frame::Verbs { n } = frame {
        let reply = Frame::Reply {
            ok: true,
            n,
            result: vec![serde_json::json!(job_protocol::VERBS)],
        };
        job_protocol::write(output, &reply, b"").await?;
        (frame, script) = expect(input, "a job specification").await?;
    }
    let Frame::Spec {
        version,
        job,
        environment,
        timeout_seconds,
        inputs,
        artifacts,
        lua,
        base,
        cache,
    } = frame
    else {
        bail!("the first job frame must be a specification");
    };
    ensure!(
        version == job_protocol::VERSION,
        "job protocol {version} is not supported; this worker speaks {}",
        job_protocol::VERSION
    );
    let script = String::from_utf8(script).context("job script is not UTF-8")?;
    let secrets: BTreeMap<String, String> = match expect(input, "secrets").await? {
        (Frame::Secrets, payload) => serde_json::from_slice(&payload).context("invalid secrets")?,
        (other, _) => bail!("expected secrets, got {other:?}"),
    };
    let context: Option<LuaJob> = if lua {
        match expect(input, "the Lua context").await? {
            (Frame::Context, payload) => {
                Some(serde_json::from_slice(&payload).context("invalid Lua context")?)
            }
            (other, _) => bail!("expected the Lua context, got {other:?}"),
        }
    } else {
        None
    };
    let environment = validate_environment(&environment, store)?;
    for directory in ["source", "home", "tmp", "secrets", "upload"] {
        tokio::fs::create_dir_all(workspace.join(directory)).await?;
    }
    write_secrets(workspace, &secrets)?;
    let source = workspace.join("source");
    receive(input, &environment, workspace, &source, Frame::Source).await?;
    let commit = if lua {
        let commit = workspace.join("commit");
        let mut copy = command(
            &environment,
            workspace,
            "cp -a --reflink=auto \"$2/.\" \"$3\"",
            &[&source, &commit],
        )
        .spawn()?;
        drop(copy.stdin.take());
        let copied = copy.wait_with_output().await?;
        ensure!(
            copied.status.success(),
            "keeping a copy of the commit failed: {}",
            String::from_utf8_lossy(&copied.stderr)
        );
        commit
    } else {
        source.clone()
    };
    let config_root = if base {
        let root = workspace.join("base");
        tokio::fs::create_dir_all(&root).await?;
        receive(input, &environment, workspace, &root, Frame::Base).await?;
        root
    } else {
        commit.clone()
    };
    for needed in &inputs {
        let target = source.join(needed.directory()?);
        tokio::fs::create_dir_all(&target).await?;
        receive(input, &environment, workspace, &target, Frame::Input).await?;
    }
    job_protocol::write(
        output,
        &Frame::Log,
        format!("[muros: running job {job}]\n").as_bytes(),
    )
    .await?;
    let timeout = Duration::from_secs(timeout_seconds);
    if let Some(cache) = &cache {
        restore(output, caches, cache, &environment, workspace).await?;
    }
    let code = match context {
        Some(context) => {
            let session = Session {
                job: job.clone(),
                declares: !artifacts.is_empty(),
                config_root,
                commit,
                environment: environment.clone(),
                workspace: workspace.to_owned(),
                secrets,
                timeout,
            };
            lua_job(input, output, session, context)
                .await
                .map(|()| Some(0))
        }
        None => {
            shell_job(
                input,
                output,
                &environment,
                workspace,
                &script,
                &secrets,
                timeout,
            )
            .await
        }
    };
    let succeeded = matches!(code, Ok(Some(0)));
    if succeeded && let Some(cache) = &cache {
        save(output, caches, cache, &environment, workspace).await?;
    }
    let declared: &[String] = if succeeded { &artifacts } else { &[] };
    let uploaded = upload(output, &environment, workspace, &job, declared).await;
    let code = code?;
    uploaded?;
    Ok(code)
}

async fn shell_job(
    input: &mut job_protocol::Reader<impl AsyncRead + Unpin>,
    output: &mut (impl AsyncWrite + Unpin),
    environment: &Path,
    workspace: &Path,
    script: &str,
    secrets: &BTreeMap<String, String>,
    timeout: Duration,
) -> Result<Option<i32>> {
    let source = workspace.join("source");
    let path = workspace.join("script.sh");
    tokio::fs::write(&path, script).await?;
    let mut child = command(
        environment,
        workspace,
        "cd \"$2\"; set -euo pipefail; source \"$3\"",
        &[&source, &path],
    )
    .envs(secrets)
    .spawn()?;
    drop(child.stdin.take());
    let mut stdout = child.stdout.take().context("job stdout")?;
    let mut stderr = child.stderr.take().context("job stderr")?;
    let (mut out, mut err) = ([0; 16 * 1024], [0; 16 * 1024]);
    let (mut out_open, mut err_open) = (true, true);
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let mut status = None;
    while out_open || err_open || status.is_none() {
        let bytes = tokio::select! {
            read = stdout.read(&mut out), if out_open => { let count = read?; out_open = count > 0; out[..count].to_vec() }
            read = stderr.read(&mut err), if err_open => { let count = read?; err_open = count > 0; err[..count].to_vec() }
            exit = child.wait(), if status.is_none() => { status = Some(exit?); Vec::new() }
            frame = input.next() => {
                match frame? {
                    Some((Frame::Cancel, _)) | None => { kill(&child); bail!("job cancelled"); }
                    Some((other, _)) => bail!("unexpected frame while the job runs: {other:?}"),
                }
            }
            _ = &mut deadline => { kill(&child); bail!("job timed out after {}s", timeout.as_secs()); }
        };
        if !bytes.is_empty() {
            job_protocol::write(output, &Frame::Log, &bytes).await?;
        }
    }
    Ok(status.and_then(|status| status.code()))
}

fn cache_paths(
    cache: &crate::server::core::jobs::Cache,
    workspace: &Path,
) -> Vec<(PathBuf, PathBuf)> {
    cache
        .paths
        .iter()
        .map(|path| match path.strip_prefix("~/") {
            Some(home) => (
                Path::new("home").join(home),
                workspace.join("home").join(home),
            ),
            None => (
                Path::new("source").join(path),
                workspace.join("source").join(path),
            ),
        })
        .collect()
}

async fn copy(environment: &Path, workspace: &Path, from: &Path, to: &Path) -> Result<()> {
    let mut child = command(
        environment,
        workspace,
        "if [ -d \"$3\" ]; then cp -a --reflink=auto -- \"$2/.\" \"$3\"; else mkdir -p -- \"$(dirname -- \"$3\")\" && cp -a --reflink=auto -- \"$2\" \"$3\"; fi",
        &[from, to],
    )
    .spawn()?;
    drop(child.stdin.take());
    let finished = child.wait_with_output().await?;
    ensure!(
        finished.status.success(),
        "copying {} failed: {}",
        from.display(),
        String::from_utf8_lossy(&finished.stderr)
    );
    Ok(())
}

async fn note(output: &mut (impl AsyncWrite + Unpin), text: String) -> Result<()> {
    job_protocol::write(output, &Frame::Log, format!("[muros: {text}]\n").as_bytes()).await
}

async fn restore(
    output: &mut (impl AsyncWrite + Unpin),
    caches: &Caches,
    cache: &crate::server::core::jobs::Cache,
    environment: &Path,
    workspace: &Path,
) -> Result<()> {
    let found = [
        (&caches.own, "this ref"),
        (&caches.fallback, "the default branch"),
    ]
    .into_iter()
    .find_map(|(root, origin)| {
        let directory = root.as_ref()?.join(&cache.key);
        directory.is_dir().then_some((directory, origin))
    });
    let Some((directory, origin)) = found else {
        return note(output, format!("no cache {} yet", cache.key)).await;
    };
    if caches
        .own
        .as_ref()
        .is_some_and(|own| directory.starts_with(own))
    {
        let _ = std::fs::File::open(&directory)
            .and_then(|opened| opened.set_modified(std::time::SystemTime::now()));
    }
    for (stored, target) in cache_paths(cache, workspace) {
        let source = directory.join(stored);
        if source.exists()
            && let Err(error) = copy(environment, workspace, &source, &target).await
        {
            let text = format!("cache {} was not restored: {error:#}", cache.key);
            return note(output, text).await;
        }
    }
    note(
        output,
        format!("restored cache {} from {origin}", cache.key),
    )
    .await
}

fn size(path: &Path) -> u64 {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if !metadata.is_dir() {
        return metadata.len();
    }
    std::fs::read_dir(path)
        .map(|entries| entries.flatten().map(|entry| size(&entry.path())).sum())
        .unwrap_or(0)
}

async fn save(
    output: &mut (impl AsyncWrite + Unpin),
    caches: &Caches,
    cache: &crate::server::core::jobs::Cache,
    environment: &Path,
    workspace: &Path,
) -> Result<()> {
    let Some(root) = &caches.own else {
        return note(
            output,
            format!(
                "cache {} is not saved: this run cannot write caches",
                cache.key
            ),
        )
        .await;
    };
    let staging = root.join(format!(".{}.{}", cache.key, std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)?;
    for (stored, target) in cache_paths(cache, workspace) {
        if target.exists() {
            copy(environment, workspace, &target, &staging.join(stored)).await?;
        }
    }
    let bytes = size(&staging);
    if bytes > CACHE_BYTES {
        std::fs::remove_dir_all(&staging)?;
        return note(
            output,
            format!(
                "cache {} is not saved: {bytes} bytes exceed 8 GiB",
                cache.key
            ),
        )
        .await;
    }
    let destination = root.join(&cache.key);
    let previous = root.join(format!(".{}.old.{}", cache.key, std::process::id()));
    if destination.exists() {
        std::fs::rename(&destination, &previous)?;
    }
    std::fs::rename(&staging, &destination)?;
    let _ = std::fs::remove_dir_all(&previous);
    let mut keys: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(root)?
        .flatten()
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .collect();
    keys.sort();
    while keys.len() > CACHE_KEYS {
        let (_, oldest) = keys.remove(0);
        let _ = std::fs::remove_dir_all(oldest);
    }
    note(
        output,
        format!("saved cache {} ({} MiB)", cache.key, bytes / (1024 * 1024)),
    )
    .await
}

enum Event {
    Log(Vec<u8>),
    Group(String, job_protocol::Phase, u64),
    Output(String, String),
    Emit(String, Vec<u8>),
}

#[derive(Default)]
struct Stop {
    reason: Mutex<Option<String>>,
    group: Mutex<Option<i32>>,
}

impl Stop {
    fn stop(&self, reason: String) {
        self.reason
            .lock()
            .expect("stop reason")
            .get_or_insert(reason);
        if let Some(group) = *self.group.lock().expect("stop group") {
            kill_group(group);
        }
    }

    fn reason(&self) -> Option<String> {
        self.reason.lock().expect("stop reason").clone()
    }
}

struct Session {
    job: String,
    declares: bool,
    config_root: PathBuf,
    commit: PathBuf,
    environment: PathBuf,
    workspace: PathBuf,
    secrets: BTreeMap<String, String>,
    timeout: Duration,
}

struct Worker {
    job: String,
    declares: bool,
    environment: PathBuf,
    workspace: PathBuf,
    secrets: BTreeMap<String, String>,
    events: mpsc::Sender<Event>,
    stop: Arc<Stop>,
    output_bytes: Cell<usize>,
    emits: Cell<usize>,
}

fn pump(mut reader: impl Read, events: mpsc::Sender<Event>, capture: bool) -> (Vec<u8>, bool) {
    let (mut captured, mut overflow) = (Vec::new(), false);
    let mut buffer = [0; 16 * 1024];
    loop {
        let count = match reader.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(count) => count,
        };
        if capture {
            if captured.len() + count > CAPTURE_BYTES {
                overflow = true;
            } else {
                captured.extend_from_slice(&buffer[..count]);
            }
        } else if events
            .blocking_send(Event::Log(buffer[..count].to_vec()))
            .is_err()
        {
            break;
        }
    }
    (captured, overflow)
}

impl Worker {
    fn spawn(
        &self,
        script: &str,
        cwd: &Path,
        args: &[String],
        env: &BTreeMap<String, String>,
        capture: bool,
    ) -> Result<(i32, Vec<u8>)> {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        let names: Vec<&str> = env
            .keys()
            .chain(self.secrets.keys())
            .map(String::as_str)
            .collect();
        let restore = if names.is_empty() {
            String::new()
        } else {
            format!("__muros_saved=$(declare -px {}); ", names.join(" "))
        };
        let reapply = if names.is_empty() {
            ""
        } else {
            "eval \"$__muros_saved\"; unset __muros_saved; "
        };
        let mut command = std::process::Command::new(self.environment.join("shell"));
        command
            .arg("-c")
            .arg(format!(
                "{restore}source \"$1/rc.sh\"; {reapply}cd \"$2\"; {script}"
            ))
            .arg("muros-step")
            .arg(&self.environment)
            .arg(cwd)
            .args(args)
            .env_clear()
            .envs(variables(&self.workspace))
            .envs(&self.secrets)
            .envs(env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let mut child = command.spawn()?;
        *self.stop.group.lock().expect("stop group") = Some(child.id() as i32);
        if self.stop.reason().is_some() {
            kill_group(child.id() as i32);
        }
        let stdout = child.stdout.take().context("command stdout")?;
        let stderr = child.stderr.take().context("command stderr")?;
        let (events, errors) = (self.events.clone(), self.events.clone());
        let out = std::thread::spawn(move || pump(stdout, events, capture));
        let err = std::thread::spawn(move || pump(stderr, errors, false));
        let status = child.wait();
        *self.stop.group.lock().expect("stop group") = None;
        let (captured, overflow) = out
            .join()
            .map_err(|_| anyhow::anyhow!("stdout reader panicked"))?;
        let _ = err.join();
        let status = status?;
        ensure!(!overflow, "captured output exceeds 1 MiB");
        let code = status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
        Ok((code, captured))
    }
}

impl runtime::Host for Worker {
    fn command(&self, command: runtime::Command) -> Result<(i32, Vec<u8>)> {
        let source = self.workspace.join("source");
        let cwd = match &command.cwd {
            Some(cwd) => source.join(cwd),
            None => source,
        };
        match command.program {
            Program::Script(script) => self.spawn(
                "set -euo pipefail; eval \"$3\"",
                &cwd,
                &[script],
                &command.env,
                command.capture,
            ),
            Program::Argv(argv) => self.spawn(
                "exec \"${@:3}\"",
                &cwd,
                &argv,
                &command.env,
                command.capture,
            ),
        }
    }

    fn log(&self, text: &str) {
        let _ = self
            .events
            .blocking_send(Event::Log(text.as_bytes().to_vec()));
    }

    fn group(&self, name: &str, phase: job_protocol::Phase, millis: u64) {
        let _ = self
            .events
            .blocking_send(Event::Group(name.into(), phase, millis));
    }

    fn output(&self, key: &str, value: &str) -> Result<()> {
        job_protocol::validate_output(key)?;
        let total = self.output_bytes.get() + key.len() + value.len();
        ensure!(
            total <= job_protocol::OUTPUT_BYTES,
            "step.set outputs exceed 64 KiB in total"
        );
        self.output_bytes.set(total);
        self.events
            .blocking_send(Event::Output(key.into(), value.into()))
            .map_err(|_| anyhow::anyhow!("the job session closed"))
    }

    fn emit(&self, event: &str, data: &Json) -> Result<()> {
        job_protocol::validate_event(event)?;
        ensure!(
            self.emits.get() < job_protocol::EMIT_COUNT,
            "a job may emit at most {} events",
            job_protocol::EMIT_COUNT
        );
        let payload = serde_json::to_vec(data)?;
        ensure!(
            payload.len() <= job_protocol::EMIT_BYTES,
            "step.emit data exceeds 64 KiB"
        );
        self.emits.set(self.emits.get() + 1);
        self.events
            .blocking_send(Event::Emit(event.into(), payload))
            .map_err(|_| anyhow::anyhow!("the job session closed"))
    }

    fn artifact(&self, name: &str, patterns: &[String]) -> Result<()> {
        crate::server::core::artifacts::validate_name(name)?;
        ensure!(
            name != self.job || !self.declares,
            "step.artifact {name}: the job's own name is reserved for its declared artifacts"
        );
        let upload = self.workspace.join("upload");
        let target = upload.join(name);
        ensure!(
            target.is_dir()
                || std::fs::read_dir(&upload)?.count() < crate::server::core::artifacts::COUNT,
            "a job may create at most {} named artifacts",
            crate::server::core::artifacts::COUNT
        );
        std::fs::create_dir_all(&target)?;
        let mut args = vec![target.to_string_lossy().into_owned()];
        args.extend(patterns.iter().cloned());
        let (code, _) = self.spawn(
            "shopt -s globstar nullglob; files=(); for pattern in \"${@:4}\"; do files+=($pattern); done; [ ${#files[@]} -gt 0 ] || { echo \"no files match the patterns of artifact ${3##*/}\" >&2; exit 1; }; cp -a --parents -- \"${files[@]}\" \"$3\"",
            &self.workspace.join("source"),
            &args,
            &BTreeMap::new(),
            false,
        )?;
        ensure!(code == 0, "step.artifact {name} failed with code {code}");
        Ok(())
    }

    fn interrupted(&self) -> Option<String> {
        self.stop.reason()
    }
}

async fn lua_job(
    input: &mut job_protocol::Reader<impl AsyncRead + Unpin>,
    output: &mut (impl AsyncWrite + Unpin),
    session: Session,
    context: LuaJob,
) -> Result<()> {
    let (sender, mut events) = mpsc::channel(64);
    let stop = Arc::new(Stop::default());
    let timeout = session.timeout;
    let shared = stop.clone();
    let mut task = tokio::task::spawn_blocking(move || -> Result<()> {
        let source = session.workspace.join("source");
        let loaded = runtime::load(
            &session.config_root,
            &session.commit,
            &context.source,
            &context.context,
            &context.system,
            &context.limits,
            &session.job,
        )?;
        ensure!(
            loaded.spec.digest()? == context.digest,
            "the configuration is not deterministic: job {} re-evaluated differently on the worker",
            session.job
        );
        let mut needs = serde_json::Map::new();
        for (name, need) in &context.needs {
            let artifacts = source.join(".muros/needs").join(name);
            needs.insert(
                name.clone(),
                serde_json::json!({
                    "status": need.status,
                    "outputs": need.outputs,
                    "artifacts": artifacts.is_dir().then(|| artifacts.to_string_lossy().into_owned()),
                }),
            );
        }
        let step = runtime::Step {
            workspace: source.to_string_lossy().into_owned(),
            needs: Json::Object(needs),
            inputs: serde_json::to_value(&context.recipes)?,
            secrets: session.secrets.clone(),
            secret_files: session
                .workspace
                .join("secrets")
                .to_string_lossy()
                .into_owned(),
        };
        let host = Rc::new(Worker {
            job: session.job,
            declares: session.declares,
            environment: session.environment,
            workspace: session.workspace,
            secrets: session.secrets,
            events: sender,
            stop: shared,
            output_bytes: Cell::new(0),
            emits: Cell::new(0),
        });
        runtime::run(loaded, step, host)
    });
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let (mut listening, mut timed_out, mut open) = (true, false, true);
    loop {
        tokio::select! {
            event = events.recv(), if open => match event {
                Some(event) => send(output, event).await?,
                None => open = false,
            },
            joined = &mut task => {
                while let Ok(event) = events.try_recv() {
                    send(output, event).await?;
                }
                return joined.context("the Lua job thread failed")?;
            }
            frame = input.next(), if listening => match frame? {
                Some((Frame::Cancel, _)) | None => {
                    listening = false;
                    stop.stop("job cancelled".into());
                }
                Some((other, _)) => {
                    stop.stop("unexpected frame".into());
                    bail!("unexpected frame while the job runs: {other:?}");
                }
            },
            _ = &mut deadline, if !timed_out => {
                timed_out = true;
                stop.stop(format!("job timed out after {}s", timeout.as_secs()));
            }
        }
    }
}

async fn send(output: &mut (impl AsyncWrite + Unpin), event: Event) -> Result<()> {
    match event {
        Event::Log(bytes) => job_protocol::write(output, &Frame::Log, &bytes).await,
        Event::Group(name, phase, millis) => {
            let frame = Frame::Event {
                name,
                phase,
                millis,
            };
            job_protocol::write(output, &frame, b"").await
        }
        Event::Output(key, value) => {
            job_protocol::write(output, &Frame::Output { key }, value.as_bytes()).await
        }
        Event::Emit(event, data) => {
            job_protocol::write(output, &Frame::Emit { event }, &data).await
        }
    }
}

async fn receive(
    input: &mut job_protocol::Reader<impl AsyncRead + Unpin>,
    environment: &Path,
    workspace: &Path,
    target: &Path,
    kind: Frame,
) -> Result<()> {
    let mut unpack = command(environment, workspace, "exec tar -x -C \"$2\"", &[target]).spawn()?;
    let mut stdin = unpack.stdin.take().context("tar stdin")?;
    loop {
        let (frame, payload) = input
            .next()
            .await?
            .context("the server closed the session during a transfer")?;
        match frame {
            Frame::Cancel => {
                kill(&unpack);
                bail!("job cancelled");
            }
            frame if frame == kind && payload.is_empty() => break,
            frame if frame == kind => stdin.write_all(&payload).await?,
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

const MATCHES: &str = "shopt -s globstar nullglob; cd \"$2\"; \
for pattern in \"${@:3}\"; do for file in $pattern; do printf '%s\\0' \"$file\"; done; done";

const LISTED: &str = "cd \"$2\"; exec tar -c --verbatim-files-from --null -T \"$3\"";

/// Keeps each matched path once, dropping paths inside a matched directory.
fn declared(source: &Path, matched: &[u8]) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    let mut names: Vec<&[u8]> = matched
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .map(|name| name.strip_suffix(b"/").unwrap_or(name))
        .collect();
    names.sort_unstable();
    names.dedup();
    let mut directories = std::collections::HashSet::new();
    let mut list = Vec::new();
    for name in names {
        let path = Path::new(std::ffi::OsStr::from_bytes(name));
        if path
            .ancestors()
            .skip(1)
            .any(|parent| directories.contains(parent))
        {
            continue;
        }
        if std::fs::symlink_metadata(source.join(path)).is_ok_and(|metadata| metadata.is_dir()) {
            directories.insert(path);
        }
        list.extend_from_slice(name);
        list.push(0);
    }
    list
}

const STAGED: &str = "shopt -s dotglob nullglob; cd \"$2\"; args=(); \
for entry in *; do args+=(\"--add-file=$entry\"); done; exec tar -c -T /dev/null \"${args[@]}\"";

async fn upload(
    output: &mut (impl AsyncWrite + Unpin),
    environment: &Path,
    workspace: &Path,
    job: &str,
    patterns: &[String],
) -> Result<()> {
    if !patterns.is_empty() {
        for pattern in patterns {
            validate_pattern(pattern)?;
        }
        let source = workspace.join("source");
        let mut args: Vec<&Path> = vec![&source];
        args.extend(patterns.iter().map(Path::new));
        let mut expand = command(environment, workspace, MATCHES, &args).spawn()?;
        drop(expand.stdin.take());
        let matched = expand.wait_with_output().await?;
        ensure!(
            matched.status.success(),
            "expanding the artifact patterns failed: {}",
            String::from_utf8_lossy(&matched.stderr)
        );
        let list = declared(&source, &matched.stdout);
        ensure!(!list.is_empty(), "no files match the artifact patterns");
        let listed = workspace.join("tmp").join("artifact-files");
        tokio::fs::write(&listed, list).await?;
        stream(
            output,
            environment,
            workspace,
            job,
            LISTED,
            &[&source, &listed],
        )
        .await?;
    }
    let mut staged: Vec<_> = std::fs::read_dir(workspace.join("upload"))?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<std::io::Result<_>>()?;
    staged.sort();
    for name in staged {
        let directory = workspace.join("upload").join(&name);
        stream(output, environment, workspace, &name, STAGED, &[&directory]).await?;
    }
    Ok(())
}

async fn stream(
    output: &mut (impl AsyncWrite + Unpin),
    environment: &Path,
    workspace: &Path,
    name: &str,
    script: &str,
    args: &[&Path],
) -> Result<()> {
    let frame = Frame::Artifact { name: name.into() };
    let mut archive = command(environment, workspace, script, args).spawn()?;
    drop(archive.stdin.take());
    let mut stdout = archive.stdout.take().context("artifact stdout")?;
    let mut chunk = vec![0; job_protocol::PAYLOAD_LIMIT];
    loop {
        let count = stdout.read(&mut chunk).await?;
        if count == 0 {
            break;
        }
        job_protocol::write(output, &frame, &chunk[..count]).await?;
    }
    let finished = archive.wait_with_output().await?;
    ensure!(
        finished.status.success(),
        "collecting artifact {name} failed: {}",
        String::from_utf8_lossy(&finished.stderr)
    );
    job_protocol::write(output, &frame, b"").await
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

    struct Ran {
        logs: Vec<u8>,
        result: Frame,
        artifacts: BTreeMap<String, Vec<u8>>,
        outputs: Vec<(String, String)>,
        emits: Vec<(String, Json)>,
    }

    async fn session(
        script: &str,
        timeout_seconds: u64,
        files: &[(&str, &str)],
        lua: Option<LuaJob>,
    ) -> Result<Ran> {
        cached(script, timeout_seconds, files, lua, None, Caches::default()).await
    }

    async fn cached(
        script: &str,
        timeout_seconds: u64,
        files: &[(&str, &str)],
        lua: Option<LuaJob>,
        cache: Option<crate::server::core::jobs::Cache>,
        caches: Caches,
    ) -> Result<Ran> {
        let job = ("test", vec!["input.txt".to_owned()]);
        cached_as(job, script, timeout_seconds, files, lua, cache, caches).await
    }

    async fn cached_as(
        (job, artifacts): (&str, Vec<String>),
        script: &str,
        timeout_seconds: u64,
        files: &[(&str, &str)],
        lua: Option<LuaJob>,
        cache: Option<crate::server::core::jobs::Cache>,
        caches: Caches,
    ) -> Result<Ran> {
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
        for (name, content) in files {
            std::fs::write(source.path().join(name), content)?;
        }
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
            serve_with(
                worker_in,
                worker_out,
                workspace.path(),
                &store_path,
                &caches,
            )
            .await
        });
        let spec = Frame::Spec {
            version: job_protocol::VERSION,
            job: job.into(),
            environment: environment.display().to_string(),
            timeout_seconds,
            inputs: Vec::new(),
            artifacts,
            lua: lua.is_some(),
            base: false,
            cache,
        };
        job_protocol::write(&mut server, &Frame::Verbs { n: 7 }, b"").await?;
        let (reply, _) = job_protocol::read(&mut server).await?.context("closed")?;
        assert_eq!(
            reply,
            Frame::Reply {
                ok: true,
                n: 7,
                result: vec![serde_json::json!(job_protocol::VERBS)]
            }
        );
        job_protocol::write(&mut server, &spec, script.as_bytes()).await?;
        let secrets = BTreeMap::from([("TOKEN".to_owned(), "value-of-token".to_owned())]);
        job_protocol::write(&mut server, &Frame::Secrets, &serde_json::to_vec(&secrets)?).await?;
        if let Some(lua) = &lua {
            job_protocol::write(&mut server, &Frame::Context, &serde_json::to_vec(lua)?).await?;
        }
        for chunk in tar.stdout.chunks(1000) {
            job_protocol::write(&mut server, &Frame::Source, chunk).await?;
        }
        job_protocol::write(&mut server, &Frame::Source, b"").await?;
        let mut ran = Ran {
            logs: Vec::new(),
            result: Frame::Cancel,
            artifacts: BTreeMap::new(),
            outputs: Vec::new(),
            emits: Vec::new(),
        };
        loop {
            let (frame, payload) = job_protocol::read(&mut server).await?.context("closed")?;
            match frame {
                Frame::Log => ran.logs.extend(payload),
                Frame::Event {
                    name,
                    phase,
                    millis,
                } => ran
                    .logs
                    .extend(job_protocol::marker(&name, phase, millis).into_bytes()),
                Frame::Artifact { name } => ran.artifacts.entry(name).or_default().extend(payload),
                Frame::Output { key } => ran.outputs.push((key, String::from_utf8(payload)?)),
                Frame::Emit { event } => ran.emits.push((event, serde_json::from_slice(&payload)?)),
                result @ Frame::Result { .. } => {
                    runtime.await??;
                    ran.result = result;
                    return Ok(ran);
                }
                other => bail!("unexpected {other:?}"),
            }
        }
    }

    fn listing(artifact: &[u8]) -> Result<Vec<String>> {
        let directory = tempfile::tempdir()?;
        std::fs::write(directory.path().join("artifact.tar"), artifact)?;
        let names = std::process::Command::new(which("tar"))
            .arg("-tf")
            .arg(directory.path().join("artifact.tar"))
            .output()?;
        let mut names: Vec<String> = String::from_utf8(names.stdout)?
            .lines()
            .map(str::to_owned)
            .collect();
        names.sort();
        Ok(names)
    }

    #[tokio::test]
    async fn jobs_run_in_their_environment_and_report_exit_codes() -> Result<()> {
        let ran = session("printf '%s %s\\n' \"$(cat input.txt)\" \"$GREETING\"; echo oops >&2; test \"$TOKEN\" = value-of-token; test \"$(cat \"$MUROS_SECRETS/TOKEN\")\" = value-of-token; test \"$(stat -c %a \"$MUROS_SECRETS/TOKEN\")\" = 600", 30, &[], None).await?;
        let text = String::from_utf8(ran.logs)?;
        assert!(
            text.contains("from-source from-env") && text.contains("oops"),
            "{text}"
        );
        assert_eq!(
            ran.result,
            Frame::Result {
                code: Some(0),
                error: None
            }
        );
        assert_eq!(ran.artifacts.len(), 1);
        assert_eq!(listing(&ran.artifacts["test"])?, ["input.txt"]);
        let ran = session("false; echo unreachable", 30, &[], None).await?;
        assert!(ran.artifacts.is_empty());
        assert_eq!(
            ran.result,
            Frame::Result {
                code: Some(1),
                error: None
            }
        );
        let ran = session("sleep 30", 1, &[], None).await?;
        assert!(
            matches!(ran.result, Frame::Result { code: None, error: Some(ref error) } if error.contains("timed out")),
            "{:?}",
            ran.result
        );
        Ok(())
    }

    const LUA: &str = r#"local muros = require("muros")
muros.job {
    name = "test",
    secrets = { "TOKEN" },
    artifacts = { "input.txt" },
    run = function(step)
        step.env.EXTRA = "from-step-env"
        step.group("compile", function()
            step.sh("echo \"$GREETING $EXTRA\"")
        end)
        assert(step.capture("cat input.txt") == "from-source")
        step.run({ "bash", "-c", "echo argv-$0", "ok" })
        assert(step.sh("exit 4", { check = false }).code == 4)
        assert(step.secret("TOKEN") == "value-of-token")
        assert(step.capture("cat " .. step.secret_file("TOKEN")) == "value-of-token")
        assert(step.context.branch == "main" and step.context.event == "push")
        assert(step.inputs.static.out == "/nix/store/" .. string.rep("a", 32) .. "-static")
        step.set("version", "1.2.3")
        step.artifact("dist", { "input.txt" })
        step.emit("release", { tag = "v1" })
        if muros.files.exists("fail") then
            step.sh("false")
        end
        if muros.files.exists("spin") then
            while true do end
        end
    end,
}
"#;

    fn planned(files: &[(&str, &str)]) -> Result<LuaJob> {
        planned_from(LUA, files)
    }

    fn planned_from(lua: &str, files: &[(&str, &str)]) -> Result<LuaJob> {
        let source = tempfile::tempdir()?;
        std::fs::write(source.path().join(".muros.lua"), lua)?;
        for (name, content) in files {
            std::fs::write(source.path().join(name), content)?;
        }
        let context = crate::server::core::recipes::RunContext {
            branch: "main".into(),
            default_branch: "main".into(),
            commit: "a".repeat(40),
            event: "push".into(),
            ..Default::default()
        };
        let report = crate::server::core::recipes::evaluate(
            source.path(),
            ".muros.lua",
            &context,
            &crate::server::core::recipes::Limits::default(),
        );
        let plan = report.plan.with_context(|| format!("{:?}", report.error))?;
        let spec = crate::server::core::repo_config::RepoConfig::from_snapshot(plan)?
            .jobs
            .unwrap_or_default()
            .remove(0);
        assert!(spec.function);
        Ok(LuaJob {
            source: ".muros.lua".into(),
            context,
            digest: spec.digest()?,
            system: crate::server::core::recipes::native_system(),
            limits: crate::server::core::recipes::Limits::default(),
            needs: BTreeMap::new(),
            recipes: BTreeMap::from([(
                "static".to_owned(),
                serde_json::json!({"out": format!("/nix/store/{}-static", "a".repeat(32))}),
            )]),
        })
    }

    #[tokio::test]
    async fn lua_jobs_run_their_function_with_the_step_api() -> Result<()> {
        let files = [(".muros.lua", LUA)];
        let ran = session("", 30, &files, Some(planned(&files)?)).await?;
        let text = String::from_utf8(ran.logs)?;
        assert_eq!(
            ran.result,
            Frame::Result {
                code: Some(0),
                error: None
            },
            "{text}"
        );
        assert!(text.contains("[muros: begin compile]"), "{text}");
        assert!(text.contains("from-env from-step-env"), "{text}");
        assert!(text.contains("argv-ok"), "{text}");
        assert!(text.contains("[muros: end compile after"), "{text}");
        assert_eq!(ran.outputs, [("version".to_owned(), "1.2.3".to_owned())]);
        assert_eq!(
            ran.emits,
            [("release".to_owned(), serde_json::json!({"tag": "v1"}))]
        );
        assert_eq!(ran.artifacts.keys().collect::<Vec<_>>(), ["dist", "test"]);
        assert_eq!(listing(&ran.artifacts["test"])?, ["input.txt"]);
        assert_eq!(listing(&ran.artifacts["dist"])?, ["input.txt"]);

        let files = [(".muros.lua", LUA), ("fail", "")];
        let ran = session("", 30, &files, Some(planned(&files)?)).await?;
        let Frame::Result {
            error: Some(error), ..
        } = &ran.result
        else {
            panic!("{:?}", ran.result);
        };
        assert!(
            error.contains(".muros.lua:") && error.contains("step.sh exited with code 1"),
            "{error}"
        );
        assert_eq!(
            ran.artifacts.keys().collect::<Vec<_>>(),
            ["dist"],
            "step.artifact files survive a later failure; declared ones need success"
        );

        let mut changed = planned(&files)?;
        changed.digest = "0".repeat(64);
        let ran = session("", 30, &files, Some(changed)).await?;
        assert!(
            matches!(&ran.result, Frame::Result { error: Some(error), .. } if error.contains("not deterministic")),
            "{:?}",
            ran.result
        );

        let files = [(".muros.lua", LUA), ("spin", "")];
        let ran = session("", 1, &files, Some(planned(&files)?)).await?;
        assert!(
            matches!(&ran.result, Frame::Result { error: Some(error), .. } if error.contains("timed out")),
            "{:?}",
            ran.result
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_job_without_declared_artifacts_may_name_one_after_itself() -> Result<()> {
        const RELEASE: &str = r#"local muros = require("muros")
muros.job {
    name = "release",
    run = function(step)
        step.artifact("release", { "input.txt" })
    end,
}
"#;
        let files = [(".muros.lua", RELEASE)];
        let lua = Some(planned_from(RELEASE, &files)?);
        let job = ("release", Vec::new());
        let ran = cached_as(job, "", 30, &files, lua, None, Caches::default()).await?;
        assert_eq!(
            ran.result,
            Frame::Result {
                code: Some(0),
                error: None
            }
        );
        assert_eq!(ran.artifacts.keys().collect::<Vec<_>>(), ["release"]);
        assert_eq!(listing(&ran.artifacts["release"])?, ["input.txt"]);

        let own = LUA.replace(
            "step.artifact(\"dist\", { \"input.txt\" })",
            "step.artifact(\"test\", { \"input.txt\" })",
        );
        let files = [(".muros.lua", own.as_str())];
        let ran = session("", 30, &files, Some(planned_from(&own, &files)?)).await?;
        assert!(
            matches!(&ran.result, Frame::Result { error: Some(error), .. } if error.contains("reserved for its declared artifacts")),
            "{:?}",
            ran.result
        );
        Ok(())
    }

    #[tokio::test]
    async fn files_read_the_commit_even_after_commands_change_the_checkout() -> Result<()> {
        const EDIT: &str = r#"local muros = require("muros")
muros.job {
    name = "edit",
    run = function(step)
        step.sh("echo changed-by-a-step > input.txt")
        assert(step.capture("cat input.txt") == "changed-by-a-step")
        local seen = muros.files.read("input.txt")
        assert(seen == "from-source", seen)
    end,
}
"#;
        let files = [(".muros.lua", EDIT)];
        let lua = Some(planned_from(EDIT, &files)?);
        let ran = cached_as(
            ("edit", Vec::new()),
            "",
            30,
            &files,
            lua,
            None,
            Caches::default(),
        )
        .await?;
        assert_eq!(
            ran.result,
            Frame::Result {
                code: Some(0),
                error: None
            },
            "{}",
            String::from_utf8_lossy(&ran.logs)
        );
        Ok(())
    }

    #[tokio::test]
    async fn emit_data_must_be_a_table() -> Result<()> {
        const SCALAR: &str = r#"local muros = require("muros")
muros.job { name = "notify", run = function(step) step.emit("note", "plain text") end }
"#;
        let files = [(".muros.lua", SCALAR)];
        let lua = Some(planned_from(SCALAR, &files)?);
        let ran = cached_as(
            ("notify", Vec::new()),
            "",
            30,
            &files,
            lua,
            None,
            Caches::default(),
        )
        .await?;
        assert!(
            matches!(&ran.result, Frame::Result { error: Some(error), .. } if error.contains("step.emit data must be a table")),
            "{:?}",
            ran.result
        );
        assert!(ran.emits.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn caches_restore_own_or_default_and_save_only_when_writable() -> Result<()> {
        let own = tempfile::tempdir()?;
        let default = tempfile::tempdir()?;
        std::fs::create_dir_all(default.path().join("deps/source/target"))?;
        std::fs::write(
            default.path().join("deps/source/target/marker"),
            "from-default",
        )?;
        let cache = crate::server::core::jobs::Cache {
            key: "deps".into(),
            paths: vec!["target".into(), "~/.cache/tool".into()],
        };
        let writable = Caches {
            own: Some(own.path().into()),
            fallback: Some(default.path().into()),
        };
        let ran = cached(
            "test \"$(cat target/marker)\" = from-default; echo own > target/marker; mkdir -p ~/.cache/tool; echo home > ~/.cache/tool/state",
            30,
            &[],
            None,
            Some(cache.clone()),
            writable.clone(),
        )
        .await?;
        let text = String::from_utf8(ran.logs)?;
        assert_eq!(
            ran.result,
            Frame::Result {
                code: Some(0),
                error: None
            },
            "{text}"
        );
        assert!(
            text.contains("restored cache deps from the default branch"),
            "{text}"
        );
        assert!(text.contains("saved cache deps"), "{text}");
        assert_eq!(
            std::fs::read_to_string(own.path().join("deps/source/target/marker"))?.trim(),
            "own"
        );
        let ran = cached(
            "test \"$(cat target/marker)\" = own; test \"$(cat ~/.cache/tool/state)\" = home",
            30,
            &[],
            None,
            Some(cache.clone()),
            writable.clone(),
        )
        .await?;
        let text = String::from_utf8(ran.logs)?;
        assert_eq!(
            ran.result,
            Frame::Result {
                code: Some(0),
                error: None
            },
            "{text}"
        );
        assert!(text.contains("restored cache deps from this ref"), "{text}");
        let entry = own.path().join("deps");
        let old = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000);
        std::fs::File::open(&entry)?.set_modified(old)?;
        cached("exit 1", 30, &[], None, Some(cache.clone()), writable).await?;
        assert!(std::fs::metadata(&entry)?.modified()? > old + Duration::from_secs(86400));
        let readonly = Caches {
            own: None,
            fallback: Some(default.path().into()),
        };
        let ran = cached(
            "echo poisoned > target/marker",
            30,
            &[],
            None,
            Some(cache),
            readonly,
        )
        .await?;
        let text = String::from_utf8(ran.logs)?;
        assert!(
            text.contains("is not saved: this run cannot write caches"),
            "{text}"
        );
        assert_eq!(
            std::fs::read_to_string(default.path().join("deps/source/target/marker"))?,
            "from-default"
        );
        Ok(())
    }

    #[test]
    fn declared_patterns_archive_each_file_once() -> Result<()> {
        let source = tempfile::tempdir()?;
        for path in ["out/a", "out/b/c", "out-x", "top"] {
            let path = source.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(path, "x")?;
        }
        let run = |script: &str, args: &[&std::ffi::OsStr]| {
            std::process::Command::new(which("bash"))
                .arg("-c")
                .arg(script)
                .arg("muros-step")
                .arg("/nonexistent")
                .arg(source.path())
                .args(args)
                .output()
        };
        let patterns = ["out/a", "out/**", "top", "top", "out-*"].map(std::ffi::OsStr::new);
        let matched = run(MATCHES, &patterns)?;
        assert!(matched.status.success(), "{matched:?}");
        let list = declared(source.path(), &matched.stdout);
        assert_eq!(list, b"out\0out-x\0top\0");
        let listed = source.path().join("list");
        std::fs::write(&listed, list)?;
        let archive = run(LISTED, &[listed.as_os_str()])?;
        assert!(archive.status.success(), "{archive:?}");
        assert_eq!(
            listing(&archive.stdout)?,
            ["out-x", "out/", "out/a", "out/b/", "out/b/c", "top"]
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
