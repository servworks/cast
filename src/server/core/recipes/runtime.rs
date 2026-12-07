use std::{cell::RefCell, collections::BTreeMap, path::Path, rc::Rc, time::Instant};

use anyhow::{Context as _, Result, bail, ensure};
use luna::{
    CallbackReturn, Closure, Executor, Fuel, Lua, RuntimeError, StashedFunction, Table, Value,
    Variadic,
};
use serde_json::{Value as Json, json};

use super::{Limits, RunContext, context_table, native_callback, validate_path, value};

const MEMORY_BYTES: usize = 256 * 1024 * 1024;

pub enum Program {
    Script(String),
    Argv(Vec<String>),
}

pub struct Command {
    pub program: Program,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub capture: bool,
}

pub trait Host {
    fn command(&self, command: Command) -> Result<(i32, Vec<u8>)>;
    fn log(&self, text: &str);
    /// A `step.group` boundary; by default its marker line goes to the log.
    fn group(&self, name: &str, phase: crate::server::core::job_protocol::Phase, millis: u64) {
        self.log(&crate::server::core::job_protocol::marker(
            name, phase, millis,
        ));
    }
    fn output(&self, key: &str, value: &str) -> Result<()>;
    fn emit(&self, event: &str, data: &Json) -> Result<()>;
    fn artifact(&self, name: &str, patterns: &[String]) -> Result<()>;
    fn interrupted(&self) -> Option<String>;
}

pub struct Step {
    pub workspace: String,
    pub needs: Json,
    pub inputs: Json,
    pub secrets: BTreeMap<String, String>,
    pub secret_files: String,
}

pub struct Job {
    lua: Lua,
    function: StashedFunction,
    context: RunContext,
    pub spec: crate::server::core::jobs::JobSpec,
}

pub fn load(
    config_root: &Path,
    worktree: &Path,
    source: &str,
    context: &RunContext,
    system: &str,
    limits: &Limits,
    name: &str,
) -> Result<Job> {
    let evaluated = super::evaluate_inner(
        config_root,
        worktree,
        source,
        context,
        limits,
        Rc::new(RefCell::new(Vec::new())),
        system,
    )
    .with_context(|| format!("re-evaluating {source}"))?;
    let mut functions = evaluated.functions;
    let spec = evaluated
        .config
        .jobs
        .unwrap_or_default()
        .into_iter()
        .find(|job| job.name == name)
        .with_context(|| {
            format!(
                "the configuration is not deterministic: {source} no longer registers job {name}"
            )
        })?;
    let function = functions
        .remove(name)
        .with_context(|| format!("job {name} has no run function"))?;
    Ok(Job {
        lua: evaluated.lua,
        function,
        context: context.clone(),
        spec,
    })
}

pub fn valid_variable(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.as_bytes()[0].is_ascii_digit()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn variables(value: Option<&Json>, what: &str) -> Result<BTreeMap<String, String>> {
    let mut variables = BTreeMap::new();
    let Some(value) = value else {
        return Ok(variables);
    };
    let object = value
        .as_object()
        .with_context(|| format!("{what} must be a table of names to strings"))?;
    for (name, value) in object {
        ensure!(
            valid_variable(name),
            "{what}: invalid variable name {name:?}"
        );
        let value = match value {
            Json::String(text) => text.clone(),
            Json::Number(number) => number.to_string(),
            Json::Bool(flag) => flag.to_string(),
            _ => bail!("{what}.{name} must be a string"),
        };
        ensure!(!value.contains('\0'), "{what}.{name} contains a NUL byte");
        variables.insert(name.clone(), value);
    }
    Ok(variables)
}

struct Options {
    check: bool,
    cwd: Option<String>,
    env: BTreeMap<String, String>,
}

fn options(value: Json) -> Result<Options> {
    let object = match value {
        Json::Null => Default::default(),
        Json::Object(object) => object,
        _ => bail!("step options must be a table"),
    };
    for key in object.keys() {
        ensure!(
            ["check", "cwd", "env"].contains(&key.as_str()),
            "unknown step option {key:?}; use check, cwd or env"
        );
    }
    let check = match object.get("check") {
        None => true,
        Some(value) => value.as_bool().context("check must be a boolean")?,
    };
    let cwd = match object.get("cwd") {
        None => None,
        Some(value) => {
            let cwd = value.as_str().context("cwd must be a string")?;
            if cwd != "." {
                validate_path(cwd)?;
            }
            Some(cwd.to_owned())
        }
    };
    Ok(Options {
        check,
        cwd,
        env: variables(object.get("env"), "env")?,
    })
}

fn program(kind: &str, value: Json) -> Result<Program> {
    match (kind, value) {
        ("run", Json::Array(items)) => {
            ensure!(
                !items.is_empty() && items.len() <= 4096,
                "step.run needs 1 to 4096 arguments"
            );
            let argv = items
                .into_iter()
                .map(|item| match item {
                    Json::String(text) if !text.contains('\0') => Ok(text),
                    Json::Number(number) => Ok(number.to_string()),
                    _ => bail!("step.run arguments must be strings"),
                })
                .collect::<Result<_>>()?;
            Ok(Program::Argv(argv))
        }
        ("run", _) => bail!("step.run needs a list of arguments"),
        (_, Json::String(script)) => {
            ensure!(
                !script.trim().is_empty() && script.len() <= 64 * 1024 && !script.contains('\0'),
                "step.{kind} needs a non-empty script of at most 64 KiB"
            );
            Ok(Program::Script(script))
        }
        _ => bail!("step.{kind} needs a script string"),
    }
}

fn patterns(value: Json) -> Result<Vec<String>> {
    let patterns = match value {
        Json::String(pattern) => vec![pattern],
        Json::Array(items) => items
            .into_iter()
            .map(|item| match item {
                Json::String(pattern) => Ok(pattern),
                _ => bail!("artifact patterns must be strings"),
            })
            .collect::<Result<_>>()?,
        _ => bail!("step.artifact needs a pattern or a list of patterns"),
    };
    ensure!(
        !patterns.is_empty() && patterns.len() <= 32,
        "step.artifact needs 1 to 32 patterns"
    );
    for pattern in &patterns {
        crate::server::core::step::validate_pattern(pattern)?;
    }
    Ok(patterns)
}

const PRELUDE: &str = r#"
local step, begin, finish, run = ...
function step.group(name, fn)
    if type(name) ~= "string" or type(fn) ~= "function" then
        error("step.group needs a name and a function", 2)
    end
    begin(name)
    local ok, err = pcall(fn)
    finish(name, ok)
    if not ok then error(err, 0) end
end
run(step)
"#;

fn fail<'gc>(error: impl Into<anyhow::Error>) -> luna::Error<'gc> {
    RuntimeError::new(error.into()).into()
}

pub fn run(job: Job, step: Step, host: Rc<dyn Host>) -> Result<()> {
    let Job {
        mut lua,
        function,
        context,
        ..
    } = job;
    let Step {
        workspace,
        needs,
        inputs,
        secrets,
        secret_files,
    } = step;
    let secrets = Rc::new(secrets);
    let groups = Rc::new(RefCell::new(Vec::<Instant>::new()));
    let executor = lua.try_enter(|ctx| {
        let table = Table::new(&ctx);
        table.set(ctx, "env", Table::new(&ctx))?;
        table.set(ctx, "context", context_table(ctx, &context)?)?;
        table.set(ctx, "workspace", workspace.as_str())?;
        table.set(ctx, "needs", value::from_json(ctx, &needs))?;
        table.set(ctx, "inputs", value::from_json(ctx, &inputs))?;
        let reference = ctx.stash(table);
        for kind in ["sh", "run", "capture"] {
            let host = host.clone();
            let reference = reference.clone();
            table.set(
                ctx,
                kind,
                native_callback(ctx, move |ctx, _, mut stack| {
                    let (target, extra) = stack.consume::<(Value, Value)>(ctx)?;
                    let target = value::to_json(ctx, target).map_err(fail)?;
                    let extra = value::to_json(ctx, extra).map_err(fail)?;
                    let options = options(extra).map_err(fail)?;
                    let program = program(kind, target).map_err(fail)?;
                    let base = ctx.fetch(&reference).get_value(ctx, "env");
                    let base = value::to_json(ctx, base).map_err(fail)?;
                    let mut env = match base {
                        Json::Array(items) if items.is_empty() => BTreeMap::new(),
                        base => variables(Some(&base), "step.env").map_err(fail)?,
                    };
                    env.extend(options.env);
                    let (code, stdout) = host
                        .command(Command {
                            program,
                            cwd: options.cwd,
                            env,
                            capture: kind == "capture",
                        })
                        .map_err(fail)?;
                    if let Some(reason) = host.interrupted() {
                        return Err(fail(anyhow::anyhow!(reason)));
                    }
                    if code != 0 && options.check {
                        return Err(fail(anyhow::anyhow!("step.{kind} exited with code {code}")));
                    }
                    if kind == "capture" {
                        stack.replace(ctx, String::from_utf8_lossy(&stdout).trim().to_owned());
                    } else {
                        stack.replace(ctx, value::from_json(ctx, &json!({ "code": code })));
                    }
                    Ok(CallbackReturn::Return)
                }),
            )?;
        }
        let output = host.clone();
        table.set(
            ctx,
            "set",
            native_callback(ctx, move |ctx, _, mut stack| {
                let (key, value) = stack.consume::<(String, Value)>(ctx)?;
                let value = match value::to_json(ctx, value).map_err(fail)? {
                    Json::String(text) => text,
                    Json::Number(number) => number.to_string(),
                    Json::Bool(flag) => flag.to_string(),
                    _ => return Err(fail(anyhow::anyhow!("step.set values must be strings"))),
                };
                output.output(&key, &value).map_err(fail)?;
                stack.clear();
                Ok(CallbackReturn::Return)
            }),
        )?;
        let artifacts = host.clone();
        table.set(
            ctx,
            "artifact",
            native_callback(ctx, move |ctx, _, mut stack| {
                let (name, list) = stack.consume::<(String, Value)>(ctx)?;
                crate::server::core::artifacts::validate_name(&name).map_err(fail)?;
                let list = patterns(value::to_json(ctx, list).map_err(fail)?).map_err(fail)?;
                artifacts.artifact(&name, &list).map_err(fail)?;
                stack.clear();
                Ok(CallbackReturn::Return)
            }),
        )?;
        for (accessor, file) in [("secret", false), ("secret_file", true)] {
            let secrets = secrets.clone();
            let directory = secret_files.clone();
            table.set(
                ctx,
                accessor,
                native_callback(ctx, move |ctx, _, mut stack| {
                    let name = stack.consume::<String>(ctx)?;
                    let Some(value) = secrets.get(&name) else {
                        return Err(fail(anyhow::anyhow!(
                            "secret {name} is not granted to this job; list it in the job's secrets"
                        )));
                    };
                    if file {
                        stack.replace(ctx, format!("{directory}/{name}"));
                    } else {
                        stack.replace(ctx, value.clone());
                    }
                    Ok(CallbackReturn::Return)
                }),
            )?;
        }
        let emitter = host.clone();
        table.set(
            ctx,
            "emit",
            native_callback(ctx, move |ctx, _, mut stack| {
                let (event, data) = stack.consume::<(String, Value)>(ctx)?;
                if !matches!(data, Value::Nil | Value::Table(_)) {
                    return Err(fail(anyhow::anyhow!("step.emit data must be a table")));
                }
                let data = match value::to_json(ctx, data).map_err(fail)? {
                    Json::Null => json!({}),
                    Json::Array(items) if items.is_empty() => json!({}),
                    data => data,
                };
                emitter.emit(&event, &data).map_err(fail)?;
                stack.clear();
                Ok(CallbackReturn::Return)
            }),
        )?;
        let (opened, logger) = (groups.clone(), host.clone());
        let begin = native_callback(ctx, move |ctx, _, mut stack| {
            let name = stack.consume::<String>(ctx)?;
            if name.is_empty() || name.len() > 256 || name.contains(['\n', '\r']) {
                return Err(fail(anyhow::anyhow!(
                    "step.group names are 1 to 256 characters on one line"
                )));
            }
            let mut opened = opened.borrow_mut();
            if opened.len() >= 32 {
                return Err(fail(anyhow::anyhow!(
                    "step.group nests deeper than 32 levels"
                )));
            }
            opened.push(Instant::now());
            logger.group(&name, crate::server::core::job_protocol::Phase::Begin, 0);
            Ok(CallbackReturn::Return)
        });
        let (closed, logger) = (groups.clone(), host.clone());
        let finish = native_callback(ctx, move |ctx, _, mut stack| {
            let (name, ok) = stack.consume::<(String, bool)>(ctx)?;
            let started = closed.borrow_mut().pop();
            let millis = started
                .map(|started| u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX))
                .unwrap_or_default();
            let phase = if ok {
                crate::server::core::job_protocol::Phase::End
            } else {
                crate::server::core::job_protocol::Phase::Failed
            };
            logger.group(&name, phase, millis);
            Ok(CallbackReturn::Return)
        });
        let prelude = Closure::load(ctx, Some("muros step"), PRELUDE.as_bytes())?;
        let function = ctx.fetch(&function);
        Ok(ctx.stash(Executor::start(
            ctx,
            prelude.into(),
            (table, begin, finish, function),
        )))
    })?;
    loop {
        if let Some(reason) = host.interrupted() {
            bail!(reason);
        }
        ensure!(
            lua.total_memory() <= MEMORY_BYTES,
            "Lua memory limit of 256 MiB exceeded"
        );
        let mut fuel = Fuel::with(4096);
        let finished = lua.enter(|ctx| ctx.fetch(&executor).step(ctx, &mut fuel))?;
        if finished {
            return lua
                .try_enter(|ctx| {
                    ctx.fetch(&executor)
                        .take_result::<Variadic<Vec<Value>>>(ctx)
                        .map_err(RuntimeError::new)??;
                    Ok(())
                })
                .map_err(Into::into);
        }
    }
}
