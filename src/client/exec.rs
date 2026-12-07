use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    process::Stdio,
};

use crate::server::core::{
    envs,
    job_protocol::{self, Frame, LuaJob, Need},
    jobs::JobSpec,
    recipes::{self, Limits, RunContext},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

const DEFAULT_NIXPKGS: &str = "github:NixOS/nixpkgs/nixos-unstable";

pub struct Options {
    pub job: String,
    pub event: String,
    pub tag: Option<String>,
    pub inputs: Vec<(String, String)>,
    pub secrets: Vec<(String, String)>,
    pub only: bool,
    pub sandbox: bool,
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
    let commit = git(root, &["rev-parse", "HEAD"]).await?;
    let branch = git(root, &["rev-parse", "--abbrev-ref", "HEAD"]).await?;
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
    context.changes(
        crate::server::core::git::Git::default()
            .changed_files(root)
            .await?,
    );
    Ok(context)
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
        format!(
            "({select}) (builtins.getFlake {})",
            envs::nix_string(&format!("git+file://{}", root.display()))
        )
    } else {
        envs::standalone(&select)
    };
    let mut built = BTreeMap::new();
    for job in jobs {
        eprintln!("[muros: building the environment of {}]", job.name);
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
    eprintln!("[muros: building recipe {name} ({attribute})]");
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
        "[muros: discovering recipe {} in {}]",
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
        eprintln!("[muros: building {attr}]");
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
    let step = std::env::current_exe()?.with_file_name("muros-step");
    ensure!(step.is_file(), "muros-step is not installed next to muros");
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
    Ok(output.stdout)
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
            frame = frames.next() => match frame?.context("muros-step closed the session")? {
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
                    eprintln!("[muros: emit {event} {data}]");
                }
                (Frame::Artifact { name }, bytes) if bytes.is_empty() => {
                    let (current, path, mut file) = artifact.take().context("empty artifact")?;
                    ensure!(current == name, "artifact {name} interleaves with {current}");
                    file.flush().await?;
                    let linked = crate::server::core::artifacts::inspect(&path)?.nix_linked;
                    if let Some(first) = linked.first() {
                        eprintln!("[muros: warning: {} file(s) of artifact {name} need /nix/store on the target host, such as {first}]", linked.len());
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
                        eprintln!("[muros: job {} failed: {error}]", job.name);
                    }
                    break code;
                }
                (other, _) => bail!("unexpected frame from muros-step: {other:?}"),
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

pub async fn exec(options: Options) -> Result<u8> {
    let cwd = std::env::current_dir()?;
    let root = PathBuf::from(git(&cwd, &["rev-parse", "--show-toplevel"]).await?);
    let context = context(&root, &options).await?;
    let report = if options.sandbox {
        let executable = std::env::current_exe()?;
        crate::server::core::lua_worker::load(
            &root,
            context.clone(),
            Limits::default(),
            &executable,
        )
        .await?
    } else {
        recipes::evaluate(&root, recipes::SOURCE_NAME, &context, &Limits::default())
    };
    for line in &report.diagnostics {
        eprintln!("[lua] {line}");
    }
    let config = report.config()?;
    let jobs = config.jobs.clone().unwrap_or_default();
    let (ordered, recipe_needs) = order(&jobs, &options.job, options.only)?;
    let mut finished: BTreeMap<String, Finished> = BTreeMap::new();
    let mut recipes = BTreeMap::<String, Value>::new();
    for name in recipe_needs {
        let built = recipe(&root, &config, &name).await?;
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
    let built = environments(&root, &ordered).await?;
    let tree = source(&root).await?;
    let secrets: BTreeMap<String, String> = options
        .secrets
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
        .collect::<Result<_>>()?;
    let scratch = tempfile::tempdir()?;
    let mut result = 0;
    for job in &ordered {
        let all_succeeded = job.needs.iter().all(|need| match finished.get(need) {
            Some((need, _)) => matches!(need.status.as_str(), "succeeded" | "unneeded"),
            None => options.only,
        });
        if !job.when.admits(all_succeeded) {
            let status = if all_succeeded { "unneeded" } else { "skipped" };
            eprintln!("[muros: job {} {status}]", job.name);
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
            if status == "skipped" && job.name == options.job {
                result = 1;
            }
            continue;
        }
        eprintln!("[muros: running {}]", job.name);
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
        eprintln!("[muros: job {} {status}]", job.name);
        if status == "failed" && !job.optional && (job.name == options.job || result == 0) {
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
    let target = root.join(".muros-exec").join(&options.job);
    for (name, path) in finished
        .get(&options.job)
        .map(|(_, artifacts)| artifacts.as_slice())
        .unwrap_or_default()
    {
        std::fs::create_dir_all(&target)?;
        let saved = target.join(crate::server::core::artifacts::file_name(name));
        std::fs::copy(path, &saved)?;
        eprintln!("[muros: artifact {name} saved to {}]", saved.display());
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(name: &str, needs: &[&str]) -> JobSpec {
        JobSpec {
            name: name.into(),
            run: "true".into(),
            shell: None,
            packages: Vec::new(),
            system: "x86_64-linux".into(),
            timeout_seconds: 60,
            needs: needs.iter().map(|need| (*need).to_owned()).collect(),
            when: Default::default(),
            optional: false,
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
        }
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
}
