use std::{collections::BTreeSet, path::Path, time::Duration};

use anyhow::{Result, ensure};
use cast::server::core::{
    eval::{self, EvalEvent, EvalJob, EvalSettings, ProcfsMode},
    repo_config::{DiscoveryRoot, RepoConfig},
};
use tokio::{process::Command, sync::mpsc};

async fn git(root: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=Cast fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .await?;
    ensure!(
        output.status.success(),
        "git fixture: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

async fn evaluate(source: &str, config: RepoConfig) -> Result<Vec<EvalJob>> {
    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join("flake.nix"), source)?;
    git(root.path(), &["init", "-b", "main"]).await?;
    git(root.path(), &["add", "flake.nix"]).await?;
    git(root.path(), &["commit", "-m", "test:discovery fixture"]).await?;
    let revision = git(root.path(), &["rev-parse", "HEAD"]).await?;
    let settings = EvalSettings {
        revision,
        workers: 1,
        max_memory_size: 128,
        sandbox: false,
        procfs: ProcfsMode::Private,
        timeout: Duration::from_secs(30),
        gc_roots: root.path().join("roots"),
        netrc_file: None,
        substituters: vec![],
        trusted_public_keys: vec![],
        lock_override: None,
    };
    std::fs::create_dir(&settings.gc_roots)?;
    let command = eval::command(root.path(), &config, &settings, None)?;
    let (tx, mut rx) = mpsc::channel(16);
    let task = eval::run(command, settings.timeout, tx, None);
    let collect = async {
        let mut jobs = Vec::new();
        while let Some(event) = rx.recv().await {
            match event {
                EvalEvent::Job(job) => jobs.push(job),
                EvalEvent::Diagnostic(bytes) => eprint!("{}", String::from_utf8_lossy(&bytes)),
            }
        }
        jobs
    };
    let (result, jobs) = tokio::join!(task, collect);
    result?;
    Ok(jobs)
}

const FLAKE: &str = r#"{
    outputs = _: let
        d = builtins.derivation { name = "cast-discovery"; system = "x86_64-linux";
            builder = "/bin/sh"; args = [ "-c" "exit 99" ];
            outputs = [ "out" "dev" ]; requiredSystemFeatures = [ "big-parallel" ]; };
    in {
        packages.x86_64-linux = { default = d; example = d; };
        checks.x86_64-linux.smoke = d;
        hydraJobs.other = d;
        nixosConfigurations.host = { config.system.build.toplevel = d; other = throw "not a build root"; };
        darwinConfigurations.mac = { system = d; other = throw "not a build root"; };
        formatter.x86_64-linux = d;
        devShells.x86_64-linux.default = d;
        apps = throw "applications must not be evaluated";
        arbitrary = throw "custom namespaces must not be traversed";
    };
}"#;

#[tokio::test]
#[ignore = "requires the Nix development shell; evaluates fixtures without building them"]
async fn automatic_discovery_preserves_aliases_named_outputs_and_execution_requirements()
-> Result<()> {
    let jobs = evaluate(FLAKE, RepoConfig::default()).await?;
    assert_eq!(
        jobs.iter()
            .map(|j| j.attr.as_str())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            "checks.x86_64-linux.smoke",
            "packages.x86_64-linux.default",
            "packages.x86_64-linux.example"
        ])
    );
    assert!(jobs.iter().all(|j| j.error.is_none()));
    assert!(jobs.iter().all(|j| j.drv_path == jobs[0].drv_path));
    assert!(jobs.iter().all(|j| j.outputs.len() == 2));
    assert!(
        jobs.iter()
            .all(|j| j.extra_value.required_system_features
                == BTreeSet::from(["big-parallel".into()]))
    );
    let jobs = evaluate(
        FLAKE,
        RepoConfig {
            attribute: Some("checks".into()),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].attr, "x86_64-linux.smoke");
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Nix development shell; evaluates fixtures without building them"]
async fn artifact_labels_do_not_override_derivation_execution_platform() -> Result<()> {
    let source = r#"{ outputs = _: {
        packages.aarch64-linux.arm_cross = builtins.derivation {
            name = "cast-arm-cross-labelled";
            system = "x86_64-linux";
            targetSystem = "aarch64-linux";
            builder = "/bin/sh";
            args = [ "-c" "exit 99" ];
        };
    }; }"#;
    let jobs = evaluate(source, RepoConfig::default()).await?;
    assert_eq!(jobs.len(), 1);
    assert!(jobs[0].error.is_none(), "{:?}", jobs[0]);
    assert_eq!(jobs[0].attr, "packages.aarch64-linux.arm_cross");
    assert_eq!(jobs[0].system.as_deref(), Some("x86_64-linux"));
    assert!(jobs[0].drv_path.is_some());
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Nix development shell; evaluates fixtures without building them"]
async fn recognized_extra_roots_only_select_build_outputs() -> Result<()> {
    let jobs = evaluate(
        FLAKE,
        RepoConfig {
            discovery: vec![
                DiscoveryRoot::HydraJobs,
                DiscoveryRoot::NixosConfigurations,
                DiscoveryRoot::DarwinConfigurations,
                DiscoveryRoot::Formatter,
                DiscoveryRoot::DevShells,
            ],
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(jobs.len(), 5);
    assert!(jobs.iter().all(|j| j.error.is_none()));
    assert!(
        jobs.iter()
            .all(|j| j.system.as_deref() == Some("x86_64-linux"))
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Nix development shell; evaluates fixtures without building them"]
async fn missing_roots_and_empty_flakes_are_not_evaluation_errors() -> Result<()> {
    for root in ["packages", "checks"] {
        let source = format!(
            r#"{{ outputs = _: {{ {root}.x86_64-linux.only = builtins.derivation {{
            name = "cast-single-root"; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" "exit 99" ];
        }}; }}; }}"#
        );
        let jobs = evaluate(&source, RepoConfig::default()).await?;
        assert_eq!(jobs.len(), 1);
        assert!(jobs[0].error.is_none(), "{:?}", jobs[0]);
    }
    assert!(
        evaluate("{ outputs = _: {}; }", RepoConfig::default())
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Nix development shell; rejects evaluation-time builds"]
async fn import_from_derivation_is_rejected_before_execution() -> Result<()> {
    let source = r#"{ outputs = _: let d = builtins.derivation {
        name = "cast-forbidden-ifd"; system = "x86_64-linux";
        builder = "/bin/sh"; args = [ "-c" "echo BUILDER_EXECUTED >&2; exit 99" ];
        preferLocalBuild = true;
    }; in { packages.x86_64-linux.forbidden = import d; }; }"#;
    let jobs = evaluate(source, RepoConfig::default()).await?;
    assert_eq!(jobs.len(), 1);
    let error = jobs[0].error.as_deref().unwrap();
    assert!(error.contains("allow-import-from-derivation"), "{error}");
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Nix development shell; verifies no controller build fallback"]
async fn prefer_local_and_dependency_derivations_cannot_execute_on_controller() -> Result<()> {
    use cast::server::core::build::{self, BuildSettings};
    use tokio::sync::watch;
    let root = tempfile::tempdir()?;
    let machines = root.path().join("machines");
    std::fs::write(&machines, "")?;
    let settings = BuildSettings {
        machines,
        out_link: None,
        timeout: Duration::from_secs(15),
        max_silent_time: Duration::from_secs(15),
        extra_substituters: vec![],
    };
    for nested in [false, true] {
        let name = root.path().file_name().unwrap().to_string_lossy();
        let expression = format!(
            r#"let
            d = builtins.derivation {{ name = "cast-no-controller-{name}";
                system = builtins.currentSystem; builder = "/bin/sh";
                args = [ "-c" "echo CAST_FORBIDDEN_EXECUTION >&2; echo built > $out" ];
                preferLocalBuild = true; allowSubstitutes = false; }};
            parent = builtins.derivation {{ name = "cast-no-controller-parent-{name}";
                system = builtins.currentSystem; builder = "/bin/sh";
                dependency = d; preferLocalBuild = true; allowSubstitutes = false;
                args = [ "-c" "echo CAST_FORBIDDEN_EXECUTION >&2; echo built > $out" ]; }};
            in {}"#,
            if nested { "parent" } else { "d" }
        );
        let output = Command::new("nix-instantiate")
            .args(["--expr", &expression])
            .output()
            .await?;
        ensure!(output.status.success(), "cannot instantiate policy fixture");
        let drv = String::from_utf8(output.stdout)?.trim().to_owned();
        let command = build::command(&drv, &settings, false)?;
        let (sender, mut receiver) = mpsc::channel(16);
        let (_cancel, cancelled) = watch::channel(false);
        let consume = async {
            let mut log = Vec::new();
            while let Some(bytes) = receiver.recv().await {
                log.extend(bytes);
            }
            String::from_utf8_lossy(&log).into_owned()
        };
        let (result, log) =
            tokio::join!(build::run(command, &settings, sender, cancelled), consume);
        let result = result?;
        assert!(
            !result.status.success(),
            "controller executed a forbidden derivation"
        );
        assert!(!log.contains("CAST_FORBIDDEN_EXECUTION"), "{log}");
        assert!(
            log.contains("cast-controller"),
            "missing explicit execution-platform rejection: {log}"
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Nix development shell; evaluates fixtures without building them"]
async fn unlocked_inputs_are_locked_outside_the_repository_and_then_evaluate() -> Result<()> {
    let dependency = tempfile::tempdir()?;
    std::fs::write(
        dependency.path().join("flake.nix"),
        FLAKE.replace("cast-discovery", "cast-locked-input"),
    )?;
    let root = tempfile::tempdir()?;
    std::fs::write(
        root.path().join("flake.nix"),
        format!(
            "{{ inputs.dependency.url = \"path:{}\"; outputs = {{ dependency, ... }}: {{ checks = dependency.checks; }}; }}",
            dependency.path().display()
        ),
    )?;
    git(root.path(), &["init", "-b", "main"]).await?;
    git(root.path(), &["add", "flake.nix"]).await?;
    git(root.path(), &["commit", "-m", "test:unlocked input"]).await?;
    let revision = git(root.path(), &["rev-parse", "HEAD"]).await?;
    let locks = tempfile::tempdir()?;
    let output = locks.path().join("generated.lock");
    let mut settings = EvalSettings {
        revision,
        workers: 1,
        max_memory_size: 128,
        sandbox: false,
        procfs: ProcfsMode::Private,
        timeout: Duration::from_secs(60),
        gc_roots: root.path().join("roots"),
        netrc_file: None,
        substituters: vec![],
        trusted_public_keys: vec![],
        lock_override: None,
    };
    std::fs::create_dir(&settings.gc_roots)?;
    let config = RepoConfig {
        attribute: Some("checks".into()),
        ..Default::default()
    };
    let mut command = eval::lock_command(root.path(), &config, &settings, None, &output)?;
    let result =
        cast::server::core::process::output(&mut command, settings.timeout, 1024 * 1024).await?;
    ensure!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let lock: serde_json::Value = serde_json::from_slice(&std::fs::read(&output)?)?;
    ensure!(lock["nodes"]["dependency"]["locked"].is_object(), "{lock}");
    ensure!(
        !root.path().join("flake.lock").exists(),
        "the repository was written to"
    );
    ensure!(
        git(root.path(), &["status", "--porcelain"])
            .await?
            .is_empty()
    );
    settings.lock_override = Some(output);
    let command = eval::command(root.path(), &config, &settings, None)?;
    let (tx, mut rx) = mpsc::channel(16);
    let task = eval::run(command, settings.timeout, tx, None);
    let collect = async {
        let mut jobs = Vec::new();
        while let Some(event) = rx.recv().await {
            if let EvalEvent::Job(job) = event {
                jobs.push(job);
            }
        }
        jobs
    };
    let (result, jobs) = tokio::join!(task, collect);
    result?;
    ensure!(
        jobs.iter().any(|job| job
            .drv_path
            .as_deref()
            .is_some_and(|drv| drv.contains("cast-locked-input"))),
        "{jobs:?}"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Nix development shell; evaluates fixtures without building them"]
async fn job_environments_evaluate_from_dev_shells_and_package_lists() -> Result<()> {
    let root = tempfile::tempdir()?;
    let nixpkgs = std::env::var("CAST_TEST_NIXPKGS")?;
    std::fs::write(
        root.path().join("flake.nix"),
        format!(
            "{{ inputs.nixpkgs.url = \"path:{nixpkgs}\"; outputs = {{ nixpkgs, ... }}: let pkgs = nixpkgs.legacyPackages.x86_64-linux; in {{ devShells.x86_64-linux.ci = pkgs.mkShell {{ packages = [ pkgs.hello ]; }}; }}; }}"
        ),
    )?;
    git(root.path(), &["init", "-b", "main"]).await?;
    git(root.path(), &["add", "flake.nix"]).await?;
    git(root.path(), &["commit", "-m", "test:job environments"]).await?;
    let revision = git(root.path(), &["rev-parse", "HEAD"]).await?;
    let locks = tempfile::tempdir()?;
    let mut settings = EvalSettings {
        revision,
        workers: 1,
        max_memory_size: 1024,
        sandbox: false,
        procfs: ProcfsMode::Private,
        timeout: Duration::from_secs(120),
        gc_roots: root.path().join("roots"),
        netrc_file: None,
        substituters: vec![],
        trusted_public_keys: vec![],
        lock_override: None,
    };
    std::fs::create_dir(&settings.gc_roots)?;
    let config = RepoConfig::default();
    let output = locks.path().join("run.lock");
    let mut lock = eval::lock_command(root.path(), &config, &settings, None, &output)?;
    let locked =
        cast::server::core::process::output(&mut lock, settings.timeout, 1024 * 1024).await?;
    ensure!(
        locked.status.success(),
        "{}",
        String::from_utf8_lossy(&locked.stderr)
    );
    settings.lock_override = Some(output);
    let job =
        |name: &str, shell: Option<&str>, packages: &[&str]| cast::server::core::jobs::JobSpec {
            name: name.into(),
            desc: None,
            run: "hello".into(),
            shell: shell.map(str::to_owned),
            auto_shell: false,
            packages: packages
                .iter()
                .map(|package| (*package).to_owned())
                .collect(),
            system: "x86_64-linux".into(),
            timeout_seconds: 60,
            needs: Vec::new(),
            when: Default::default(),
            optional: false,
            artifacts: Vec::new(),
            inputs: Vec::new(),
            cacheable: None,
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
        };
    let jobs = [
        job("shell", Some(".#ci"), &[]),
        job("listed", None, &["hello"]),
        job("base", None, &[]),
    ];
    let select = cast::server::core::envs::select(&jobs, None, &Default::default())?;
    let command = eval::env_command(root.path(), &config, &settings, None, &select, true)?;
    let (tx, mut rx) = mpsc::channel(16);
    let task = eval::run(command, settings.timeout, tx, None);
    let collect = async {
        let mut jobs = Vec::new();
        while let Some(event) = rx.recv().await {
            match event {
                EvalEvent::Job(job) => jobs.push(job),
                EvalEvent::Diagnostic(bytes) => eprint!("{}", String::from_utf8_lossy(&bytes)),
            }
        }
        jobs
    };
    let (result, evaluated) = tokio::join!(task, collect);
    result?;
    let mut names: Vec<_> = evaluated.iter().map(|job| job.attr.clone()).collect();
    names.sort();
    ensure!(names == ["base", "listed", "shell"], "{evaluated:?}");
    ensure!(
        evaluated.iter().all(|job| job.error.is_none()
            && job
                .drv_path
                .as_deref()
                .is_some_and(|drv| drv.contains("cast-env-"))),
        "{evaluated:?}"
    );
    let standalone = cast::server::core::envs::select(
        &[job("bare", None, &["hello"])],
        Some(&format!("path:{nixpkgs}")),
        &Default::default(),
    )?;
    let command = eval::env_command(root.path(), &config, &settings, None, &standalone, false)?;
    let (tx, mut rx) = mpsc::channel(16);
    let task = eval::run(command, settings.timeout, tx, None);
    let collect = async {
        let mut jobs = Vec::new();
        while let Some(event) = rx.recv().await {
            if let EvalEvent::Job(job) = event {
                jobs.push(job);
            }
        }
        jobs
    };
    let (result, bare) = tokio::join!(task, collect);
    result?;
    ensure!(bare.len() == 1 && bare[0].error.is_none(), "{bare:?}");
    Ok(())
}
