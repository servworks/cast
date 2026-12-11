mod files;
pub mod runtime;
mod value;

use std::{
    cell::RefCell,
    path::Path,
    rc::Rc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, ensure};
use indexmap::IndexMap;
use luna::{
    Callback, CallbackReturn, Closure, Executor, Fuel, Lua, RuntimeError, Table, Value, Variadic,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

use crate::server::core::repo_config::{Recipe, RepoConfig, validate_recipe_name};

pub use files::validate_path;

pub const SOURCE_NAME: &str = ".cast.lua";
const SETTINGS: [&str; 7] = [
    "flake_dir",
    "attribute",
    "discovery",
    "lock_file",
    "branches",
    "cache",
    "trigger",
];
const RESERVED: [&str; 6] = ["recipe", "job", "schedule", "input", "files", "context"];
const JOB_DEFAULTS: &str = "defaults";

pub fn native_system() -> String {
    format!("{}-linux", std::env::consts::ARCH)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub id: String,
    pub base_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_ref: Option<String>,
    pub trusted: bool,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub meta: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RunContext {
    pub branch: String,
    pub commit: String,
    pub default_branch: String,
    pub changed_files: Vec<String>,
    pub changed_incomplete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub inputs: std::collections::BTreeMap<String, String>,
    pub tag: Option<String>,
    pub event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<Change>,
}

impl RunContext {
    pub fn changes(&mut self, changes: crate::server::core::git::Changes) {
        self.changed_incomplete = !changes.complete;
        self.changed_files = changes.files;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Limits {
    pub fuel: u64,
    pub memory_bytes: usize,
    pub timeout_ms: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            fuel: 5_000_000,
            memory_bytes: 64 * 1024 * 1024,
            timeout_ms: 5_000,
        }
    }
}

impl Limits {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1_000..=100_000_000).contains(&self.fuel),
            "Lua fuel must be between 1000 and 100000000"
        );
        ensure!(
            (1024 * 1024..=512 * 1024 * 1024).contains(&self.memory_bytes),
            "Lua memory must be between 1 and 512 MiB"
        );
        ensure!(
            (10..=60_000).contains(&self.timeout_ms),
            "Lua timeout must be between 10 and 60000 ms"
        );
        Ok(())
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub plan: Option<Json>,
    pub diagnostics: Vec<String>,
    pub error: Option<String>,
}

impl Report {
    pub fn config(&self) -> Result<RepoConfig> {
        ensure!(
            self.error.is_none(),
            "{}",
            self.error.as_deref().unwrap_or_default()
        );
        RepoConfig::from_snapshot(self.plan.clone().context("Lua worker returned no plan")?)
    }
}

pub fn source_name(worktree: &Path) -> Result<Option<&'static str>> {
    match std::fs::symlink_metadata(worktree.join(SOURCE_NAME)) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file(),
                "{SOURCE_NAME} must be a regular file, not a symlink"
            );
            return Ok(Some(SOURCE_NAME));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = std::fs::symlink_metadata(worktree.join("flake.nix")).context(
        "repository needs a root flake.nix or .cast.lua; nested flakes require .cast.lua",
    )?;
    ensure!(
        metadata.is_file(),
        "root flake.nix must be a regular file, not a symlink"
    );
    Ok(None)
}

pub fn evaluate(worktree: &Path, source: &str, context: &RunContext, limits: &Limits) -> Report {
    evaluate_with(worktree, worktree, source, context, limits)
}

pub fn evaluate_with(
    config_root: &Path,
    worktree: &Path,
    source: &str,
    context: &RunContext,
    limits: &Limits,
) -> Report {
    let diagnostics = Rc::new(RefCell::new(Vec::new()));
    let result = evaluate_inner(
        config_root,
        worktree,
        source,
        context,
        limits,
        diagnostics.clone(),
        &native_system(),
    )
    .map(|evaluated| evaluated.config);
    let diagnostics = diagnostics.borrow().clone();
    match result {
        Ok(config) => match config.snapshot() {
            Ok(plan) => Report {
                plan: Some(plan),
                diagnostics,
                error: None,
            },
            Err(error) => Report {
                plan: None,
                diagnostics,
                error: Some(format!("{error:#}")),
            },
        },
        Err(error) => Report {
            plan: None,
            diagnostics,
            error: Some(format!("{source}: {error:#}")),
        },
    }
}

struct Evaluated {
    config: RepoConfig,
    lua: Lua,
    functions: std::collections::HashMap<String, luna::StashedFunction>,
}

fn evaluate_inner(
    config_root: &Path,
    worktree: &Path,
    source: &str,
    context: &RunContext,
    limits: &Limits,
    diagnostics: Rc<RefCell<Vec<String>>>,
    default_system: &str,
) -> Result<Evaluated> {
    limits.validate()?;
    ensure!(source == SOURCE_NAME, "invalid Lua configuration filename");
    ensure!(
        context.branch.len() <= 1024
            && context.default_branch.len() <= 1024
            && context.commit.len() <= 64,
        "Lua context field exceeds its limit"
    );
    ensure!(
        context.changed_files.len() <= 20_000,
        "changed file list exceeds 20000 paths"
    );
    for path in &context.changed_files {
        validate_path(path)?;
    }
    let files = Rc::new(files::Files::new(worktree)?);
    let config_files = Rc::new(files::Files::new(config_root)?);
    let text = config_files.read(source)?;
    validate_source(&text)?;
    let registered = Rc::new(RefCell::new(IndexMap::<String, Json>::new()));
    let jobs = Rc::new(RefCell::new(IndexMap::<String, Json>::new()));
    let schedules = Rc::new(RefCell::new(IndexMap::<String, Json>::new()));
    let inputs = Rc::new(RefCell::new(IndexMap::<String, Json>::new()));
    let functions = Rc::new(RefCell::new(std::collections::HashMap::<
        String,
        luna::StashedFunction,
    >::new()));
    let mut lua = Lua::core();
    let (module, reserved) = lua.try_enter(|ctx| {
        let allowed = [
            "_G",
            "_VERSION",
            "assert",
            "error",
            "pcall",
            "xpcall",
            "pairs",
            "ipairs",
            "next",
            "select",
            "tonumber",
            "tostring",
            "type",
            "rawequal",
            "rawget",
            "rawset",
            "rawlen",
            "getmetatable",
            "setmetatable",
            "string",
            "table",
            "math",
            "utf8",
        ];
        let remove = ctx
            .globals()
            .iter(ctx)
            .map(|(key, _)| key)
            .filter(|key| match key {
                Value::String(key) => !allowed.iter().any(|name| name.as_bytes() == key.as_bytes()),
                _ => true,
            })
            .collect::<Vec<_>>();
        for key in remove {
            ctx.globals().set(ctx, key, Value::Nil)?;
        }
        for (library, name) in [
            ("string", "dump"),
            ("math", "random"),
            ("math", "randomseed"),
        ] {
            ctx.get_global::<Table>(library)?
                .set(ctx, name, Value::Nil)?;
        }
        let module = Table::new(&ctx);
        let registration = registered.clone();
        module.set(
            ctx,
            "recipe",
            native_callback(ctx, move |ctx, _, mut stack| {
                let values = stack.consume::<Table>(ctx)?;
                let value = value::to_json(ctx, Value::Table(values)).map_err(RuntimeError::new)?;
                let name = value
                    .get("name")
                    .and_then(Json::as_str)
                    .ok_or_else(|| {
                        RuntimeError::new(anyhow::anyhow!("recipe requires a string name"))
                    })?
                    .to_owned();
                validate_recipe_name(&name).map_err(RuntimeError::new)?;
                let mut fields = value.as_object().cloned().unwrap_or_default();
                fields.remove("name");
                if let Some(desc) = fields.remove("desc") {
                    let text = desc.as_str().ok_or_else(|| {
                        RuntimeError::new(anyhow::anyhow!("recipe desc must be a string"))
                    })?;
                    if text.is_empty() || text.len() > 256 || text.chars().any(char::is_control) {
                        return Err(RuntimeError::new(anyhow::anyhow!(
                            "recipe desc must be 1 to 256 single-line characters"
                        ))
                        .into());
                    }
                }
                validate_settings(Json::Object(fields), false).map_err(RuntimeError::new)?;
                let mut recipes = registration.borrow_mut();
                if !recipes.contains_key(&name) && recipes.len() >= 128 {
                    return Err(RuntimeError::new(anyhow::anyhow!(
                        "at most 128 recipes are allowed"
                    ))
                    .into());
                }
                recipes.insert(name, value);
                stack.clear();
                Ok(CallbackReturn::Return)
            }),
        )?;
        for (registrar, map) in [("schedule", schedules.clone()), ("input", inputs.clone())] {
            module.set(
                ctx,
                registrar,
                native_callback(ctx, move |ctx, _, mut stack| {
                    let values = stack.consume::<Table>(ctx)?;
                    let value =
                        value::to_json(ctx, Value::Table(values)).map_err(RuntimeError::new)?;
                    let name = value
                        .get("name")
                        .and_then(Json::as_str)
                        .ok_or_else(|| {
                            RuntimeError::new(anyhow::anyhow!("{registrar} requires a string name"))
                        })?
                        .to_owned();
                    validate_recipe_name(&name).map_err(RuntimeError::new)?;
                    let mut map = map.borrow_mut();
                    if !map.contains_key(&name) && map.len() >= 32 {
                        return Err(RuntimeError::new(anyhow::anyhow!(
                            "at most 32 of cast.{registrar}"
                        ))
                        .into());
                    }
                    map.insert(name, value);
                    stack.clear();
                    Ok(CallbackReturn::Return)
                }),
            )?;
        }
        let job_registration = jobs.clone();
        let function_registration = functions.clone();
        module.set(
            ctx,
            "job",
            native_callback(ctx, move |ctx, _, mut stack| {
                let values = stack.consume::<Table>(ctx)?;
                if !matches!(values.get_value(ctx, "function"), Value::Nil) {
                    return Err(RuntimeError::new(anyhow::anyhow!(
                        "function is not a job field; set run to a function"
                    ))
                    .into());
                }
                let function = match values.get_value(ctx, "run") {
                    Value::Function(function) => {
                        values.set(ctx, "run", Value::Nil)?;
                        Some(function)
                    }
                    _ => None,
                };
                let converted = value::to_json(ctx, Value::Table(values));
                if let Some(function) = function {
                    values.set(ctx, "run", Value::Function(function))?;
                }
                let mut value = converted.map_err(RuntimeError::new)?;
                let name = value
                    .get("name")
                    .and_then(Json::as_str)
                    .ok_or_else(|| {
                        RuntimeError::new(anyhow::anyhow!("job requires a string name"))
                    })?
                    .to_owned();
                let mut own = value.clone();
                if function.is_some() {
                    own["function"] = Json::Bool(true);
                }
                crate::server::core::jobs::JobSpec::from_lua(&Json::Null, &own, &native_system())
                    .map_err(|error| RuntimeError::new(anyhow::anyhow!("job {name}: {error:#}")))?;
                validate_recipe_name(&name).map_err(RuntimeError::new)?;
                let mut jobs = job_registration.borrow_mut();
                if !jobs.contains_key(&name) && jobs.len() >= 256 {
                    return Err(
                        RuntimeError::new(anyhow::anyhow!("at most 256 jobs are allowed")).into(),
                    );
                }
                let mut functions = function_registration.borrow_mut();
                match function {
                    Some(function) => {
                        value["function"] = Json::Bool(true);
                        functions.insert(name.clone(), ctx.stash(function));
                    }
                    None => {
                        functions.remove(&name);
                    }
                }
                jobs.insert(name, value);
                stack.clear();
                Ok(CallbackReturn::Return)
            }),
        )?;
        let api = Table::new(&ctx);
        for operation in ["exists", "is_file", "is_dir", "read", "glob"] {
            let files = files.clone();
            api.set(
                ctx,
                operation,
                native_callback(ctx, move |ctx, _, mut stack| {
                    let path = stack.consume::<String>(ctx)?;
                    match operation {
                        "exists" => {
                            stack.replace(ctx, files.exists(&path).map_err(RuntimeError::new)?)
                        }
                        "is_file" => {
                            stack.replace(ctx, files.is_file(&path).map_err(RuntimeError::new)?)
                        }
                        "is_dir" => {
                            stack.replace(ctx, files.is_dir(&path).map_err(RuntimeError::new)?)
                        }
                        "read" => stack.replace(ctx, files.read(&path).map_err(RuntimeError::new)?),
                        "glob" => stack.replace(ctx, files.glob(&path).map_err(RuntimeError::new)?),
                        _ => unreachable!(),
                    }
                    Ok(CallbackReturn::Return)
                }),
            )?;
        }
        let hashed = files.clone();
        api.set(
            ctx,
            "hash",
            native_callback(ctx, move |ctx, _, mut stack| {
                let patterns = stack.consume::<Variadic<Vec<String>>>(ctx)?.0;
                stack.replace(ctx, hashed.hash(&patterns).map_err(RuntimeError::new)?);
                Ok(CallbackReturn::Return)
            }),
        )?;
        let changed = context.changed_files.clone();
        let incomplete = context.changed_incomplete;
        api.set(
            ctx,
            "changed",
            native_callback(ctx, move |ctx, _, mut stack| {
                let pattern = stack.consume::<String>(ctx)?;
                validate_path(&pattern).map_err(RuntimeError::new)?;
                let pattern = glob::Pattern::new(&pattern).map_err(RuntimeError::new)?;
                let changed = incomplete
                    || changed.iter().any(|path| {
                        pattern.matches_with(
                            path,
                            glob::MatchOptions {
                                case_sensitive: true,
                                require_literal_separator: true,
                                require_literal_leading_dot: false,
                            },
                        )
                    });
                stack.replace(ctx, changed);
                Ok(CallbackReturn::Return)
            }),
        )?;
        api.set_readonly(&ctx, true);
        module.set(ctx, "files", api)?;
        module.set(ctx, "context", context_table(ctx, context)?)?;
        ctx.set_global("cast", module);
        let files = config_files.clone();
        ctx.set_global(
            "__cast_module",
            native_callback(ctx, move |ctx, _, mut stack| {
                let name = stack.consume::<String>(ctx)?;
                let path = module_path(&name).map_err(RuntimeError::new)?;
                let path = if files
                    .is_file(&format!("{path}.lua"))
                    .map_err(RuntimeError::new)?
                {
                    format!("{path}.lua")
                } else {
                    format!("{path}/init.lua")
                };
                let source = files.read(&path).map_err(RuntimeError::new)?;
                validate_source(&source).map_err(RuntimeError::new)?;
                let closure = Closure::load(ctx, Some(&path), source.as_bytes())?;
                stack.replace(ctx, closure);
                Ok(CallbackReturn::Return)
            }),
        );
        let messages = diagnostics.clone();
        ctx.set_global(
            "print",
            native_callback(ctx, move |ctx, _, mut stack| {
                let mut message = String::new();
                for value in stack.consume::<Variadic<Vec<Value>>>(ctx)?.0 {
                    if !message.is_empty() {
                        message.push('\t');
                    }
                    let text = value.display().to_string();
                    if message.len().saturating_add(text.len()) > 4096 {
                        return Err(RuntimeError::new(anyhow::anyhow!(
                            "Lua diagnostic exceeds 4096 bytes"
                        ))
                        .into());
                    }
                    message.push_str(&text);
                }
                let mut messages = messages.borrow_mut();
                if messages.len() >= 128 {
                    return Err(RuntimeError::new(anyhow::anyhow!(
                        "Lua diagnostics exceed 128 lines"
                    ))
                    .into());
                }
                messages.push(message);
                stack.clear();
                Ok(CallbackReturn::Return)
            }),
        );
        let reserved = Table::new(&ctx);
        for name in RESERVED {
            reserved.set(ctx, name, module.get_value(ctx, name))?;
        }
        let metatable = Table::new(&ctx);
        metatable.set(ctx, "__metatable", false)?;
        metatable.set(
            ctx,
            "__newindex",
            native_callback(ctx, move |ctx, _, mut stack| {
                let (target, key, value) = stack.consume::<(Table, String, Value)>(ctx)?;
                if key == JOB_DEFAULTS {
                    if !matches!(value, Value::Nil | Value::Table(_)) {
                        return Err(RuntimeError::new(anyhow::anyhow!(
                            "cast.defaults must be a table"
                        ))
                        .into());
                    }
                    if let Value::Table(_) = value {
                        let defaults = value::to_json(ctx, value).map_err(RuntimeError::new)?;
                        crate::server::core::jobs::validate_defaults(&defaults)
                            .map_err(RuntimeError::new)?;
                    }
                    target.set(ctx, key, value)?;
                    stack.clear();
                    return Ok(CallbackReturn::Return);
                }
                if !SETTINGS.contains(&key.as_str()) {
                    return Err(RuntimeError::new(anyhow::anyhow!(
                        "unknown or reserved cast setting {key:?}"
                    ))
                    .into());
                }
                if !matches!(value, Value::Nil) {
                    let data = value::to_json(ctx, value).map_err(RuntimeError::new)?;
                    validate_settings(json!({key.clone(): data}), true)
                        .map_err(RuntimeError::new)?;
                }
                target.set(ctx, key, value)?;
                stack.clear();
                Ok(CallbackReturn::Return)
            }),
        )?;
        module.set_metatable(ctx, Some(metatable));
        module.set_intercept_all_writes(&ctx, true);
        Ok((ctx.stash(module), ctx.stash(reserved)))
    })?;
    let started = Instant::now();
    let mut fuel = limits.fuel;
    execute(
        &mut lua,
        "cast require",
        REQUIRE,
        limits,
        started,
        &mut fuel,
    )?;
    execute(&mut lua, source, &text, limits, started, &mut fuel)?;
    let settings = lua.try_enter(|ctx| {
        let module = ctx.fetch(&module);
        if !matches!(ctx.get_global_value("cast"), Value::Table(current) if current == module) {
            return Err(RuntimeError::new(anyhow::anyhow!("cast API must not be replaced")).into());
        }
        let reserved = ctx.fetch(&reserved);
        for name in RESERVED {
            let unchanged = match (module.get_value(ctx, name), reserved.get_value(ctx, name)) {
                (Value::Table(current), Value::Table(original)) => current == original,
                (Value::Function(current), Value::Function(original)) => current == original,
                _ => false,
            };
            if !unchanged {
                return Err(RuntimeError::new(anyhow::anyhow!(
                    "cast.{name} API must not be replaced"
                ))
                .into());
            }
        }
        let mut settings = serde_json::Map::new();
        let mut job_defaults = json!({});
        for (key, value) in module.iter(ctx) {
            let Value::String(key) = key else {
                return Err(
                    RuntimeError::new(anyhow::anyhow!("cast settings need string keys")).into(),
                );
            };
            let key = std::str::from_utf8(key.as_bytes()).map_err(RuntimeError::new)?;
            if RESERVED.contains(&key) {
                continue;
            }
            if key == JOB_DEFAULTS {
                job_defaults = value::to_json(ctx, value).map_err(RuntimeError::new)?;
                continue;
            }
            if !SETTINGS.contains(&key) {
                return Err(
                    RuntimeError::new(anyhow::anyhow!("unknown cast setting {key:?}")).into(),
                );
            }
            settings.insert(
                key.into(),
                value::to_json(ctx, value).map_err(RuntimeError::new)?,
            );
        }
        Ok((Json::Object(settings), job_defaults))
    })?;
    let (settings, job_defaults) = settings;
    let mut defaults = RepoConfig::default().snapshot()?;
    merge(&mut defaults, settings)?;
    let mut config = RepoConfig::from_snapshot(defaults.clone())?;
    let mut recipes = Vec::new();
    for (name, fields) in registered.borrow().iter() {
        let mut fields = fields
            .as_object()
            .context("recipe must be a table")?
            .clone();
        fields.remove("name");
        let desc = fields
            .remove("desc")
            .and_then(|value| value.as_str().map(str::to_owned));
        ensure!(
            !fields.contains_key("branches") && !fields.contains_key("trigger"),
            "branches and trigger are repository settings, not recipe settings"
        );
        let mut resolved = defaults.clone();
        merge(&mut resolved, Json::Object(fields)).with_context(|| format!("recipe {name:?}"))?;
        let resolved = RepoConfig::from_snapshot(resolved)?;
        recipes.push(Recipe {
            name: name.clone(),
            desc,
            flake_dir: resolved.flake_dir,
            attribute: resolved.attribute,
            discovery: resolved.discovery,
            lock_file: resolved.lock_file,
            cache: resolved.cache,
        });
    }
    config.recipes = Some(recipes);
    if !schedules.borrow().is_empty() {
        config.schedules = Some(
            schedules
                .borrow()
                .values()
                .map(|value| {
                    serde_json::from_value(value.clone())
                        .context("invalid cast.schedule; use { name, cron }")
                })
                .collect::<Result<_>>()?,
        );
    }
    if !inputs.borrow().is_empty() {
        config.inputs = Some(
            inputs
                .borrow()
                .values()
                .map(|value| {
                    serde_json::from_value(value.clone())
                        .context("invalid cast.input; use { name, default, description }")
                })
                .collect::<Result<_>>()?,
        );
    }
    if !jobs.borrow().is_empty() {
        let system = default_system.to_owned();
        config.jobs = Some(
            jobs.borrow()
                .values()
                .map(|fields| {
                    crate::server::core::jobs::JobSpec::from_lua(&job_defaults, fields, &system)
                })
                .collect::<Result<_>>()?,
        );
    }
    config.validate()?;
    let functions = std::mem::take(&mut *functions.borrow_mut());
    Ok(Evaluated {
        config,
        lua,
        functions,
    })
}

fn context_table<'gc>(
    ctx: luna::Context<'gc>,
    context: &RunContext,
) -> Result<Value<'gc>, luna::Error<'gc>> {
    let value = value::from_json(
        ctx,
        &json!({"branch":context.branch, "commit":context.commit,
            "default_branch":context.default_branch,
            "is_default_branch":context.branch == context.default_branch,
            "changed_files":context.changed_files, "changed_complete": !context.changed_incomplete,
            "tag":context.tag, "event":context.event, "schedule":context.schedule,
            "inputs":context.inputs, "change":context.change}),
    );
    if let Value::Table(table) = value {
        table
            .get::<_, Table>(ctx, "changed_files")?
            .set_readonly(&ctx, true);
        table.set_readonly(&ctx, true);
    }
    Ok(value)
}

fn native_callback<'gc, F>(ctx: luna::Context<'gc>, call: F) -> Callback<'gc>
where
    F: 'static
        + Fn(
            luna::Context<'gc>,
            luna::Execution<'gc, '_>,
            luna::Stack<'gc, '_>,
        ) -> Result<CallbackReturn<'gc>, luna::Error<'gc>>,
{
    Callback::from_fn(&ctx, move |ctx, execution, stack| {
        let position = execution.upper_lua_frame().map(|frame| {
            format!(
                "{}:{}",
                frame.chunk_name.display_lossy(),
                frame.current_line
            )
        });
        call(ctx, execution, stack).map_err(|error| {
            if let Some(position) = position {
                RuntimeError::new(anyhow::anyhow!("{position}: {error:#}")).into()
            } else {
                error
            }
        })
    })
}

fn validate_settings(settings: Json, repository: bool) -> Result<()> {
    ensure!(
        repository || (settings.get("branches").is_none() && settings.get("trigger").is_none()),
        "branches and trigger are repository settings, not recipe settings"
    );
    let mut defaults = RepoConfig::default().snapshot()?;
    merge(&mut defaults, settings)?;
    RepoConfig::from_snapshot(defaults)?;
    Ok(())
}

fn merge(target: &mut Json, settings: Json) -> Result<()> {
    for (key, mut value) in settings
        .as_object()
        .context("settings must be a table")?
        .clone()
    {
        ensure!(
            SETTINGS.contains(&key.as_str()),
            "unknown recipe setting {key:?}"
        );
        if key == "branches" && value == json!({}) {
            value = json!([]);
        }
        if key == "trigger" {
            let mut rules =
                serde_json::to_value(crate::server::core::triggers::TriggerRules::default())?;
            for (name, mut field) in value
                .as_object()
                .context("trigger must be a table")?
                .clone()
            {
                if matches!(
                    name.as_str(),
                    "branches"
                        | "branches_ignore"
                        | "tags"
                        | "tags_ignore"
                        | "paths"
                        | "paths_ignore"
                ) && field == json!({})
                {
                    field = json!([]);
                }
                rules[&name] = field;
            }
            let rules: crate::server::core::triggers::TriggerRules = serde_json::from_value(rules)?;
            rules.validate()?;
            target["trigger"] = serde_json::to_value(rules)?;
        } else if key == "cache" {
            for (key, mut value) in value.as_object().context("cache must be a table")?.clone() {
                if matches!(key.as_str(), "rules" | "no_pin") && value == json!({}) {
                    value = json!([]);
                }
                ensure!(
                    key != "rules" || value.is_array(),
                    "Lua cache.rules must be an ordered array of pattern/cache pairs"
                );
                target["cache"][key] = value;
            }
        } else {
            target[key] = value;
        }
    }
    Ok(())
}

fn module_path(name: &str) -> Result<String> {
    ensure!(
        !name.is_empty()
            && name.len() <= 256
            && name.split('.').all(|part| !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))),
        "invalid Lua module name"
    );
    Ok(format!(".cast/lua/{}", name.replace('.', "/")))
}

fn validate_source(source: &str) -> Result<()> {
    ensure!(
        source.len() <= files::FILE_LIMIT,
        "Lua source exceeds 1 MiB"
    );
    ensure!(
        !source.as_bytes().starts_with(b"\x1b"),
        "Lua bytecode is not allowed"
    );
    Ok(())
}

fn execute(
    lua: &mut Lua,
    name: &str,
    source: &str,
    limits: &Limits,
    started: Instant,
    remaining: &mut u64,
) -> Result<()> {
    let executor = lua.try_enter(|ctx| {
        let closure = Closure::load(ctx, Some(name), source.as_bytes())?;
        Ok(ctx.stash(Executor::start(ctx, closure.into(), ())))
    })?;
    loop {
        ensure!(*remaining > 0, "Lua total instruction budget exhausted");
        ensure!(
            started.elapsed() < Duration::from_millis(limits.timeout_ms),
            "Lua execution timed out"
        );
        ensure!(
            lua.total_memory() <= limits.memory_bytes,
            "Lua memory limit exceeded"
        );
        let slice = (*remaining).min(4096) as i32;
        let mut fuel = Fuel::with(slice);
        let finished = lua.enter(|ctx| ctx.fetch(&executor).step(ctx, &mut fuel))?;
        *remaining = remaining
            .saturating_sub((i64::from(slice) - i64::from(fuel.remaining())).max(1) as u64);
        ensure!(
            lua.total_memory() <= limits.memory_bytes,
            "Lua memory limit exceeded"
        );
        if finished {
            lua.try_enter(|ctx| {
                let result = ctx
                    .fetch(&executor)
                    .take_result::<Variadic<Vec<Value>>>(ctx)
                    .map_err(RuntimeError::new)??;
                if !result.0.is_empty() {
                    return Err(RuntimeError::new(anyhow::anyhow!(
                        "configuration chunks must not return values"
                    ))
                    .into());
                }
                Ok(())
            })?;
            return Ok(());
        }
    }
}

const REQUIRE: &str = r#"
local source = __cast_module
__cast_module = nil
local loaded = { cast = cast }
local loading = {}
function require(name)
    if loaded[name] ~= nil then return loaded[name] end
    if loading[name] then error("cyclic Lua module: " .. name) end
    loading[name] = true
    local ok, result = pcall(function() return source(name)() end)
    loading[name] = nil
    if not ok then error(result) end
    if result == nil then result = true end
    loaded[name] = result
    return result
end
"#;

#[cfg(test)]
mod tests;
