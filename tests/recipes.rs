use std::{os::unix::fs::PermissionsExt, path::Path, time::Duration};

use anyhow::{Result, ensure};
use muros::server::core::recipes::{Limits, RunContext};
use muros::server::recipes;

fn context() -> RunContext {
    RunContext {
        branch: "main".into(),
        default_branch: "main".into(),
        commit: "a".repeat(40),
        changed_files: vec!["Cargo.toml".into()],
        ..Default::default()
    }
}

#[tokio::test]
#[ignore = "requires bubblewrap and user namespaces; run oslo make test-lua-worker"]
async fn real_worker_runs_recipes_without_server_configuration() -> Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join("Cargo.toml"), "[package]")?;
    std::fs::write(
        root.path().join(".muros.lua"),
        r#"
        local muros = require('muros')
        assert(muros.files.read('Cargo.toml') == '[package]')
        assert(muros.files.changed('Cargo.toml'))
        assert(not pcall(function() return muros.files.read('/request.json') end))
        assert(not pcall(function() return muros.files.read('/etc/passwd') end))
        assert(os == nil and io == nil and loadfile == nil and dofile == nil)
        print('isolated worker ran')
        muros.recipe { name = 'tests', attribute = 'checks' }
        muros.recipe { name = 'lint', attribute = 'ci.lint' }
    "#,
    )?;
    let report = recipes::load(
        root.path(),
        context(),
        Limits::default(),
        Path::new(env!("CARGO_BIN_EXE_muros")),
    )
    .await?;
    assert_eq!(report.diagnostics, ["isolated worker ran"]);
    assert_eq!(report.config()?.recipes.unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
#[ignore = "requires bubblewrap and user namespaces; run oslo make test-lua-worker"]
async fn worker_errors_are_bounded_and_do_not_fall_back_to_legacy_configs() -> Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join("flake.nix"), "{ outputs = _: {}; }")?;
    std::fs::write(root.path().join(".muros.toml"), "attribute = 'legacy'")?;
    std::fs::write(
        root.path().join("muros.lua"),
        "muros.attribute = 'legacy-lua'; muros.recipe { name = 'legacy' }",
    )?;
    for (script, expected) in [
        ("error('deliberate error')", "deliberate error"),
        ("while true do end", "instruction budget"),
        ("return {}", "must not return"),
    ] {
        std::fs::write(root.path().join(".muros.lua"), script)?;
        let limits = Limits {
            fuel: 10_000,
            ..Default::default()
        };
        let report = recipes::load(
            root.path(),
            context(),
            limits,
            Path::new(env!("CARGO_BIN_EXE_muros")),
        )
        .await?;
        assert!(
            report
                .error
                .as_deref()
                .is_some_and(|error| error.contains(expected)),
            "{report:?}"
        );
        assert!(report.plan.is_none());
    }
    std::fs::write(
        root.path().join(".muros.lua"),
        "local muros = require('muros'); muros.branches = { 'main' }; muros.trigger = { branches = { 'main' } }",
    )?;
    let report = recipes::load(
        root.path(),
        context(),
        Limits::default(),
        Path::new(env!("CARGO_BIN_EXE_muros")),
    )
    .await?;
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|error| error.contains("branches has no effect")),
        "an invalid configuration is a Lua error, not an infrastructure failure: {report:?}"
    );
    std::fs::remove_file(root.path().join(".muros.lua"))?;
    let config = recipes::load(
        root.path(),
        context(),
        Limits::default(),
        Path::new("/nonexistent-worker"),
    )
    .await?
    .config()?;
    assert!(config.attribute.is_none());
    assert!(config.recipes.is_none());
    std::fs::remove_file(root.path().join("muros.lua"))?;
    std::fs::remove_file(root.path().join("flake.nix"))?;
    assert_missing_recipe(root.path()).await;
    Ok(())
}

async fn assert_missing_recipe(root: &Path) {
    let error = recipes::load(
        root,
        context(),
        Limits::default(),
        Path::new("/nonexistent-worker"),
    )
    .await
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("repository needs a root flake.nix or .muros.lua"),
        "{error:#}"
    );
}

#[tokio::test]
async fn missing_root_flake_and_recipe_fails_before_starting_a_worker() -> Result<()> {
    let root = tempfile::tempdir()?;
    assert_missing_recipe(root.path()).await;
    for name in [".muros.toml", "muros.toml", "muros.lua", ".build.lua"] {
        std::fs::write(root.path().join(name), "muros.recipe { name = 'ignored' }")?;
        assert_missing_recipe(root.path()).await;
    }
    Ok(())
}

#[tokio::test]
async fn root_flake_infers_checks_without_lua_or_toml_configuration() -> Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join("flake.nix"), "{ outputs = _: {}; }")?;
    for name in [".muros.toml", "muros.toml", "muros.lua", ".build.lua"] {
        std::fs::write(
            root.path().join(name),
            "invalid configuration must be ignored",
        )?;
    }
    let config = recipes::load(
        root.path(),
        context(),
        Limits::default(),
        Path::new("/nonexistent-worker"),
    )
    .await?
    .config()?;
    assert!(config.attribute.is_none());
    assert_eq!(config.flake_dir, Path::new("."));
    assert!(config.recipes.is_none());
    assert!(config.cache.default.is_none());
    assert!(!config.cache.pin);
    Ok(())
}

#[tokio::test]
#[ignore = "requires bubblewrap and user namespaces; run oslo make test-lua-worker"]
async fn offline_cli_evaluates_current_checkout_without_a_database() -> Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::write(
        root.path().join(".muros.lua"),
        "assert(muros.files.changed('.muros.lua')); muros.recipe { name = 'cli' }",
    )?;
    for args in [
        vec!["init", "-b", "main"],
        vec!["add", "."],
        vec![
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.org",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "test:lua recipe fixture",
        ],
    ] {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(root.path())
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()?;
        ensure!(status.success(), "Git fixture setup failed");
    }
    let output = muros::server::core::process::output(
        tokio::process::Command::new(env!("CARGO_BIN_EXE_muros"))
            .args(["admin", "-f", "/nonexistent-server-config", "check-recipes"])
            .arg(root.path()),
        Duration::from_secs(10),
        1024 * 1024,
    )
    .await?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: muros::server::core::recipes::Report = serde_json::from_slice(&output.stdout)?;
    assert_eq!(report.config()?.recipes.unwrap()[0].name, "cli");
    assert!(!root.path().join("server.db").exists());
    Ok(())
}

#[test]
#[ignore = "requires bubblewrap; run oslo make test-lua-worker"]
fn sandbox_has_no_network_share_daemon_socket_or_parent_proc() -> Result<()> {
    let root = tempfile::tempdir()?;
    let input = tempfile::NamedTempFile::new()?;
    let command = recipes::command(
        root.path(),
        None,
        Path::new(env!("CARGO_BIN_EXE_muros")),
        input.path(),
    )?;
    let args = command
        .as_std()
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert!(args.contains(&"--unshare-all".into()));
    assert!(args.contains(&"--unshare-user".into()));
    assert!(
        !args
            .iter()
            .any(|arg| arg == "--share-net" || arg.contains("daemon-socket") || arg == "/proc")
    );
    Ok(())
}

fn sandbox_probe(root: &Path, body: &str) -> Result<tokio::process::Command> {
    let shell = muros::server::core::eval::executable("bash")?.canonicalize()?;
    let executable = root.join("probe");
    std::fs::write(
        &executable,
        format!("#!{}\nset -eu\n{body}\n", shell.display()),
    )?;
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))?;
    let request = root.join("request");
    std::fs::write(&request, "test request")?;
    recipes::command(root, None, &executable, &request)
}

#[tokio::test]
#[ignore = "requires bubblewrap and user namespaces; run oslo make test-lua-worker"]
async fn actual_sandbox_denies_host_files_writes_and_host_network() -> Result<()> {
    let root = tempfile::tempdir()?;
    let secret = tempfile::NamedTempFile::new()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let body = format!(
        "test ! -e /proc/self\n\
         test ! -e /nix/var/nix/daemon-socket/socket\n\
         test ! -e '{}'\n\
         if (echo changed > /worktree/request) 2>/dev/null; then exit 10; fi\n\
         if (exec 3<>/dev/tcp/127.0.0.1/{}) 2>/dev/null; then exit 11; fi\n\
         test \"$HOME\" = /tmp\n\
         echo sandbox-isolated",
        secret.path().display(),
        listener.local_addr()?.port()
    );
    let output = muros::server::core::process::output(
        &mut sandbox_probe(root.path(), &body)?,
        Duration::from_secs(5),
        4096,
    )
    .await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"sandbox-isolated\n");
    assert_eq!(
        std::fs::read_to_string(root.path().join("request"))?,
        "test request"
    );
    Ok(())
}

fn descendants(pid: u32) -> Vec<u32> {
    let mut result = Vec::new();
    if let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) {
        for task in tasks.flatten() {
            let children =
                std::fs::read_to_string(task.path().join("children")).unwrap_or_default();
            for child in children
                .split_whitespace()
                .filter_map(|pid| pid.parse::<u32>().ok())
            {
                result.push(child);
                result.extend(descendants(child));
            }
        }
    }
    result
}

#[tokio::test]
#[ignore = "requires bubblewrap and user namespaces; run oslo make test-lua-worker"]
async fn cancellation_and_deadline_reap_the_sandbox_descendants() -> Result<()> {
    for cancel in [true, false] {
        let root = tempfile::tempdir()?;
        let sleep = muros::server::core::eval::executable("sleep")?.canonicalize()?;
        let mut command = sandbox_probe(
            root.path(),
            &format!("(exec -a sleep {} 60) & wait", sleep.display()),
        )?;
        let task = tokio::spawn(async move {
            muros::server::core::process::output(&mut command, Duration::from_secs(2), 4096).await
        });
        let mut owned = Vec::new();
        for _ in 0..100 {
            if let Some(pid) = descendants(std::process::id()).into_iter().find(|pid| {
                std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|args| {
                    args.split(|byte| *byte == 0)
                        .any(|arg| arg == root.path().as_os_str().as_encoded_bytes())
                })
            }) {
                owned = descendants(pid);
                if owned.len() >= 2 {
                    owned.push(pid);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if owned.len() < 3 {
            for pid in descendants(std::process::id()) {
                eprintln!(
                    "probe child {pid}: {:?}",
                    std::fs::read_to_string(format!("/proc/{pid}/cmdline"))
                );
            }
            task.abort();
            let result = task.await;
            if let Ok(Ok(output)) = result {
                eprintln!(
                    "probe exited {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            anyhow::bail!("sandbox did not start its probe descendants: {owned:?}");
        }
        if cancel {
            task.abort();
            assert!(task.await.is_err_and(|error| error.is_cancelled()));
        } else {
            match task.await? {
                Err(error) => assert!(error.to_string().contains("timed out"), "{error:#}"),
                Ok(output) => anyhow::bail!(
                    "probe exited early {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                ),
            }
        }
        for _ in 0..200 {
            if owned
                .iter()
                .all(|pid| !Path::new(&format!("/proc/{pid}")).exists())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for pid in owned {
            assert!(
                !Path::new(&format!("/proc/{pid}")).exists(),
                "sandbox process {pid} was not reaped"
            );
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires bubblewrap and user namespaces; run oslo make test-lua-worker"]
async fn worker_native_allocation_failure_and_diagnostics_do_not_affect_the_host() -> Result<()> {
    let root = tempfile::tempdir()?;
    let executable = Path::new(env!("CARGO_BIN_EXE_muros"));
    std::fs::write(
        root.path().join(".muros.lua"),
        "local x = string.rep('x', 1024*1024*1024); print(#x)",
    )?;
    let limits = Limits {
        memory_bytes: 1024 * 1024,
        ..Default::default()
    };
    let error = recipes::load(root.path(), context(), limits, executable)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Lua worker exited"), "{error:#}");
    for (script, expected) in [
        ("for i = 1, 129 do print('line') end", "diagnostics exceed"),
        ("print(string.rep('x', 4097))", "diagnostic exceeds"),
    ] {
        std::fs::write(root.path().join(".muros.lua"), script)?;
        let report = recipes::load(root.path(), context(), Limits::default(), executable).await?;
        assert!(report.error.unwrap().contains(expected));
        assert!(report.plan.is_none());
        assert!(report.diagnostics.len() <= 128);
    }
    std::fs::write(
        root.path().join(".muros.lua"),
        "muros.recipe { name = 'recovered' }",
    )?;
    let report = recipes::load(root.path(), context(), Limits::default(), executable).await?;
    assert_eq!(report.config()?.recipes.unwrap()[0].name, "recovered");
    Ok(())
}
