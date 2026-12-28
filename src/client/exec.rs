use std::{
    collections::{BTreeMap, HashMap, HashSet},
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use crate::{
    client::http::Api,
    server::{
        api::exec::InlineExecSpec,
        cas,
        core::{
            artifacts::Artifact,
            envs,
            job_protocol::{self, Frame, LuaJob, Need},
            jobs::{JobSpec, Resources},
            recipes::{self, Limits, RunContext},
            repo_config::RepoConfig,
        },
    },
};
use anyhow::{Context, Result, bail, ensure};
use reqwest::Method;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

const DEFAULT_NIXPKGS: &str = "github:NixOS/nixpkgs/nixos-unstable";
const MAX_UPLOAD_BATCH_BYTES: usize = 32 * 1024 * 1024;
const MAX_EXTRACT_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_EXTRACT_ENTRIES: usize = 100_000;
const MAX_SYMLINK_HOPS: usize = 40;

pub struct Options {
    pub targets: Vec<String>,
    pub list: bool,
    pub json: bool,
    pub remote: bool,
    pub repo: Option<String>,
    pub system: Option<String>,
    pub builder: Option<String>,
    pub labels: Vec<String>,
    pub shell: Option<String>,
    pub packages: Vec<String>,
    pub cache: Vec<String>,
    pub cache_key: Option<String>,
    pub artifacts: Vec<String>,
    pub sh: Option<String>,
    pub no_network: bool,
    pub timeout: Option<Duration>,
    pub memory: Option<String>,
    pub cpus: Option<u32>,
    pub extract: Option<PathBuf>,
    pub out: Option<PathBuf>,
    pub out_link: Option<PathBuf>,
    pub no_cache: bool,
    pub watch: bool,
    pub event: String,
    pub tag: Option<String>,
    pub inputs: Vec<(String, String)>,
    pub secrets: Vec<(String, String)>,
    pub only: bool,
    pub sandbox: bool,
    pub command: Vec<String>,
}

pub fn shell_join(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            if !arg.is_empty()
                && arg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_./:=+@,%".contains(&b))
            {
                arg.clone()
            } else {
                format!("'{}'", arg.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn inline_spec_from_options(options: &Options) -> Result<Option<InlineExecSpec>> {
    let has_inline = options.sh.is_some() || !options.command.is_empty();
    let has_inline_flags = options.shell.is_some()
        || !options.packages.is_empty()
        || !options.cache.is_empty()
        || options.cache_key.is_some()
        || !options.artifacts.is_empty()
        || options.no_network
        || options.timeout.is_some()
        || options.memory.is_some()
        || options.cpus.is_some();

    if !has_inline {
        ensure!(
            !has_inline_flags,
            "inline job flags (--shell, -p/--packages, --cache, --artifact, --no-network, --timeout, --memory, --cpus) require -- <CMD...> or --sh <SCRIPT>"
        );
        return Ok(None);
    }
    ensure!(
        options.targets.is_empty(),
        "cannot combine .cast.lua target names with an inline command (-- <CMD...> or --sh)"
    );
    ensure!(
        !options.list,
        "--list cannot be combined with an inline command"
    );
    let run = match &options.sh {
        Some(script) => script.clone(),
        None => shell_join(&options.command),
    };
    let resources = if options.memory.is_some() || options.cpus.is_some() {
        Some(Resources {
            memory: options.memory.clone(),
            cpus: options.cpus,
        })
    } else {
        None
    };
    Ok(Some(InlineExecSpec {
        run,
        shell: options.shell.clone(),
        packages: options.packages.clone(),
        cache_key: options.cache_key.clone(),
        cache_paths: options.cache.clone(),
        artifacts: options.artifacts.clone(),
        network: !options.no_network,
        timeout_seconds: options.timeout.map(|d| d.as_secs()),
        resources,
    }))
}

async fn find_project_root(cwd: &Path) -> Result<PathBuf> {
    if let Ok(top) = git(cwd, &["rev-parse", "--show-toplevel"]).await {
        return Ok(PathBuf::from(top));
    }
    let mut cursor = Some(cwd);
    while let Some(dir) = cursor {
        if dir.join(recipes::SOURCE_NAME).is_file() || dir.join("flake.nix").is_file() {
            return Ok(dir.to_path_buf());
        }
        cursor = dir.parent();
    }
    Ok(cwd.to_path_buf())
}

async fn git(root: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .await
        .context("running git")?;
    ensure!(
        output.status.success(),
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

async fn context(root: &Path, options: &Options) -> Result<RunContext> {
    let commit = git(root, &["rev-parse", "HEAD"])
        .await
        .unwrap_or_else(|_| "0".repeat(40));
    let branch = git(root, &["rev-parse", "--abbrev-ref", "HEAD"])
        .await
        .unwrap_or_else(|_| "main".into());
    let default_branch = git(
        root,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    )
    .await
    .ok()
    .and_then(|name| name.split_once('/').map(|(_, branch)| branch.to_owned()))
    .unwrap_or_else(|| "main".into());
    let mut context = RunContext {
        branch,
        commit,
        default_branch,
        tag: options.tag.clone(),
        event: options.event.clone(),
        inputs: options.inputs.iter().cloned().collect(),
        ..Default::default()
    };
    if root.join(".git").exists()
        && let Ok(changed) = crate::server::core::git::Git::default()
            .changed_files(root)
            .await
    {
        context.changes(changed);
    }
    Ok(context)
}

fn order_many(
    jobs: &[JobSpec],
    targets: &[String],
    only: bool,
) -> Result<(Vec<JobSpec>, Vec<String>)> {
    let mut ordered = Vec::new();
    let mut recipes = Vec::new();
    let mut seen_jobs = HashSet::new();
    let mut seen_recipes = HashSet::new();
    for target in targets {
        let (sub_jobs, sub_recipes) = order(jobs, target, only)?;
        for job in sub_jobs {
            if seen_jobs.insert(job.name.clone()) {
                ordered.push(job);
            }
        }
        for rec in sub_recipes {
            if seen_recipes.insert(rec.clone()) {
                recipes.push(rec);
            }
        }
    }
    Ok((ordered, recipes))
}

fn order(jobs: &[JobSpec], target: &str, only: bool) -> Result<(Vec<JobSpec>, Vec<String>)> {
    let names: HashSet<&str> = jobs.iter().map(|job| job.name.as_str()).collect();
    ensure!(
        names.contains(target),
        "no job named {target} for this context"
    );
    let mut ordered = Vec::new();
    let mut recipes = Vec::new();
    let mut seen = HashSet::new();
    fn visit<'a>(
        name: &'a str,
        jobs: &'a [JobSpec],
        names: &HashSet<&str>,
        seen: &mut HashSet<&'a str>,
        ordered: &mut Vec<JobSpec>,
        recipes: &mut Vec<String>,
    ) {
        if !seen.insert(name) {
            return;
        }
        let Some(job) = jobs.iter().find(|job| job.name == name) else {
            recipes.push(name.to_owned());
            return;
        };
        for need in &job.needs {
            if names.contains(need.as_str()) {
                visit(need, jobs, names, seen, ordered, recipes);
            } else if seen.insert(need) {
                recipes.push(need.clone());
            }
        }
        ordered.push(job.clone());
    }
    if only {
        let job = jobs.iter().find(|job| job.name == target).cloned();
        return Ok((job.into_iter().collect(), Vec::new()));
    }
    visit(target, jobs, &names, &mut seen, &mut ordered, &mut recipes);
    Ok((ordered, recipes))
}

async fn environments(root: &Path, jobs: &[JobSpec]) -> Result<BTreeMap<String, String>> {
    let locked: BTreeMap<String, String> = envs::flake_references(jobs)
        .into_iter()
        .map(|reference| (reference.clone(), reference))
        .collect();
    let select = envs::select(jobs, Some(DEFAULT_NIXPKGS), &locked)?;
    let expression = if root.join("flake.nix").is_file() {
        let flake_url = if root.join(".git").exists() {
            format!("git+file://{}", root.display())
        } else {
            format!("path:{}", root.display())
        };
        format!(
            "({select}) (builtins.getFlake {})",
            envs::nix_string(&flake_url)
        )
    } else {
        envs::standalone(&select)
    };
    let mut built = BTreeMap::new();
    for job in jobs {
        eprintln!("[cast: building the environment of {}]", job.name);
        let output = Command::new("nix")
            .args([
                "--extra-experimental-features",
                "nix-command flakes",
                "build",
                "--no-link",
                "--print-out-paths",
                "--impure",
                "--expr",
            ])
            .arg(format!("({expression}).{}", envs::nix_string(&job.name)))
            .stderr(Stdio::inherit())
            .output()
            .await
            .context("running nix build")?;
        ensure!(
            output.status.success(),
            "building the environment of {} failed",
            job.name
        );
        let path = String::from_utf8(output.stdout)?.trim().to_owned();
        built.insert(job.name.clone(), path);
    }
    Ok(built)
}

async fn recipe(
    root: &Path,
    config: &crate::server::core::repo_config::RepoConfig,
    name: &str,
) -> Result<Option<Value>> {
    let Some(recipe) = config
        .recipes
        .iter()
        .flatten()
        .find(|recipe| recipe.name == name)
    else {
        bail!("{name} is neither a job nor a recipe");
    };
    let Some(attribute) = &recipe.attribute else {
        return discovered(root, recipe).await;
    };
    eprintln!("[cast: building recipe {name} ({attribute})]");
    let flake = root.join(&recipe.flake_dir);
    let output = Command::new("nix")
        .args([
            "--extra-experimental-features",
            "nix-command flakes",
            "build",
            "--no-link",
            "--json",
        ])
        .arg(format!("{}#{attribute}", flake.display()))
        .stderr(Stdio::inherit())
        .output()
        .await?;
    if !output.status.success() {
        return Ok(None);
    }
    let built: Vec<Value> = serde_json::from_slice(&output.stdout)?;
    Ok(Some(match built.as_slice() {
        [single] => single["outputs"].clone(),
        many => Value::Array(many.iter().map(|item| item["outputs"].clone()).collect()),
    }))
}

/// Builds a recipe without an `attribute` the way the server discovers it: every derivation
/// of this system under its discovery roots, keyed by attribute path.
async fn discovered(
    root: &Path,
    recipe: &crate::server::core::repo_config::Recipe,
) -> Result<Option<Value>> {
    let expression = recipe
        .config()
        .discovery_expression()
        .context("recipe has no discovery roots")?;
    let flake = root.join(&recipe.flake_dir).canonicalize()?;
    let url = format!("git+file://{}", flake.display());
    let system = recipes::native_system();
    let collect = format!(
        "let flake = builtins.getFlake {url}; selected = ({expression}) flake;
           collect = path: value:
             if (value.type or null) == \"derivation\" then
               (if value.system == {system} then [ {{ attr = path; drv = value.drvPath; }} ] else [ ])
             else if builtins.isAttrs value then
               builtins.concatLists (builtins.attrValues (builtins.mapAttrs
                 (name: child: collect (if path == \"\" then name else path + \".\" + name) child) value))
             else [ ];
         in collect \"\" selected",
        url = crate::server::core::envs::nix_string(&url),
        system = crate::server::core::envs::nix_string(&system),
    );
    eprintln!(
        "[cast: discovering recipe {} in {}]",
        recipe.name,
        flake.display()
    );
    let output = Command::new("nix")
        .args([
            "--extra-experimental-features",
            "nix-command flakes",
            "eval",
            "--impure",
            "--json",
            "--expr",
        ])
        .arg(&collect)
        .stderr(Stdio::inherit())
        .output()
        .await?;
    if !output.status.success() {
        return Ok(None);
    }
    let found: Vec<Value> = serde_json::from_slice(&output.stdout)?;
    let mut outputs = serde_json::Map::new();
    for entry in found {
        let (attr, drv) = (
            entry["attr"].as_str().unwrap_or_default(),
            entry["drv"].as_str().unwrap_or_default(),
        );
        eprintln!("[cast: building {attr}]");
        let built = Command::new("nix")
            .args([
                "--extra-experimental-features",
                "nix-command flakes",
                "build",
                "--no-link",
                "--json",
            ])
            .arg(format!("{drv}^*"))
            .stderr(Stdio::inherit())
            .output()
            .await?;
        if !built.status.success() {
            return Ok(None);
        }
        let built: Vec<Value> = serde_json::from_slice(&built.stdout)?;
        outputs.insert(
            attr.to_owned(),
            built
                .first()
                .map(|item| item["outputs"].clone())
                .unwrap_or_default(),
        );
    }
    Ok(Some(Value::Object(outputs)))
}

fn step_command(workspace: &Path, sandbox: bool) -> Result<Command> {
    let step = std::env::current_exe()?;
    let bwrap = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|directory| directory.join("bwrap"))
        .find(|path| path.is_file());
    let mut command = match (sandbox, bwrap) {
        (true, Some(bwrap)) => {
            let mut command = Command::new(bwrap);
            command
                .args([
                    "--die-with-parent",
                    "--unshare-pid",
                    "--unshare-ipc",
                    "--unshare-uts",
                ])
                .args(["--ro-bind", "/nix", "/nix", "--ro-bind", "/etc", "/etc"])
                .args([
                    "--ro-bind-try",
                    "/bin",
                    "/bin",
                    "--ro-bind-try",
                    "/usr",
                    "/usr",
                ])
                .args([
                    "--ro-bind-try",
                    "/run/systemd/resolve",
                    "/run/systemd/resolve",
                ])
                .args(["--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp"])
                .arg("--bind")
                .arg(workspace)
                .arg(workspace)
                .arg("--ro-bind")
                .arg(&step)
                .arg(&step)
                .arg("--")
                .arg(&step);
            command
        }
        (true, None) => bail!("bwrap is not in PATH; install bubblewrap or pass --no-sandbox"),
        (false, _) => Command::new(&step),
    };
    command
        .arg("step")
        .arg("--stdio")
        .arg("--workspace")
        .arg(workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    Ok(command)
}

async fn source(root: &Path) -> Result<Vec<u8>> {
    if root.join(".git").exists() {
        let files = Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ])
            .output()
            .await?;
        ensure!(files.status.success(), "listing repository files failed");
        let mut tar = Command::new("tar")
            .arg("-C")
            .arg(root)
            .args(["--null", "--ignore-failed-read", "-cf", "-", "-T", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut stdin = tar.stdin.take().context("tar stdin")?;
        stdin.write_all(&files.stdout).await?;
        drop(stdin);
        let output = tar.wait_with_output().await?;
        ensure!(output.status.success(), "archiving the working tree failed");
        return Ok(output.stdout);
    }

    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
        let (manifest, _) = cas::scan_local_workspace(&root)?;
        let mut builder = tar::Builder::new(Vec::new());
        for file in &manifest.files {
            let bytes = std::fs::read(root.join(&file.path))?;
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_size(bytes.len() as u64);
            header.set_mode(file.mode);
            header.set_mtime(0);
            header.set_cksum();
            builder.append_data(&mut header, &file.path, bytes.as_slice())?;
        }
        for link in &manifest.symlinks {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            builder.append_link(&mut header, &link.path, &link.target)?;
        }
        builder.finish()?;
        Ok(builder.into_inner()?)
    })
    .await?
}

type Finished = (Need, Vec<(String, PathBuf)>);

struct Ran {
    code: Option<i32>,
    outputs: BTreeMap<String, String>,
    artifacts: Vec<(String, PathBuf)>,
}

#[allow(clippy::too_many_arguments)]
async fn run_job(
    job: &JobSpec,
    environment: &str,
    context: &RunContext,
    tree: &[u8],
    needs: &BTreeMap<String, Finished>,
    recipes: &BTreeMap<String, Value>,
    secrets: &BTreeMap<String, String>,
    scratch: &Path,
    sandbox: bool,
) -> Result<Ran> {
    let workspace = tempfile::tempdir_in(scratch)?;
    let mut child = step_command(workspace.path(), sandbox)?.spawn()?;
    let mut input = child.stdin.take().context("step stdin")?;
    let mut output = child.stdout.take().context("step stdout")?;
    let inputs: Vec<(job_protocol::Input, &PathBuf)> = job
        .needs
        .iter()
        .filter_map(|need| Some((need, &needs.get(need)?.1)))
        .flat_map(|(need, artifacts)| {
            artifacts.iter().map(move |(name, path)| {
                let input = job_protocol::Input {
                    job: need.clone(),
                    artifact: (name != need).then(|| name.clone()),
                };
                (input, path)
            })
        })
        .collect();
    let granted: BTreeMap<_, _> = job
        .secrets
        .iter()
        .map(|name| {
            secrets
                .get(name)
                .map(|value| (name.clone(), value.clone()))
                .with_context(|| format!("job {} needs --secret {name}=...", job.name))
        })
        .collect::<Result<_>>()?;
    let spec = Frame::Spec {
        version: job_protocol::VERSION,
        job: job.name.clone(),
        environment: environment.into(),
        timeout_seconds: job.timeout_seconds,
        inputs: inputs.iter().map(|(input, _)| input.clone()).collect(),
        artifacts: job.artifacts.clone(),
        lua: job.function,
        base: false,
        cache: job.cache.clone(),
    };
    job_protocol::write(&mut input, &spec, job.run.as_bytes()).await?;
    job_protocol::write(&mut input, &Frame::Secrets, &serde_json::to_vec(&granted)?).await?;
    if job.function {
        let lua = LuaJob {
            source: recipes::SOURCE_NAME.into(),
            context: context.clone(),
            digest: job.digest()?,
            system: recipes::native_system(),
            limits: Limits::default(),
            recipes: job
                .needs
                .iter()
                .filter_map(|name| Some((name.clone(), recipes.get(name)?.clone())))
                .collect(),
            needs: job
                .needs
                .iter()
                .filter_map(|name| Some((name.clone(), needs.get(name)?.0.clone())))
                .collect(),
        };
        job_protocol::write(
            &mut input,
            &Frame::Context,
            &job_protocol::json_payload(&lua, "the Lua context")?,
        )
        .await?;
    }
    for chunk in tree.chunks(job_protocol::PAYLOAD_LIMIT) {
        job_protocol::write(&mut input, &Frame::Source, chunk).await?;
    }
    job_protocol::write(&mut input, &Frame::Source, b"").await?;
    for (_, path) in &inputs {
        let mut file = tokio::fs::File::open(path).await?;
        let mut chunk = vec![0; 512 * 1024];
        loop {
            let count = file.read(&mut chunk).await?;
            if count == 0 {
                break;
            }
            job_protocol::write(&mut input, &Frame::Input, &chunk[..count]).await?;
        }
        job_protocol::write(&mut input, &Frame::Input, b"").await?;
    }
    let mut outputs = BTreeMap::new();
    let mut artifact: Option<(String, PathBuf, tokio::fs::File)> = None;
    let mut stored = Vec::new();
    let directory = scratch.join(&job.name);
    let mut stdout = tokio::io::stdout();
    let mut frames = job_protocol::Reader::new(&mut output);
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    let code = loop {
        tokio::select! {
            frame = frames.next() => match frame?.context("cast-step closed the session")? {
                (Frame::Log, bytes) => {
                    stdout.write_all(&bytes).await?;
                    stdout.flush().await?;
                }
                (Frame::Event { name, phase, millis }, _) => {
                    stdout.write_all(job_protocol::marker(&name, phase, millis).as_bytes()).await?;
                    stdout.flush().await?;
                }
                (Frame::Output { key }, value) => {
                    outputs.insert(key, String::from_utf8(value)?);
                }
                (Frame::Emit { event }, data) => {
                    let data: Value = serde_json::from_slice(&data)?;
                    eprintln!("[cast: emit {event} {data}]");
                }
                (Frame::Artifact { name }, bytes) if bytes.is_empty() => {
                    let (current, path, mut file) = artifact.take().context("empty artifact")?;
                    ensure!(current == name, "artifact {name} interleaves with {current}");
                    file.flush().await?;
                    let linked = crate::server::core::artifacts::inspect(&path)?.nix_linked;
                    if let Some(first) = linked.first() {
                        eprintln!("[cast: warning: {} file(s) of artifact {name} need /nix/store on the target host, such as {first}]", linked.len());
                    }
                    stored.push((name, path));
                }
                (Frame::Artifact { name }, bytes) => {
                    if artifact.is_none() {
                        if name != job.name {
                            crate::server::core::artifacts::validate_name(&name)?;
                        }
                        tokio::fs::create_dir_all(&directory).await?;
                        let path = directory.join(crate::server::core::artifacts::file_name(&name));
                        artifact = Some((name.clone(), path.clone(), tokio::fs::File::create(&path).await?));
                    }
                    let (current, _, file) = artifact.as_mut().expect("artifact file");
                    ensure!(*current == name, "artifact {name} interleaves with {current}");
                    file.write_all(&bytes).await?;
                }
                (Frame::Result { code, error }, _) => {
                    if let Some(error) = error {
                        eprintln!("[cast: job {} failed: {error}]", job.name);
                    }
                    break code;
                }
                (other, _) => bail!("unexpected frame from cast-step: {other:?}"),
            },
            _ = &mut interrupt => {
                let _ = job_protocol::write(&mut input, &Frame::Cancel, b"").await;
            }
        }
    };
    drop(input);
    let _ = child.wait().await;
    Ok(Ran {
        code,
        outputs,
        artifacts: stored,
    })
}

fn load_secrets(pairs: &[(String, String)]) -> Result<BTreeMap<String, String>> {
    pairs
        .iter()
        .map(|(name, value)| match value.strip_prefix('@') {
            Some(path) => Ok((
                name.clone(),
                std::fs::read_to_string(path)
                    .with_context(|| format!("reading the secret file {path}"))?
                    .trim_end_matches(['\r', '\n'])
                    .to_owned(),
            )),
            None => Ok((name.clone(), value.clone())),
        })
        .collect()
}

fn ensure_safe_parent(canonical_dest: &Path, clean: &Path) -> Result<PathBuf> {
    let mut current = canonical_dest.to_path_buf();
    if let Some(parent) = clean.parent() {
        for comp in parent.components() {
            match comp {
                Component::Normal(part) => {
                    current.push(part);
                    match std::fs::symlink_metadata(&current) {
                        Ok(meta) => {
                            ensure!(
                                !meta.file_type().is_symlink(),
                                "refusing symlink ancestor component {}",
                                current.display()
                            );
                            ensure!(
                                meta.is_dir(),
                                "refusing non-directory ancestor {}",
                                current.display()
                            );
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            std::fs::create_dir(&current)?;
                        }
                        Err(err) => return Err(err.into()),
                    }
                }
                Component::CurDir => {}
                _ => bail!("refusing unsafe ancestor path {}", clean.display()),
            }
        }
    }
    let real_parent = std::fs::canonicalize(&current)?;
    ensure!(
        real_parent.starts_with(canonical_dest),
        "refusing extraction outside destination: {}",
        real_parent.display()
    );
    Ok(real_parent)
}

fn verify_symlink_contained(
    canonical_dest: &Path,
    real_parent: &Path,
    link_target: &Path,
) -> Result<()> {
    ensure!(
        !link_target.is_absolute(),
        "refusing absolute symlink target {}",
        link_target.display()
    );
    let mut current = real_parent.to_path_buf();
    let mut pending: std::collections::VecDeque<PathBuf> = link_target
        .components()
        .map(|c| PathBuf::from(c.as_os_str()))
        .collect();
    let mut hops = 0usize;
    while let Some(part) = pending.pop_front() {
        let Some(comp) = part.components().next() else {
            continue;
        };
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                ensure!(
                    current != canonical_dest && current.pop(),
                    "refusing symlink escaping destination: {}",
                    link_target.display()
                );
                ensure!(
                    current.starts_with(canonical_dest),
                    "refusing symlink escaping destination: {}",
                    link_target.display()
                );
            }
            Component::Normal(name) => {
                current.push(name);
                if let Ok(meta) = std::fs::symlink_metadata(&current)
                    && meta.file_type().is_symlink()
                {
                    hops += 1;
                    ensure!(
                        hops <= MAX_SYMLINK_HOPS,
                        "refusing symlink loop while validating {}",
                        link_target.display()
                    );
                    let next_target = std::fs::read_link(&current)?;
                    ensure!(
                        !next_target.is_absolute(),
                        "refusing chained absolute symlink target {}",
                        next_target.display()
                    );
                    current.pop();
                    let next_parts: Vec<PathBuf> = next_target
                        .components()
                        .map(|c| PathBuf::from(c.as_os_str()))
                        .collect();
                    for item in next_parts.into_iter().rev() {
                        pending.push_front(item);
                    }
                }
            }
            _ => bail!("refusing unsafe symlink target {}", link_target.display()),
        }
    }
    ensure!(
        current.starts_with(canonical_dest),
        "refusing symlink escaping destination: {}",
        link_target.display()
    );
    Ok(())
}

/// Atomically extracts a tar archive into `dest`, rejecting path traversal, absolute paths,
/// chained symlink escapes, special device/FIFO nodes, and oversized archives.
pub fn extract_tar_safely<R: std::io::Read>(reader: R, dest: &Path) -> Result<Vec<PathBuf>> {
    extract_tar_safely_with_limits(reader, dest, MAX_EXTRACT_BYTES, MAX_EXTRACT_ENTRIES)
}

fn extract_tar_safely_with_limits<R: std::io::Read>(
    reader: R,
    dest: &Path,
    max_bytes: u64,
    max_entries: usize,
) -> Result<Vec<PathBuf>> {
    use std::io::Read;
    std::fs::create_dir_all(dest)?;
    let canonical_dest = std::fs::canonicalize(dest)?;
    let mut archive = tar::Archive::new(reader);
    let mut extracted = Vec::new();
    let mut created_symlinks: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::new();
    let mut total_bytes = 0u64;
    let mut entry_count = 0usize;

    for entry in archive.entries()? {
        entry_count += 1;
        ensure!(
            entry_count <= max_entries,
            "tar archive exceeds maximum entry count ({max_entries})"
        );
        let mut entry = entry?;
        let rel = entry.path()?.into_owned();
        ensure!(
            !rel.is_absolute(),
            "refusing absolute tar entry {}",
            rel.display()
        );
        let mut clean = PathBuf::new();
        for comp in rel.components() {
            match comp {
                Component::Normal(part) => clean.push(part),
                Component::CurDir => {}
                _ => bail!("refusing unsafe tar path {}", rel.display()),
            }
        }
        if clean.as_os_str().is_empty() {
            continue;
        }
        let real_parent = ensure_safe_parent(&canonical_dest, &clean)?;
        let file_name = clean.file_name().context("tar entry missing file name")?;
        let target = real_parent.join(file_name);

        match entry.header().entry_type() {
            tar::EntryType::Directory => match std::fs::symlink_metadata(&target) {
                Ok(meta) => {
                    ensure!(
                        !meta.file_type().is_symlink() && meta.is_dir(),
                        "refusing to overwrite non-directory with directory {}",
                        clean.display()
                    );
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::create_dir(&target)?;
                }
                Err(err) => return Err(err.into()),
            },
            tar::EntryType::Regular => {
                if let Ok(meta) = std::fs::symlink_metadata(&target) {
                    ensure!(
                        !meta.file_type().is_symlink() && !meta.is_dir(),
                        "refusing to overwrite symlink or directory at {}",
                        clean.display()
                    );
                }
                let remaining = max_bytes.saturating_sub(total_bytes);
                let mut tmp = tempfile::NamedTempFile::new_in(&real_parent)?;
                let copied = std::io::copy(
                    &mut (&mut entry).take(remaining.saturating_add(1)),
                    &mut tmp,
                )?;
                ensure!(
                    copied <= remaining,
                    "tar archive exceeds maximum extracted size ({max_bytes} bytes)"
                );
                total_bytes = total_bytes.saturating_add(copied);
                let mode = entry.header().mode().unwrap_or(0o644) & 0o777;
                let _ = tmp
                    .as_file()
                    .set_permissions(std::fs::Permissions::from_mode(mode));
                tmp.persist(&target)
                    .map_err(|e| anyhow::anyhow!("persisting {}: {}", target.display(), e.error))?;
                extracted.push(clean);
            }
            tar::EntryType::Symlink => {
                let link_target = entry
                    .link_name()?
                    .context("symlink tar entry missing target")?
                    .into_owned();
                verify_symlink_contained(&canonical_dest, &real_parent, &link_target)?;
                if let Ok(meta) = std::fs::symlink_metadata(&target) {
                    ensure!(
                        !meta.is_dir(),
                        "refusing to replace directory with symlink {}",
                        clean.display()
                    );
                    std::fs::remove_file(&target)?;
                }
                std::os::unix::fs::symlink(&link_target, &target)?;
                created_symlinks.push((real_parent, target, link_target));
                extracted.push(clean);
            }
            other => bail!("refusing unsupported tar entry type {other:?}"),
        }
    }

    for (real_parent, link_path, link_target) in &created_symlinks {
        if let Err(err) = verify_symlink_contained(&canonical_dest, real_parent, link_target) {
            let _ = std::fs::remove_file(link_path);
            return Err(err);
        }
    }
    Ok(extracted)
}

fn validate_single_name(name: &str, label: &str) -> Result<String> {
    ensure!(
        !name.is_empty()
            && !name.contains(['/', '\\'])
            && !name.chars().any(char::is_control)
            && name != "."
            && name != "..",
        "invalid {label} {name:?}"
    );
    let comps: Vec<_> = Path::new(name).components().collect();
    ensure!(
        comps.len() == 1 && matches!(comps[0], Component::Normal(_)),
        "invalid {label} {name:?}"
    );
    Ok(name.to_owned())
}

async fn download_to_temp(
    mut response: reqwest::Response,
    max_bytes: u64,
    dir: Option<&Path>,
) -> Result<tempfile::NamedTempFile> {
    use std::io::Write;
    let mut tmp = match dir {
        Some(d) => tempfile::NamedTempFile::new_in(d)?,
        None => tempfile::NamedTempFile::new()?,
    };
    let mut total = 0u64;
    while let Some(chunk) = response.chunk().await? {
        total = total
            .checked_add(chunk.len() as u64)
            .context("download size overflow")?;
        ensure!(
            total <= max_bytes,
            "downloaded payload exceeds safety bound ({max_bytes} bytes)"
        );
        tmp.write_all(&chunk)?;
    }
    tmp.flush()?;
    Ok(tmp)
}

fn print_target_list(config: &RepoConfig, as_json: bool) -> Result<()> {
    let mut entries = Vec::new();
    for recipe in config.recipes.clone().unwrap_or_default() {
        entries.push(json!({
            "name": recipe.name,
            "kind": "recipe",
            "desc": recipe.desc,
            "attribute": recipe.attribute,
            "flake_dir": recipe.flake_dir,
        }));
    }
    for job in config.jobs.clone().unwrap_or_default() {
        entries.push(json!({
            "name": job.name,
            "kind": "job",
            "desc": job.desc,
            "system": job.system,
            "needs": job.needs,
            "inputs": job.inputs,
            "artifacts": job.artifacts,
            "cacheable": job.is_action_cacheable(),
        }));
    }
    if as_json {
        println!("{}", serde_json::to_string_pretty(&entries)?);
        return Ok(());
    }
    if entries.is_empty() {
        println!("(no jobs or recipes registered in .cast.lua)");
        return Ok(());
    }
    for item in &entries {
        let name = item["name"].as_str().unwrap_or("");
        let kind = item["kind"].as_str().unwrap_or("");
        let desc = item["desc"].as_str().unwrap_or("");
        if desc.is_empty() {
            println!("{name:<24} [{kind}]");
        } else {
            println!("{name:<24} [{kind}]  {desc}");
        }
    }
    Ok(())
}

pub async fn exec(options: Options, api: Option<Api>) -> Result<u8> {
    let cwd = std::env::current_dir()?;
    let root = find_project_root(&cwd).await?;

    let inline = inline_spec_from_options(&options)?;

    if options.list {
        let context = context(&root, &options).await?;
        let report = if options.sandbox {
            let executable = std::env::current_exe()?;
            crate::server::core::lua_worker::load(&root, context, Limits::default(), &executable)
                .await?
        } else {
            recipes::evaluate(&root, recipes::SOURCE_NAME, &context, &Limits::default())
        };
        let config = report.config()?;
        print_target_list(&config, options.json)?;
        return Ok(0);
    }

    ensure!(
        inline.is_some() || !options.targets.is_empty(),
        "specify at least one job/recipe name, -- <CMD...>, --sh <SCRIPT>, or --list"
    );

    if options.watch {
        let mut last_hash = String::new();
        loop {
            let (manifest, _) = cas::scan_local_workspace(&root)?;
            let hash = manifest.manifest_hash()?;
            if hash != last_hash {
                last_hash = hash;
                let code = if options.remote {
                    exec_remote(
                        &root,
                        &options,
                        inline.as_ref(),
                        api.as_ref().context("remote API client")?,
                    )
                    .await?
                } else {
                    exec_local(&root, &options, inline.as_ref()).await?
                };
                eprintln!("[cast: watch run finished with exit {code}; waiting for changes...]");
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    if options.remote {
        exec_remote(
            &root,
            &options,
            inline.as_ref(),
            api.as_ref().context("remote API client")?,
        )
        .await
    } else {
        exec_local(&root, &options, inline.as_ref()).await
    }
}

async fn exec_remote(
    root: &Path,
    options: &Options,
    inline: Option<&InlineExecSpec>,
    api: &Api,
) -> Result<u8> {
    if let Some(link) = &options.out_link {
        ensure!(
            !link.to_string_lossy().starts_with('-'),
            "--out-link path cannot start with '-' (prefix with ./)"
        );
    }

    let root_clone = root.to_path_buf();
    let (manifest, by_hash) =
        tokio::task::spawn_blocking(move || cas::scan_local_workspace(&root_clone)).await??;
    let total_files = manifest.files.len();
    let hashes: Vec<String> = by_hash.keys().cloned().collect();

    let missing_resp = api
        .request(
            Method::POST,
            "cas/missing",
            Some(json!({ "hashes": hashes })),
        )
        .await
        .context("negotiating missing CAS blobs")?;
    let missing: Vec<String> = missing_resp["missing"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let mut uploaded_bytes = 0u64;
    if !missing.is_empty() {
        let mut batch = Vec::new();
        let mut batch_bytes = 0usize;
        for hash in &missing {
            let path = by_hash
                .get(hash)
                .with_context(|| format!("missing local file for hash {hash}"))?;
            let bytes = tokio::fs::read(path).await?;
            if !batch.is_empty() && batch_bytes + bytes.len() > MAX_UPLOAD_BATCH_BYTES {
                let encoded = cas::encode_blob_batch(&batch)?;
                uploaded_bytes += encoded.len() as u64;
                api.upload_bytes("cas/upload", "application/vnd.cast.cas-zstd", encoded)
                    .await?;
                batch.clear();
                batch_bytes = 0;
            }
            batch_bytes += bytes.len();
            batch.push(bytes);
        }
        if !batch.is_empty() {
            let encoded = cas::encode_blob_batch(&batch)?;
            uploaded_bytes += encoded.len() as u64;
            api.upload_bytes("cas/upload", "application/vnd.cast.cas-zstd", encoded)
                .await?;
        }
    }
    eprintln!(
        "[cast: synced {}/{} changed blobs ({} bytes compressed)]",
        missing.len(),
        total_files,
        uploaded_bytes
    );

    let secrets = load_secrets(&options.secrets)?;
    let project_key = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("default")
        .to_owned();
    let inputs: BTreeMap<String, String> = options.inputs.iter().cloned().collect();

    let submitted = api
        .request(
            Method::POST,
            "exec",
            Some(json!({
                "manifest": manifest,
                "targets": options.targets,
                "system": options.system,
                "builder": options.builder,
                "labels": options.labels,
                "inline": inline,
                "repo_hint": options.repo,
                "project_key": project_key,
                "inputs": inputs,
                "secrets": secrets,
                "only": options.only,
                "no_cache": options.no_cache,
            })),
        )
        .await
        .context("submitting remote exec")?;

    let run_id = crate::client::http::component(
        submitted["run_id"]
            .as_str()
            .context("server returned no run_id")?,
    )?
    .to_owned();
    eprintln!("[cast: remote run {run_id} queued]");

    let mut printed_logs = HashSet::<String>::new();
    let mut streaming: HashMap<String, tokio::task::JoinHandle<Result<()>>> = HashMap::new();
    let final_status: String = loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                for (_, handle) in streaming.drain() {
                    handle.abort();
                }
                eprintln!("\n[cast: cancelling remote run {run_id}...]");
                let _ = api.request(Method::POST, &format!("runs/{run_id}/cancel"), None).await;
                return Ok(130);
            }
            _ = tokio::time::sleep(Duration::from_millis(250)) => {}
        }

        let run = api
            .request(Method::GET, &format!("runs/{run_id}"), None)
            .await?;
        let status = run["status"].as_str().unwrap_or("unknown").to_owned();

        let jobs = api
            .request(Method::GET, &format!("runs/{run_id}/jobs"), None)
            .await?
            .as_array()
            .cloned()
            .unwrap_or_default();

        for job in &jobs {
            let Some(raw_job_id) = job["id"].as_str() else {
                continue;
            };
            let Ok(job_id) = crate::client::http::component(raw_job_id) else {
                continue;
            };
            let job_status = job["status"].as_str().unwrap_or("");
            let attr = job["attr"].as_str().unwrap_or("");
            let is_env = attr.starts_with("@env::");

            if job_status == "building"
                && !is_env
                && job["log_id"].is_string()
                && !streaming.contains_key(job_id)
                && !printed_logs.contains(job_id)
            {
                let builder_note = job["builder"]
                    .as_str()
                    .map(|b| format!(" on {b}"))
                    .unwrap_or_default();
                eprintln!("[cast: {attr} -> building{builder_note}]");
                let api_clone = api.clone();
                let id_owned = job_id.to_owned();
                let to_stderr = options.json;
                let handle = tokio::spawn(async move {
                    crate::client::logs::stream_job(&api_clone, &id_owned, to_stderr).await
                });
                streaming.insert(job_id.to_owned(), handle);
                printed_logs.insert(job_id.to_owned());
                continue;
            }

            if matches!(
                job_status,
                "succeeded" | "cached" | "failed" | "skipped" | "cancelled"
            ) && printed_logs.insert(job_id.to_owned())
            {
                eprintln!("[cast: {attr} -> {job_status}]");
                if (!is_env || job_status == "failed")
                    && let Ok(resp) = api
                        .response(Method::GET, &format!("jobs/{job_id}/log"), &[], None, true)
                        .await
                    && let Ok(text) = resp.text().await
                    && !text.is_empty()
                {
                    if options.json {
                        eprint!("{text}");
                        if !text.ends_with('\n') {
                            eprintln!();
                        }
                    } else {
                        print!("{text}");
                        if !text.ends_with('\n') {
                            println!();
                        }
                    }
                }
            }
        }

        if matches!(
            status.as_str(),
            "succeeded" | "cached" | "failed" | "cancelled"
        ) {
            for (job_id, handle) in streaming.drain() {
                match tokio::time::timeout(Duration::from_secs(5), handle).await {
                    Ok(Ok(Ok(()))) => {}
                    _ => {
                        if let Ok(resp) = api
                            .response(Method::GET, &format!("jobs/{job_id}/log"), &[], None, true)
                            .await
                            && let Ok(text) = resp.text().await
                            && !text.is_empty()
                        {
                            if options.json {
                                eprint!("{text}");
                            } else {
                                print!("{text}");
                            }
                        }
                    }
                }
            }
            if status == "failed"
                && let Ok(resp) = api
                    .response(Method::GET, &format!("runs/{run_id}/log"), &[], None, true)
                    .await
                && let Ok(text) = resp.text().await
                && !text.is_empty()
            {
                eprint!("{text}");
            }
            break status;
        }
    };

    let jobs = api
        .request(Method::GET, &format!("runs/{run_id}/jobs"), None)
        .await?
        .as_array()
        .cloned()
        .unwrap_or_default();

    let mut summary_artifacts = Vec::new();
    for job in &jobs {
        let Some(raw_job_id) = job["id"].as_str() else {
            continue;
        };
        let job_id = crate::client::http::component(raw_job_id)?;
        let attr = job["attr"].as_str().unwrap_or("");
        let status = job["status"].as_str().unwrap_or("");

        if let Some(raw_job_name) = attr.strip_prefix("@job::") {
            let job_name = validate_single_name(raw_job_name, "job name")?;
            let artifacts: Vec<Artifact> = api
                .request(Method::GET, &format!("jobs/{job_id}/artifacts"), None)
                .await
                .ok()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            for artifact in artifacts {
                let art_name = validate_single_name(&artifact.name, "artifact name")?;
                let resp = api
                    .response(
                        Method::GET,
                        &format!(
                            "jobs/{job_id}/artifacts/{}",
                            crate::client::http::component(&art_name)?
                        ),
                        &[],
                        None,
                        true,
                    )
                    .await?;

                if let Some(extract_dir) = &options.extract {
                    let target_dir = if extract_dir.is_relative() {
                        root.join(extract_dir)
                    } else {
                        extract_dir.clone()
                    };
                    let tmp = download_to_temp(resp, MAX_EXTRACT_BYTES, None).await?;
                    let files = tokio::task::spawn_blocking(move || -> Result<Vec<PathBuf>> {
                        let file = std::fs::File::open(tmp.path())?;
                        extract_tar_safely(file, &target_dir)
                    })
                    .await??;
                    let report_dir = if extract_dir.is_relative() {
                        root.join(extract_dir)
                    } else {
                        extract_dir.clone()
                    };
                    report_artifact(&artifact, &report_dir, files.len());
                } else if let Some(out_dir) = &options.out {
                    let target_dir = out_dir.join(&job_name).join(&art_name);
                    let tmp = download_to_temp(resp, MAX_EXTRACT_BYTES, None).await?;
                    let target_clone = target_dir.clone();
                    let files = tokio::task::spawn_blocking(move || -> Result<Vec<PathBuf>> {
                        let file = std::fs::File::open(tmp.path())?;
                        extract_tar_safely(file, &target_clone)
                    })
                    .await??;
                    report_artifact(&artifact, &target_dir, files.len());
                } else {
                    let dir = root.join(".cast-exec").join(&job_name);
                    std::fs::create_dir_all(&dir)?;
                    let saved = dir.join(crate::server::core::artifacts::file_name(&art_name));
                    let tmp = download_to_temp(resp, MAX_EXTRACT_BYTES, Some(&dir)).await?;
                    tmp.persist(&saved)
                        .map_err(|e| anyhow::anyhow!("saving {}: {}", saved.display(), e.error))?;
                    report_artifact(&artifact, &saved, artifact.files as usize);
                }
                summary_artifacts.push(artifact);
            }
        } else if !attr.starts_with("@env::")
            && matches!(status, "succeeded" | "cached")
            && (options.extract.is_some() || options.out.is_some() || options.out_link.is_some())
        {
            if let Some(extract_dir) = options.extract.as_ref().or(options.out.as_ref()) {
                let resp = api
                    .response(
                        Method::GET,
                        &format!("jobs/{job_id}/nar"),
                        &[("format", "tar")],
                        None,
                        true,
                    )
                    .await?;
                let tmp = download_to_temp(resp, MAX_EXTRACT_BYTES, None).await?;
                let target_dir = if extract_dir.is_relative() {
                    root.join(extract_dir)
                } else {
                    extract_dir.clone()
                };
                let target_clone = target_dir.clone();
                let files = tokio::task::spawn_blocking(move || -> Result<Vec<PathBuf>> {
                    let file = std::fs::File::open(tmp.path())?;
                    extract_tar_safely(file, &target_clone)
                })
                .await??;
                eprintln!(
                    "[cast: extracted recipe {attr} ({} file(s)) to {}]",
                    files.len(),
                    target_dir.display()
                );
            }
            if let Some(link) = &options.out_link {
                let resp = api
                    .response(
                        Method::GET,
                        &format!("jobs/{job_id}/nar"),
                        &[("format", "nar")],
                        None,
                        true,
                    )
                    .await?;
                let tmp = download_to_temp(resp, MAX_EXTRACT_BYTES, None).await?;
                let link_path = link.clone();
                tokio::task::spawn_blocking(move || -> Result<()> {
                    use std::io::Read;
                    let file = std::fs::File::open(tmp.path())?;
                    let decoder = zstd::stream::Decoder::new(file)?;
                    let mut limited = decoder.take(MAX_EXTRACT_BYTES.saturating_add(1));
                    let mut child = std::process::Command::new("nix-store")
                        .arg("--restore")
                        .arg(&link_path)
                        .stdin(Stdio::piped())
                        .spawn()
                        .context("spawning nix-store --restore for --out-link")?;
                    let copied = {
                        let mut stdin = child.stdin.take().context("nix-store stdin")?;
                        std::io::copy(&mut limited, &mut stdin)
                    };
                    if let Ok(n) = copied
                        && n > MAX_EXTRACT_BYTES
                    {
                        let _ = child.kill();
                        let _ = child.wait();
                        bail!("decompressed NAR exceeds safety bound ({MAX_EXTRACT_BYTES} bytes)");
                    }
                    let status = child.wait()?;
                    copied?;
                    ensure!(
                        status.success(),
                        "nix-store --restore failed for {}",
                        link_path.display()
                    );
                    Ok(())
                })
                .await??;
                eprintln!("[cast: restored recipe {attr} to {}]", link.display());
            }
        }
    }

    if options.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "run_id": run_id,
                "status": final_status,
                "artifacts": summary_artifacts,
            }))?
        );
    }

    Ok(if matches!(final_status.as_str(), "succeeded" | "cached") {
        0
    } else {
        1
    })
}

fn report_artifact(artifact: &Artifact, dest: &Path, count: usize) {
    if artifact.nix_linked.is_empty() {
        eprintln!(
            "[cast: artifact {} -> {} ({count} file(s), {} bytes, portable)]",
            artifact.name,
            dest.display(),
            artifact.size
        );
    } else {
        eprintln!(
            "[cast: artifact {} -> {} ({count} file(s), {} bytes, warning: {} file(s) linked against /nix/store)]",
            artifact.name,
            dest.display(),
            artifact.size,
            artifact.nix_linked.len()
        );
    }
}

async fn exec_local(root: &Path, options: &Options, inline: Option<&InlineExecSpec>) -> Result<u8> {
    let context = context(root, options).await?;
    let secrets = load_secrets(&options.secrets)?;
    let (ordered, recipe_needs, config_opt, target_names) = if let Some(inline_spec) = inline {
        let project_key = root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("default");
        let secret_names: Vec<String> = secrets.keys().cloned().collect();
        let job = inline_spec.to_job_spec(
            &recipes::native_system(),
            &options.labels,
            &secret_names,
            project_key,
        )?;
        let name = job.name.clone();
        (vec![job], Vec::new(), None, vec![name])
    } else {
        let report = if options.sandbox {
            let executable = std::env::current_exe()?;
            crate::server::core::lua_worker::load(
                root,
                context.clone(),
                Limits::default(),
                &executable,
            )
            .await?
        } else {
            recipes::evaluate(root, recipes::SOURCE_NAME, &context, &Limits::default())
        };
        for line in &report.diagnostics {
            eprintln!("[lua] {line}");
        }
        let config = report.config()?;
        let jobs = config.jobs.clone().unwrap_or_default();
        let (ordered, recipe_needs) = order_many(&jobs, &options.targets, options.only)?;
        (ordered, recipe_needs, Some(config), options.targets.clone())
    };
    let mut finished: BTreeMap<String, Finished> = BTreeMap::new();
    let mut recipes = BTreeMap::<String, Value>::new();
    if let Some(ref config) = config_opt {
        for name in recipe_needs {
            let built = recipe(root, config, &name).await?;
            let status = if built.is_some() {
                "succeeded"
            } else {
                "failed"
            };
            if let Some(outputs) = built.filter(|outputs| !outputs.is_null()) {
                recipes.insert(name.clone(), outputs);
            }
            finished.insert(
                name,
                (
                    Need {
                        status: status.into(),
                        outputs: BTreeMap::new(),
                    },
                    Vec::new(),
                ),
            );
        }
    }
    let built = environments(root, &ordered).await?;
    let tree = source(root).await?;
    let scratch = tempfile::tempdir()?;
    let mut result = 0;
    let target_set: HashSet<&str> = target_names.iter().map(String::as_str).collect();
    for job in &ordered {
        let all_succeeded = job.needs.iter().all(|need| match finished.get(need) {
            Some((need, _)) => matches!(need.status.as_str(), "succeeded" | "unneeded"),
            None => options.only,
        });
        if !job.when.admits(all_succeeded) {
            let status = if all_succeeded { "unneeded" } else { "skipped" };
            eprintln!("[cast: job {} {status}]", job.name);
            finished.insert(
                job.name.clone(),
                (
                    Need {
                        status: status.into(),
                        outputs: BTreeMap::new(),
                    },
                    Vec::new(),
                ),
            );
            if status == "skipped" && target_set.contains(job.name.as_str()) {
                result = 1;
            }
            continue;
        }
        eprintln!("[cast: running {}]", job.name);
        let ran = run_job(
            job,
            &built[&job.name],
            &context,
            &tree,
            &finished,
            &recipes,
            &secrets,
            scratch.path(),
            options.sandbox,
        )
        .await?;
        let status = if ran.code == Some(0) {
            "succeeded"
        } else {
            "failed"
        };
        eprintln!("[cast: job {} {status}]", job.name);
        if status == "failed"
            && !job.optional
            && (target_set.contains(job.name.as_str()) || result == 0)
        {
            result = 1;
        }
        finished.insert(
            job.name.clone(),
            (
                Need {
                    status: status.into(),
                    outputs: ran.outputs,
                },
                ran.artifacts,
            ),
        );
    }
    for target_name in &target_names {
        for (name, path) in finished
            .get(target_name)
            .map(|(_, artifacts)| artifacts.as_slice())
            .unwrap_or_default()
        {
            if let Some(extract_dir) = &options.extract {
                let dest = if extract_dir.is_relative() {
                    root.join(extract_dir)
                } else {
                    extract_dir.clone()
                };
                let file = std::fs::File::open(path)?;
                let files = extract_tar_safely(file, &dest)?;
                eprintln!(
                    "[cast: artifact {name} extracted ({} file(s)) to {}]",
                    files.len(),
                    dest.display()
                );
            } else if let Some(out_dir) = &options.out {
                let dest = out_dir.join(target_name).join(name);
                let file = std::fs::File::open(path)?;
                let files = extract_tar_safely(file, &dest)?;
                eprintln!(
                    "[cast: artifact {name} extracted ({} file(s)) to {}]",
                    files.len(),
                    dest.display()
                );
            } else {
                let target = root.join(".cast-exec").join(target_name);
                std::fs::create_dir_all(&target)?;
                let saved = target.join(crate::server::core::artifacts::file_name(name));
                std::fs::copy(path, &saved)?;
                eprintln!("[cast: artifact {name} saved to {}]", saved.display());
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(name: &str, needs: &[&str]) -> JobSpec {
        JobSpec {
            name: name.into(),
            desc: None,
            run: "true".into(),
            shell: None,
            auto_shell: false,
            packages: Vec::new(),
            system: "x86_64-linux".into(),
            timeout_seconds: 60,
            needs: needs.iter().map(|need| (*need).to_owned()).collect(),
            when: Default::default(),
            optional: false,
            inputs: Vec::new(),
            cacheable: None,
            artifacts: Vec::new(),
            secrets: Vec::new(),
            function: false,
            cache: None,
            cancel: true,
            concurrency: None,
            labels: Vec::new(),
            features: Vec::new(),
            network: true,
            resources: None,
            publish: None,
        }
    }

    #[test]
    fn safe_tar_extraction_blocks_traversal_and_preserves_exec_mode() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut good = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(4);
        header.set_mode(0o755);
        header.set_cksum();
        good.append_data(&mut header, "bin/app", &b"ELF!"[..])?;
        good.finish()?;
        let good_bytes = good.into_inner()?;

        let extracted = extract_tar_safely(good_bytes.as_slice(), dir.path())?;
        assert_eq!(extracted, vec![PathBuf::from("bin/app")]);
        let mode = std::fs::metadata(dir.path().join("bin/app"))?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755);

        let mut bad = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        h.set_mode(0o777);
        bad.append_link(&mut h, "escape", "../../etc/passwd")?;
        bad.finish()?;
        let bad_bytes = bad.into_inner()?;
        assert!(extract_tar_safely(bad_bytes.as_slice(), dir.path()).is_err());

        // Chained symlink escape (forward order): sub/up -> .. then sub/escape -> up/..
        let chain_fwd_dir = tempfile::tempdir()?;
        let mut chain_fwd = tar::Builder::new(Vec::new());
        let mut h1 = tar::Header::new_gnu();
        h1.set_entry_type(tar::EntryType::Symlink);
        h1.set_size(0);
        h1.set_mode(0o777);
        chain_fwd.append_link(&mut h1, "sub/up", "..")?;
        let mut h2 = tar::Header::new_gnu();
        h2.set_entry_type(tar::EntryType::Symlink);
        h2.set_size(0);
        h2.set_mode(0o777);
        chain_fwd.append_link(&mut h2, "sub/escape", "up/..")?;
        chain_fwd.finish()?;
        let chain_fwd_bytes = chain_fwd.into_inner()?;
        assert!(extract_tar_safely(chain_fwd_bytes.as_slice(), chain_fwd_dir.path()).is_err());

        // Chained symlink escape (reverse order): sub/escape -> up/.. then sub/up -> ..
        let chain_rev_dir = tempfile::tempdir()?;
        let mut chain_rev = tar::Builder::new(Vec::new());
        let mut r1 = tar::Header::new_gnu();
        r1.set_entry_type(tar::EntryType::Symlink);
        r1.set_size(0);
        r1.set_mode(0o777);
        chain_rev.append_link(&mut r1, "sub/escape", "up/..")?;
        let mut r2 = tar::Header::new_gnu();
        r2.set_entry_type(tar::EntryType::Symlink);
        r2.set_size(0);
        r2.set_mode(0o777);
        chain_rev.append_link(&mut r2, "sub/up", "..")?;
        chain_rev.finish()?;
        let chain_rev_bytes = chain_rev.into_inner()?;
        assert!(extract_tar_safely(chain_rev_bytes.as_slice(), chain_rev_dir.path()).is_err());
        assert!(!chain_rev_dir.path().join("sub/escape").is_symlink());

        // Symlink ancestor write: sub/up -> .. then sub/up/evil
        let anc_dir = tempfile::tempdir()?;
        let mut anc = tar::Builder::new(Vec::new());
        let mut a1 = tar::Header::new_gnu();
        a1.set_entry_type(tar::EntryType::Symlink);
        a1.set_size(0);
        a1.set_mode(0o777);
        anc.append_link(&mut a1, "sub/up", "..")?;
        let mut a2 = tar::Header::new_gnu();
        a2.set_entry_type(tar::EntryType::Regular);
        a2.set_size(3);
        a2.set_mode(0o644);
        a2.set_cksum();
        anc.append_data(&mut a2, "sub/up/evil", &b"bad"[..])?;
        anc.finish()?;
        let anc_bytes = anc.into_inner()?;
        assert!(extract_tar_safely(anc_bytes.as_slice(), anc_dir.path()).is_err());

        // Byte cap and entry count cap enforced.
        let lim_dir = tempfile::tempdir()?;
        assert!(
            extract_tar_safely_with_limits(good_bytes.as_slice(), lim_dir.path(), 2, 100).is_err()
        );
        assert!(
            extract_tar_safely_with_limits(good_bytes.as_slice(), lim_dir.path(), 1024, 0).is_err()
        );

        // Single-component name validator blocks path separators and traversal.
        for bad_name in ["", ".", "..", "../evil", "a/b", "a\\b", "/abs", "bad\nname"] {
            assert!(
                validate_single_name(bad_name, "job").is_err(),
                "{bad_name:?}"
            );
        }
        assert_eq!(validate_single_name("build-1", "job")?, "build-1");
        Ok(())
    }

    #[test]
    fn needed_jobs_run_first_and_recipes_are_listed() -> Result<()> {
        let jobs = [
            job("build", &["static"]),
            job("test", &["build"]),
            job("deploy", &["test", "build"]),
            job("other", &[]),
        ];
        let (ordered, recipes) = order(&jobs, "deploy", false)?;
        let names: Vec<_> = ordered.iter().map(|job| job.name.as_str()).collect();
        assert_eq!(names, ["build", "test", "deploy"]);
        assert_eq!(recipes, ["static"]);
        let (ordered, recipes) = order(&jobs, "deploy", true)?;
        assert_eq!(ordered.len(), 1);
        assert!(recipes.is_empty());
        assert!(order(&jobs, "missing", false).is_err());
        Ok(())
    }

    #[test]
    fn shell_join_quotes_arguments_safely() {
        assert_eq!(
            shell_join(&["cargo".into(), "build".into(), "--release".into()]),
            "cargo build --release"
        );
        assert_eq!(
            shell_join(&["echo".into(), "hello world".into(), "it's ok".into()]),
            "echo 'hello world' 'it'\\''s ok'"
        );
        assert_eq!(shell_join(&["cmd".into(), "".into()]), "cmd ''");
    }

    #[test]
    fn inline_options_validate_mutual_exclusion_and_flags() -> Result<()> {
        let base = || Options {
            targets: Vec::new(),
            list: false,
            json: false,
            remote: false,
            repo: None,
            system: None,
            builder: None,
            labels: Vec::new(),
            shell: None,
            packages: Vec::new(),
            cache: Vec::new(),
            cache_key: None,
            artifacts: Vec::new(),
            sh: None,
            no_network: false,
            timeout: None,
            memory: None,
            cpus: None,
            extract: None,
            out: None,
            out_link: None,
            no_cache: false,
            watch: false,
            event: "push".into(),
            tag: None,
            inputs: Vec::new(),
            secrets: Vec::new(),
            only: false,
            sandbox: true,
            command: Vec::new(),
        };

        let mut cmd_opts = base();
        cmd_opts.command = vec!["cargo".into(), "test".into()];
        cmd_opts.packages = vec!["cargo".into(), "rustc".into()];
        cmd_opts.cache = vec!["target".into()];
        cmd_opts.no_network = true;
        let spec = inline_spec_from_options(&cmd_opts)?.expect("inline spec");
        assert_eq!(spec.run, "cargo test");
        assert_eq!(spec.packages, ["cargo", "rustc"]);
        assert_eq!(spec.cache_paths, ["target"]);
        assert!(!spec.network);

        let mut sh_opts = base();
        sh_opts.sh = Some("cargo fmt --check && cargo test".into());
        let sh_spec = inline_spec_from_options(&sh_opts)?.expect("sh spec");
        assert_eq!(sh_spec.run, "cargo fmt --check && cargo test");

        let mut mixed = base();
        mixed.targets = vec!["build".into()];
        mixed.command = vec!["true".into()];
        assert!(inline_spec_from_options(&mixed).is_err());

        let mut orphan_flags = base();
        orphan_flags.targets = vec!["build".into()];
        orphan_flags.packages = vec!["cargo".into()];
        assert!(inline_spec_from_options(&orphan_flags).is_err());

        Ok(())
    }
}
