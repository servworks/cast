use super::*;

fn context() -> RunContext {
    RunContext {
        branch: "main".into(),
        default_branch: "main".into(),
        commit: "a".repeat(40),
        changed_files: vec!["src/main.rs".into(), "deleted.txt".into()],
        ..Default::default()
    }
}

#[test]
fn trigger_settings_are_typed_repository_values() -> Result<()> {
    let config = run(r#"
        cast.trigger = { mode = "tag", branches = { "main" }, tags = { "v*" },
            tags_ignore = { "*-rc*" }, paths = { "src/**" }, paths_ignore = {} }
        cast.cache = { pin = true, pin_name = "{name}-{system}" }
        cast.recipe { name = "release" }
    "#)?;
    let rules = config.trigger.unwrap();
    assert_eq!(rules.mode, crate::server::core::triggers::Mode::Tag);
    assert!(rules.branch("main", "develop"));
    assert!(!rules.tag("v1-rc1"));
    assert!(rules.paths_ignore.is_empty());
    for source in [
        "cast.trigger = { mode = 'unknown' }",
        "cast.trigger = { tags = { '[' } }",
        "cast.trigger = { typo = true }",
        "cast.recipe { name = 'bad', trigger = {} }",
    ] {
        assert!(run(source).is_err(), "{source}");
    }
    Ok(())
}

fn run(source: &str) -> Result<RepoConfig> {
    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join(".cast.lua"), source)?;
    evaluate(root.path(), ".cast.lua", &context(), &Limits::default()).config()
}

#[test]
fn repository_recipe_builds_binaries_in_the_server_default_cache() -> Result<()> {
    let config = run(include_str!("../../../../.cast.lua"))?;
    let recipes = config.recipes.as_ref().unwrap();
    assert_eq!(recipes[0].name, "build");
    assert_eq!(
        recipes[0].attribute.as_deref(),
        Some("artifacts.x86_64-linux")
    );
    assert!(recipes.iter().all(|recipe| recipe.cache.default.is_none()));
    let checks = &recipes[1..];
    assert!(checks.len() > 20 && checks.iter().any(|recipe| recipe.name == "vm-jobs"));
    for recipe in checks {
        let check = recipe.name.strip_prefix("vm-").unwrap();
        assert_eq!(
            recipe.attribute.as_deref(),
            Some(format!("checks.x86_64-linux.{check}").as_str())
        );
    }
    assert_eq!(
        config
            .publish_target("build::cast", "x86_64-linux", true)?
            .cache,
        "packages"
    );
    Ok(())
}

#[test]
fn selfhost_fixture_keeps_test_jobs_and_cache_isolated() -> Result<()> {
    let config = run(include_str!("../../../../tests/vm/selfhost.cast.lua"))?;
    let recipes = config.recipes.as_ref().unwrap();
    assert_eq!(recipes.len(), 1);
    assert_eq!(recipes[0].name, "ci");
    assert_eq!(recipes[0].attribute.as_deref(), Some("ci.x86_64-linux"));
    assert_eq!(recipes[0].flake_dir, Path::new("source"));
    assert_eq!(
        config
            .publish_target("ci::tests", "x86_64-linux", true)?
            .cache,
        "cast-ci"
    );
    Ok(())
}

#[test]
fn settings_recipes_inheritance_and_ordered_snapshots() -> Result<()> {
    let config = run(r#"
        local cast = require("cast")
        cast.attribute = "ci"
        cast.branches = { "feature/*" }
        cast.cache = { pin = true, pin_name = "{recipe}-{name}", rules = {
            {"kernel-*", "kernels"}, {"*", "packages"}
        } }
        cast.recipe { name = "one" }
        cast.recipe { name = "two", attribute = "packages", flake_dir = "nested" }
        cast.recipe { name = "one", attribute = "checks" }
    "#)?;
    let recipes = config.recipes.as_ref().unwrap();
    assert_eq!(recipes.len(), 2);
    assert_eq!(recipes[0].name, "one");
    assert_eq!(recipes[0].attribute.as_deref(), Some("checks"));
    assert_eq!(recipes[1].flake_dir, Path::new("nested"));
    assert_eq!(config.branches, ["feature/*"]);
    let config = RepoConfig::from_snapshot(serde_json::from_str(&serde_json::to_string(
        &config.snapshot()?,
    )?)?)?;
    let target =
        config.publish_target("one::checks.x86_64-linux.kernel-test", "x86_64-linux", true)?;
    assert_eq!(target.cache, "kernels");
    assert_eq!(target.pin.as_deref(), Some("one-kernel-test"));
    assert_eq!(
        config
            .publish_target("two::other", "x86_64-linux", false)?
            .cache,
        "packages"
    );
    assert!(
        config
            .publish_target("absent::other", "x86_64-linux", false)
            .is_err()
    );
    Ok(())
}

#[test]
fn no_matching_recipe_is_an_empty_plan() -> Result<()> {
    let config = run("if cast.files.exists('Cargo.toml') then cast.recipe { name = 'rust' } end")?;
    assert!(config.recipes.unwrap().is_empty());
    assert_eq!(
        run("cast.branches = {}; cast.cache = { rules = {}, no_pin = {} }")?
            .branches
            .len(),
        0
    );
    Ok(())
}

#[test]
fn discovery_defaults_and_explicit_selection_survive_snapshots() -> Result<()> {
    use crate::server::core::repo_config::DiscoveryRoot;
    let config = run("cast.recipe { name = 'auto' }")?;
    let recipe = &config.recipes.as_ref().unwrap()[0];
    assert!(recipe.attribute.is_none());
    assert_eq!(
        recipe.discovery,
        [DiscoveryRoot::Packages, DiscoveryRoot::Checks]
    );
    let config = run(
        "cast.discovery = { 'hydraJobs', 'nixosConfigurations' }; cast.recipe { name = 'all' }",
    )?;
    assert_eq!(
        config.recipes.unwrap()[0].discovery,
        [DiscoveryRoot::HydraJobs, DiscoveryRoot::NixosConfigurations]
    );
    let legacy = RepoConfig::from_snapshot(json!({"attribute":"ci", "recipes":[{
        "name":"legacy", "flake_dir":".", "attribute":"checks", "lock_file":"flake.lock", "cache":{}
    }]}))?;
    assert_eq!(legacy.attribute.as_deref(), Some("ci"));
    assert!(
        legacy.recipes.unwrap()[0]
            .config()
            .discovery_expression()
            .is_none()
    );
    for source in [
        "cast.discovery = {}",
        "cast.discovery = { 'apps' }",
        "cast.discovery = { 'checks', 'checks' }",
    ] {
        assert!(run(source).is_err(), "{source}");
    }
    Ok(())
}

#[test]
fn file_context_conditions_and_source_modules() -> Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::create_dir_all(root.path().join(".cast/lua/recipes"))?;
    std::fs::create_dir(root.path().join("src"))?;
    std::fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname = 'example'\n",
    )?;
    std::fs::write(root.path().join("src/main.rs"), "fn main() {}")?;
    std::fs::write(
        root.path().join(".cast/lua/recipes/init.lua"),
        r#"
        local cast = require('cast')
        return { register = function(name) cast.recipe { name = name } end }
    "#,
    )?;
    std::fs::write(
        root.path().join(".cast.lua"),
        r#"
        assert(cast.context.branch == 'main' and cast.context.is_default_branch)
        assert(cast.files.is_dir('src') and cast.files.is_file('Cargo.toml'))
        assert(cast.files.read('Cargo.toml'):find('example'))
        assert(cast.files.glob('src/*.rs')[1] == 'src/main.rs')
        assert(cast.files.changed('src/**') and cast.files.changed('deleted.txt'))
        assert(not cast.files.changed('docs/**'))
        local recipes = require('recipes')
        assert(require('recipes') == recipes)
        for _, name in ipairs({'tests', 'lint'}) do recipes.register(name) end
        print('two recipes')
    "#,
    )?;
    let report = evaluate(root.path(), ".cast.lua", &context(), &Limits::default());
    assert_eq!(report.diagnostics, ["two recipes"]);
    assert_eq!(report.config()?.recipes.unwrap().len(), 2);
    Ok(())
}

#[test]
fn host_capabilities_are_absent_and_context_is_readonly() -> Result<()> {
    run(r#"
        for _, key in ipairs({'io', 'os', 'debug', 'package', 'load', 'loadfile', 'dofile', 'collectgarbage', 'coroutine', '__cast_module'}) do
            assert(_G[key] == nil, key)
        end
        assert(string.dump == nil and math.random == nil and math.randomseed == nil)
        assert(not pcall(function() cast.context.branch = 'other' end))
        assert(not pcall(function() rawset(cast.context, 'branch', 'other') end))
        assert(not pcall(function() cast.files.read = print end))
        assert(not pcall(function() require('os') end))
        assert(not pcall(function() require('../escape') end))
    "#)?;
    Ok(())
}

#[test]
fn invalid_configurations_do_not_fall_back() {
    for source in [
        "this is not Lua",
        "return {}",
        "cast.atribute = 'checks'",
        "cast = {}",
        "cast.recipe = function() end",
        "cast.files = {}",
        "cast.context = nil",
        "cast.recipe { name = '../escape' }",
        "cast.recipe { name = 'x', attribute = '' }",
        "cast.recipe { name = 'x', flake_dir = '../escape' }",
        "cast.recipe { name = 'x', command = 'id' }",
        "cast.recipe { name = 'x', branches = {} }",
        "cast.cache = { rules = { ['*'] = 'cache' } }",
        "cast.cache = { typo = true }",
        "cast.branches = { [1000000000] = 'main' }",
        "cast.branches = { [1] = 'main', typo = 'other' }",
        "local t = {}; t.self = t; cast.cache = t",
        "cast.attribute = function() end",
        "cast.attribute = 0/0",
    ] {
        assert!(run(source).is_err(), "accepted {source}");
    }
}

#[test]
fn bounded_execution_and_diagnostics() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = root.path().join(".cast.lua");
    std::fs::write(&source, "while true do end")?;
    let limits = Limits {
        fuel: 1_000,
        ..Default::default()
    };
    let report = evaluate(root.path(), ".cast.lua", &context(), &limits);
    assert!(report.error.unwrap().contains("instruction budget"));
    std::fs::write(
        &source,
        "local t = {}; for i = 1, 1000 do t[i] = string.rep('x', 10000) end",
    )?;
    let limits = Limits {
        memory_bytes: 1024 * 1024,
        ..Default::default()
    };
    assert!(
        evaluate(root.path(), ".cast.lua", &context(), &limits)
            .error
            .unwrap()
            .contains("memory limit")
    );
    std::fs::write(&source, "for i = 1, 129 do print('message') end")?;
    let report = evaluate(root.path(), ".cast.lua", &context(), &Limits::default());
    assert_eq!(report.diagnostics.len(), 128);
    assert!(report.error.unwrap().contains("diagnostics"));
    Ok(())
}

#[test]
fn path_escape_symlinks_and_file_bounds() -> Result<()> {
    let root = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    std::fs::write(outside.path().join("secret"), "secret")?;
    std::os::unix::fs::symlink(outside.path(), root.path().join("escape"))?;
    std::os::unix::fs::symlink(outside.path().join("secret"), root.path().join("secret"))?;
    let files = files::Files::new(root.path())?;
    for path in ["/etc/passwd", "../secret", ".git/config", "x/../../secret"] {
        assert!(files.read(path).is_err(), "read {path}");
        assert!(files.exists(path).is_err(), "found {path}");
    }
    std::fs::write(root.path().join("plain"), "plain")?;
    for path in ["escape/secret", "secret", "plain/child"] {
        assert!(files.read(path).is_err(), "read {path}");
        assert!(!files.exists(path)?, "found {path}");
        assert!(
            !files.is_file(path)? && !files.is_dir(path)?,
            "typed {path}"
        );
    }
    assert_eq!(files.glob("**")?, ["plain"]);
    assert_eq!(files.glob("**")?, ["plain"]);
    std::fs::write(root.path().join("huge"), vec![b'x'; files::FILE_LIMIT + 1])?;
    assert!(files.read("huge").is_err());
    std::fs::write(root.path().join("binary"), [255])?;
    assert!(files.read("binary").is_err());
    Ok(())
}

#[test]
fn only_canonical_root_recipe_is_accepted() -> Result<()> {
    let root = tempfile::tempdir()?;
    let script = "cast.attribute = 'ci'; cast.recipe { name = 'build' }";
    std::fs::create_dir(root.path().join("nested"))?;
    std::fs::write(root.path().join("nested/.cast.lua"), script)?;
    std::fs::write(root.path().join(".build.lua"), script)?;
    std::fs::write(root.path().join(".cast.toml"), "attribute = 'legacy'")?;
    assert!(
        source_name(root.path())
            .unwrap_err()
            .to_string()
            .contains("repository needs a root flake.nix or .cast.lua")
    );
    for name in ["cast.lua", ".build.lua", ".cast.toml", "cast.toml"] {
        std::fs::write(root.path().join(name), script)?;
        assert!(source_name(root.path()).is_err());
        assert!(
            evaluate(root.path(), name, &context(), &Limits::default())
                .error
                .unwrap()
                .contains("invalid Lua configuration filename")
        );
    }
    std::fs::write(root.path().join(".cast.lua"), script)?;
    assert_eq!(source_name(root.path())?, Some(".cast.lua"));
    assert_eq!(
        evaluate(root.path(), ".cast.lua", &context(), &Limits::default())
            .config()?
            .recipes
            .unwrap()[0]
            .attribute
            .as_deref(),
        Some("ci")
    );
    std::fs::remove_file(root.path().join(".cast.lua"))?;
    std::fs::create_dir(root.path().join(".cast.lua"))?;
    assert!(source_name(root.path()).is_err());
    std::fs::remove_dir(root.path().join(".cast.lua"))?;
    std::os::unix::fs::symlink("cast.lua", root.path().join(".cast.lua"))?;
    assert!(source_name(root.path()).is_err());
    std::fs::remove_file(root.path().join(".cast.lua"))?;
    assert!(source_name(root.path()).is_err());
    Ok(())
}

#[test]
fn cyclic_modules_and_binary_chunks_are_rejected() -> Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join(".cast.lua"), "require('cycle')")?;
    assert_eq!(source_name(root.path())?, Some(".cast.lua"));
    std::fs::create_dir_all(root.path().join(".cast/lua"))?;
    std::fs::write(root.path().join(".cast/lua/cycle.lua"), "require('cycle')")?;
    assert!(
        evaluate(root.path(), ".cast.lua", &context(), &Limits::default())
            .error
            .unwrap()
            .contains("cyclic")
    );
    std::fs::write(root.path().join(".cast.lua"), "\x1bLua")?;
    assert!(
        evaluate(root.path(), ".cast.lua", &context(), &Limits::default())
            .error
            .unwrap()
            .contains("bytecode")
    );
    Ok(())
}

#[test]
fn root_flake_inference_and_lua_override_require_regular_files() -> Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join("nested"))?;
    std::fs::write(root.path().join("nested/flake.nix"), "{}")?;
    assert!(source_name(root.path()).is_err());
    std::os::unix::fs::symlink("nested/flake.nix", root.path().join("flake.nix"))?;
    assert!(source_name(root.path()).is_err());
    std::fs::remove_file(root.path().join("flake.nix"))?;
    std::fs::create_dir(root.path().join("flake.nix"))?;
    assert!(source_name(root.path()).is_err());
    std::fs::remove_dir(root.path().join("flake.nix"))?;
    std::fs::write(root.path().join("flake.nix"), "{}")?;
    assert_eq!(source_name(root.path())?, None);
    std::fs::write(root.path().join(".cast.lua"), "error('override must fail')")?;
    assert_eq!(source_name(root.path())?, Some(".cast.lua"));
    assert!(
        evaluate(root.path(), ".cast.lua", &context(), &Limits::default())
            .error
            .unwrap()
            .contains("override must fail")
    );
    std::fs::remove_file(root.path().join(".cast.lua"))?;
    std::os::unix::fs::symlink("nested/flake.nix", root.path().join(".cast.lua"))?;
    assert!(source_name(root.path()).is_err());
    Ok(())
}

#[test]
fn runtime_and_module_errors_include_the_source_line() -> Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::create_dir_all(root.path().join(".cast/lua"))?;
    std::fs::write(
        root.path().join(".cast/lua/bad.lua"),
        "local x = 1\nerror('module-proof')",
    )?;
    for (source, expected) in [
        ("local x = 1\nerror('main-proof')", ".cast.lua:2:"),
        ("require('bad')", ".cast/lua/bad.lua:2:"),
        ("local x = 1\ncast.atribute = 'checks'", ".cast.lua:2:"),
        ("local x = 1\ncast.attribute = ''", ".cast.lua:2:"),
        (
            "local x = 1\ncast.recipe { name = 'ok', command = 'id' }",
            ".cast.lua:2:",
        ),
        (
            "local x = 1\ncast.recipe { name = '../invalid' }",
            ".cast.lua:2:",
        ),
        (
            "local x = 1\ncast.job { name = 'a', run = 'true', timout = '5m' }",
            ".cast.lua:2:",
        ),
        (
            "local x = 1\n\ncast.job { name = 'a', run = 'true', shell = 3 }",
            ".cast.lua:3:",
        ),
        (
            "local x = 1\ncast.defaults = { conccurency = 'x' }",
            ".cast.lua:2:",
        ),
    ] {
        std::fs::write(root.path().join(".cast.lua"), source)?;
        let error = evaluate(root.path(), ".cast.lua", &context(), &Limits::default())
            .error
            .unwrap();
        assert!(error.contains(expected), "{error}");
    }
    Ok(())
}

#[test]
fn jobs_register_by_name_inherit_defaults_and_survive_snapshots() -> Result<()> {
    let config = run(r#"
        local cast = require("cast")
        cast.defaults = { shell = ".#ci", timeout = "20m" }
        cast.recipe { name = "static", attribute = "packages" }
        cast.job { name = "test", run = "cargo test" }
        cast.job { name = "test", run = "cargo test --locked" }
        cast.job { name = "hello", run = "hello", packages = { "hello" } }
    "#)?;
    let jobs = config.jobs.unwrap();
    assert_eq!(jobs[0].shell.as_deref(), Some(".#ci"));
    assert_eq!(jobs[1].shell, None, "packages replaces an inherited shell");
    assert_eq!(jobs[1].packages, ["hello"]);
    assert_eq!(jobs[1].timeout_seconds, 1200);
    let inherited = run(r#"
        local cast = require("cast")
        cast.defaults = { packages = { "hello" } }
        cast.recipe { name = "static", attribute = "packages" }
        cast.job { name = "test", shell = ".#ci", run = "cargo test" }
    "#)?;
    let job = &inherited.jobs.unwrap()[0];
    assert!(job.packages.is_empty() && job.shell.as_deref() == Some(".#ci"));
    let error = run(r#"
        local cast = require("cast")
        cast.recipe { name = "static", attribute = "packages" }
        cast.job { name = "both", run = "true", shell = ".#ci", packages = { "hello" } }
    "#)
    .err()
    .map(|error| format!("{error:#}"));
    assert!(
        error
            .as_deref()
            .unwrap_or_default()
            .contains("set shell or packages"),
        "{error:?}"
    );
    let config = run(r#"
        local cast = require("cast")
        cast.defaults = { timeout = "20m" }
        cast.recipe { name = "static", attribute = "packages" }
        cast.job { name = "test", shell = ".#ci", run = "cargo test" }
        cast.job { name = "test", shell = ".#ci", run = "cargo test --locked" }
        cast.job { name = "hello", run = "hello", packages = { "hello" } }
    "#)?;
    let jobs = config.jobs.clone().unwrap();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0].name, "test");
    assert_eq!(jobs[0].run, "cargo test --locked");
    assert_eq!(jobs[0].timeout_seconds, 1200);
    assert_eq!(jobs[1].packages, ["hello"]);
    let restored = RepoConfig::from_snapshot(config.snapshot()?)?;
    assert_eq!(restored.jobs, config.jobs);
    assert!(run("local cast = require('cast'); cast.defaults = 3").is_err());
    assert!(run("local cast = require('cast'); cast.job = nil").is_err());
    assert!(run("local cast = require('cast'); cast.recipe { name = 'x' }; cast.job { name = 'x', run = 'true' }").is_err());
    Ok(())
}

#[test]
fn schedules_and_inputs_register_and_reach_the_context() -> Result<()> {
    let config = run(r#"
        local cast = require("cast")
        cast.schedule { name = "nightly", cron = "17 3 * * *" }
        cast.input { name = "seconds", default = "600", description = "fuzz seconds" }
        cast.recipe { name = "build" }
    "#)?;
    let schedules = config.schedules.unwrap();
    assert_eq!(schedules[0].cron, "17 3 * * *");
    assert_eq!(config.inputs.unwrap()[0].default.as_deref(), Some("600"));
    assert!(run("local cast = require('cast'); cast.schedule { name = 'bad', cron = 'never' }; cast.recipe { name = 'x' }").is_err());
    let root = tempfile::tempdir()?;
    std::fs::write(
        root.path().join(".cast.lua"),
        r#"local cast = require("cast")
        assert(cast.context.event == "schedule")
        assert(cast.context.schedule == "nightly")
        assert(cast.context.inputs.seconds == "60")
        cast.recipe { name = "fuzz" }"#,
    )?;
    let mut scheduled = context();
    scheduled.event = "schedule".into();
    scheduled.schedule = Some("nightly".into());
    scheduled.inputs.insert("seconds".into(), "60".into());
    evaluate(root.path(), ".cast.lua", &scheduled, &Limits::default()).config()?;
    Ok(())
}

#[test]
fn a_separate_config_root_supplies_lua_while_files_come_from_the_worktree() -> Result<()> {
    let base = tempfile::tempdir()?;
    let head = tempfile::tempdir()?;
    std::fs::create_dir_all(base.path().join(".cast/lua/lib"))?;
    std::fs::write(
        base.path().join(".cast/lua/lib/helpers.lua"),
        "return { name = 'from-base' }",
    )?;
    std::fs::write(
        base.path().join(".cast.lua"),
        r#"local cast = require("cast")
        local helpers = require("lib.helpers")
        assert(cast.context.change.trusted == false)
        if cast.files.exists("marker") then
            cast.recipe { name = helpers.name }
        end"#,
    )?;
    std::fs::write(
        head.path().join(".cast.lua"),
        "local cast = require('cast'); cast.recipe { name = 'from-head' }",
    )?;
    std::fs::write(head.path().join("marker"), "head file")?;
    let mut untrusted = context();
    untrusted.event = "change".into();
    untrusted.change = Some(Change {
        id: "7".into(),
        base_ref: "refs/heads/main".into(),
        head_ref: None,
        trusted: false,
        meta: Default::default(),
    });
    let report = evaluate_with(
        base.path(),
        head.path(),
        ".cast.lua",
        &untrusted,
        &Limits::default(),
    );
    let config = report.config()?;
    let names: Vec<_> = config
        .recipes
        .unwrap()
        .into_iter()
        .map(|recipe| recipe.name)
        .collect();
    assert_eq!(names, ["from-base"]);
    Ok(())
}

#[test]
fn file_hashes_are_stable_and_follow_content() -> Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join("Cargo.lock"), "first")?;
    std::fs::write(root.path().join("other.lock"), "other")?;
    let script = r#"local cast = require("cast")
    local one = cast.files.hash("Cargo.lock")
    assert(one == cast.files.hash("Cargo.lock"))
    assert(#one == 64)
    assert(one ~= cast.files.hash("Cargo.lock", "*.lock"))
    cast.recipe { name = "r" .. string.sub(one, 1, 8) }"#;
    std::fs::write(root.path().join(".cast.lua"), script)?;
    let first = evaluate(root.path(), ".cast.lua", &context(), &Limits::default()).config()?;
    std::fs::write(root.path().join("Cargo.lock"), "second")?;
    let second = evaluate(root.path(), ".cast.lua", &context(), &Limits::default()).config()?;
    assert_ne!(
        first.recipes.unwrap()[0].name,
        second.recipes.unwrap()[0].name
    );
    std::fs::write(
        root.path().join(".cast.lua"),
        "local cast = require('cast'); cast.files.hash()",
    )?;
    assert!(
        evaluate(root.path(), ".cast.lua", &context(), &Limits::default())
            .config()
            .is_err()
    );
    Ok(())
}
