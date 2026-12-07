use std::{path::Path, process::Output, time::Duration};

use anyhow::Result;
use muros::server::{
    AppState,
    config::Config,
    database::{
        self,
        entities::{builder, repo, system_map},
    },
    import_state::{Counts, Snapshot},
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, Database, EntityTrait, IntoActiveModel,
    PaginatorTrait, QueryFilter, Set, Statement,
};
use serde_json::{Value, json};
use tokio::process::Command;

const HOST_KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

fn sources() -> (Value, Value) {
    (
        json!({
            "team/http": {"name":"team/http", "url":"https://git.example/team/http.git", "default_branch":"main", "poll_interval":60},
            "team/ssh": {"name":"team/ssh", "url":"git@git.example:relative/ssh.git", "default_branch":"release/v1", "poll_interval":300}
        }),
        json!({
            "machines": {
                "pinned": {"address":"[::1]:2222", "user":"nix-ssh", "jobs":4, "speed":2, "features":"kvm,big-parallel", "hostKey":HOST_KEY},
                "unpinned": {"address":"builder.example", "user":"nix-ssh", "jobs":2, "speed":1, "features":"", "enabled":true}
            },
            "systems": {"x86_64-linux":"pinned", "aarch64-linux":"unpinned", "riscv64-linux":""}
        }),
    )
}

fn write_sources(path: &Path, repos: &Value, builders: &Value) -> Result<()> {
    std::fs::create_dir_all(path)?;
    std::fs::write(path.join("repos.json"), serde_json::to_vec_pretty(repos)?)?;
    std::fs::write(
        path.join("builders.json"),
        serde_json::to_vec_pretty(builders)?,
    )?;
    Ok(())
}

async fn target(root: &Path) -> Result<Config> {
    let mut config = Config::default();
    config.state.path = root.join("state");
    config.database.url = format!("sqlite://{}?mode=rwc", root.join("target.db").display());
    config.build.ssh_key_runtime_dir = root.join("runtime-key");
    config.build.gc_roots = root.join("roots");
    if let Ok(base) = std::env::var("MUROS_TEST_IMPORT_POSTGRES") {
        let db = Database::connect(&base).await?;
        let schema = format!("import_test_{}", uuid::Uuid::new_v4().simple());
        db.execute(Statement::from_string(
            db.get_database_backend(),
            format!("CREATE SCHEMA {schema}"),
        ))
        .await?;
        db.close().await?;
        let mut url = url::Url::parse(&base)?;
        url.query_pairs_mut()
            .append_pair("options", &format!("-c search_path={schema}"));
        config.database.url = url.into();
    }
    Ok(config)
}

#[test]
fn exact_wrapper_schema_preserves_remotes_and_disables_unpinned_builders() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (repos, builders) = sources();
    write_sources(root.path(), &repos, &builders)?;
    let snapshot = serde_json::to_value(Snapshot::load(root.path())?)?;
    assert_eq!(
        snapshot["repositories"][1]["url"],
        "git@git.example:relative/ssh.git"
    );
    assert_eq!(snapshot["repositories"][1]["default_branch"], "release/v1");
    assert_eq!(snapshot["builders"][0]["systems"], json!(["x86_64-linux"]));
    assert_eq!(
        snapshot["builders"][0]["features"],
        json!(["big-parallel", "kvm"])
    );
    assert_eq!(snapshot["builders"][0]["enabled"], true);
    assert_eq!(snapshot["builders"][0]["host_key"], HOST_KEY);
    assert_eq!(snapshot["builders"][1]["enabled"], false);
    assert_eq!(snapshot["unassigned_systems"], json!(["riscv64-linux"]));
    assert!(
        snapshot["warnings"]
            .to_string()
            .contains("no pinned host key")
    );
    Ok(())
}

#[test]
fn malformed_and_ambiguous_snapshots_fail_before_any_import() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (repos, builders) = sources();
    for invalid in [
        json!({"team/http": {"name":"other/name", "url":"https://example.org/a/b", "default_branch":"main", "poll_interval":60}}),
        json!({"team/http": {"name":"team/http", "url":"https://user:TOP_SECRET@example.org/a/b", "default_branch":"main", "poll_interval":60}}),
        json!({"team/http": {"name":"team/http", "url":"file:///secret/repo", "default_branch":"main", "poll_interval":60}}),
        json!({"team/http": {"name":"team/http", "url":"ext::command", "default_branch":"main", "poll_interval":60}}),
        json!({"team/http": {"name":"team/http", "url":"https://example.org/a/b?token=TOP_SECRET", "default_branch":"main", "poll_interval":60}}),
        json!({"team/http": {"name":"team/http", "url":"https://example.org/a/b", "default_branch":"main", "poll_interval":"TOP_SECRET"}}),
        json!({"team/http": {"name":"team/http", "url":"https://example.org/a/b", "default_branch":"main", "poll_interval":0}}),
        json!({"team/http": {"name":"team/http", "url":"https://example.org/a/b", "default_branch":"main", "poll_interval":60, "extra":true}}),
    ] {
        write_sources(root.path(), &invalid, &builders)?;
        let error = Snapshot::load(root.path())
            .err()
            .expect("invalid repository accepted");
        assert!(!format!("{error:#}").contains("TOP_SECRET"), "{error:#}");
    }
    for invalid in [
        json!({"machines":{}, "systems":{"x86_64-linux":"missing"}}),
        json!({"machines":{}, "systems":{"bad system":""}}),
        json!({"machines":builders["machines"], "systems":{}, "unknown":true}),
        json!({"machines":{"bad": {"address":"host;echo", "user":"nix-ssh", "jobs":1, "speed":1, "features":""}}, "systems":{}}),
        json!({"machines":{"bad": {"address":"host", "user":"nix-ssh", "jobs":0, "speed":1, "features":""}}, "systems":{}}),
        json!({"machines":{"bad": {"address":"host", "user":"nix-ssh", "jobs":1, "speed":1, "features":"kvm, shell"}}, "systems":{}}),
        json!({"machines":{"bad": {"address":"host", "user":"nix-ssh", "jobs":1, "speed":1, "features":"", "enabled":false, "hostKey":"bad key"}}, "systems":{}}),
    ] {
        write_sources(root.path(), &repos, &invalid)?;
        assert!(Snapshot::load(root.path()).is_err(), "{invalid}");
    }
    write_sources(root.path(), &repos, &builders)?;
    let value = serde_json::to_string(&repos["team/http"])?;
    std::fs::write(
        root.path().join("repos.json"),
        format!(r#"{{"team/http":{value},"team/http":{value}}}"#),
    )?;
    assert!(Snapshot::load(root.path()).is_err());
    write_sources(root.path(), &repos, &builders)?;
    std::fs::write(
        root.path().join("builders.json"),
        r#"{"machines":{},"systems":{"x86_64-linux":"","x86_64-linux":"missing"}}"#,
    )?;
    assert!(Snapshot::load(root.path()).is_err());
    Ok(())
}

#[test]
fn inputs_are_bounded_regular_files_and_both_are_required() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (repos, builders) = sources();
    assert!(Snapshot::load(root.path()).is_err());
    write_sources(root.path(), &repos, &builders)?;
    std::fs::remove_file(root.path().join("builders.json"))?;
    assert!(Snapshot::load(root.path()).is_err());
    std::os::unix::fs::symlink(
        root.path().join("repos.json"),
        root.path().join("builders.json"),
    )?;
    assert!(Snapshot::load(root.path()).is_err());
    std::fs::remove_file(root.path().join("builders.json"))?;
    std::fs::create_dir(root.path().join("builders.json"))?;
    assert!(Snapshot::load(root.path()).is_err());
    std::fs::remove_dir(root.path().join("builders.json"))?;
    let oversized = std::fs::File::create(root.path().join("builders.json"))?;
    oversized.set_len(8 * 1024 * 1024 + 1)?;
    assert!(format!("{:#}", Snapshot::load(root.path()).err().unwrap()).contains("exceeds"));
    Ok(())
}

#[tokio::test]
async fn import_is_idempotent_persistent_and_reconciles_without_network() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (repos, builders) = sources();
    let source = root.path().join("source");
    write_sources(&source, &repos, &builders)?;
    let before = std::fs::read(source.join("repos.json"))?;
    let snapshot = Snapshot::load(&source)?;
    let mut config = target(root.path()).await?;
    let db = database::connect(&config.database.url).await?;
    let report = snapshot.apply(&db).await?;
    assert_eq!(
        report.inserted,
        Counts {
            repositories: 2,
            builders: 2,
            systems: 2
        }
    );
    assert_eq!(report.unchanged, Counts::default());
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("unpinned"))
    );
    let rows = repo::Entity::find().all(&db).await?;
    assert!(
        rows.iter()
            .all(|row| !row.enabled && row.credentials_ref.is_none())
    );
    assert!(
        rows.iter()
            .any(|row| row.url == "git@git.example:relative/ssh.git")
    );
    let mut enabled = rows[0].clone().into_active_model();
    enabled.enabled = Set(true);
    enabled.update(&db).await?;
    let previous = repo::Entity::find().all(&db).await?;
    db.close().await?;
    let db = database::connect(&config.database.url).await?;
    let report = snapshot.apply(&db).await?;
    assert_eq!(report.inserted, Counts::default());
    assert_eq!(
        report.unchanged,
        Counts {
            repositories: 2,
            builders: 2,
            systems: 2
        }
    );
    assert_eq!(repo::Entity::find().all(&db).await?, previous);
    assert_eq!(std::fs::read(source.join("repos.json"))?, before);
    db.close().await?;
    let key = root.path().join("fixture-key");
    std::fs::write(&key, "fixture-only-unused-private-key")?;
    config.build.ssh_key_file = Some(key);
    let state = AppState::new(config).await?;
    let machines = std::fs::read_to_string(state.config.state.path.join("machines"))?;
    assert!(machines.is_empty());
    assert_eq!(muros::server::builders::list(&state).await?.len(), 2);
    assert!(muros::server::workers::eligible(&state).await?.is_empty());
    assert_eq!(
        database::entities::run::Entity::find()
            .count(&state.db)
            .await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn late_conflicts_rollback_repositories_builders_and_systems_together() -> Result<()> {
    let root = tempfile::tempdir()?;
    let config = target(root.path()).await?;
    let db = database::connect(&config.database.url).await?;
    let (repos, builders) = sources();
    write_sources(root.path(), &repos, &builders)?;
    Snapshot::load(root.path())?.apply(&db).await?;
    let original_repos = repo::Entity::find().all(&db).await?;
    let original_builders = builder::Entity::find().all(&db).await?;
    let original_systems = system_map::Entity::find().all(&db).await?;
    for kind in ["repo", "builder", "system", "unassigned"] {
        let mut changed_repos = repos.clone();
        changed_repos["aaa/new"] = json!({"name":"aaa/new","url":"https://example.org/new","default_branch":"main","poll_interval":60});
        let mut changed_builders = builders.clone();
        changed_builders["machines"]["aaa-new"] = builders["machines"]["unpinned"].clone();
        changed_builders["systems"]["new-system"] = json!("aaa-new");
        match kind {
            "repo" => changed_repos["team/ssh"]["poll_interval"] = json!(999),
            "builder" => changed_builders["machines"]["unpinned"]["address"] = json!("different"),
            "system" => changed_builders["systems"]["x86_64-linux"] = json!("unpinned"),
            "unassigned" => changed_builders["systems"]["x86_64-linux"] = json!(""),
            _ => unreachable!(),
        }
        write_sources(root.path(), &changed_repos, &changed_builders)?;
        assert!(
            Snapshot::load(root.path())?.apply(&db).await.is_err(),
            "{kind}"
        );
        assert_eq!(repo::Entity::find().all(&db).await?, original_repos);
        assert_eq!(builder::Entity::find().all(&db).await?, original_builders);
        assert_eq!(system_map::Entity::find().all(&db).await?, original_systems);
    }
    Ok(())
}

#[tokio::test]
async fn concurrent_imports_never_duplicate_or_partially_apply() -> Result<()> {
    let root = tempfile::tempdir()?;
    let config = target(root.path()).await?;
    let db = database::connect(&config.database.url).await?;
    let (repos, builders) = sources();
    write_sources(root.path(), &repos, &builders)?;
    let snapshot = std::sync::Arc::new(Snapshot::load(root.path())?);
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let db = db.clone();
        let snapshot = snapshot.clone();
        tasks.spawn(async move { snapshot.apply(&db).await });
    }
    let mut succeeded = 0;
    while let Some(result) = tasks.join_next().await {
        if result?.is_ok() {
            succeeded += 1;
        }
    }
    assert!(succeeded > 0);
    assert_eq!(repo::Entity::find().count(&db).await?, 2);
    assert_eq!(builder::Entity::find().count(&db).await?, 2);
    assert_eq!(system_map::Entity::find().count(&db).await?, 2);
    assert_eq!(snapshot.apply(&db).await?.inserted, Counts::default());
    Ok(())
}

async fn admin(args: &[&str]) -> Result<Output> {
    Ok(tokio::time::timeout(
        Duration::from_secs(20),
        Command::new(env!("CARGO_BIN_EXE_muros"))
            .arg("admin")
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await??)
}

#[tokio::test]
async fn executable_dry_run_has_no_target_side_effects_and_apply_reports_conflicts() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = root.path().join("source");
    let (repos, builders) = sources();
    write_sources(&source, &repos, &builders)?;
    let source_arg = source.to_str().unwrap();
    let dry = admin(&[
        "-f",
        "/no-such-config",
        "import-state",
        source_arg,
        "--dry-run",
    ])
    .await?;
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&dry.stdout)?["builders"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(!root.path().join("target.db").exists());
    let config = target(root.path()).await?;
    let config_path = root.path().join("admin.toml");
    std::fs::write(
        &config_path,
        format!(
            "[state]\npath = {:?}\n[database]\nurl = {:?}\n",
            config.state.path.to_str().unwrap(),
            config.database.url
        ),
    )?;
    let args = [
        "-f",
        config_path.to_str().unwrap(),
        "import-state",
        source_arg,
    ];
    let applied = admin(&args).await?;
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&applied.stdout)?["inserted"]["repositories"],
        2
    );
    let repeated = admin(&args).await?;
    assert!(repeated.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&repeated.stdout)?["unchanged"]["builders"],
        2
    );
    let mut conflicting = repos;
    conflicting["team/http"]["poll_interval"] = json!(777);
    write_sources(&source, &conflicting, &builders)?;
    let failed = admin(&args).await?;
    assert_eq!(failed.status.code(), Some(2));
    assert!(failed.stdout.is_empty());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("conflicts"));
    let db = database::connect(&config.database.url).await?;
    assert_eq!(
        repo::Entity::find()
            .filter(repo::Column::Name.eq("http"))
            .one(&db)
            .await?
            .unwrap()
            .poll_interval,
        60
    );
    Ok(())
}
