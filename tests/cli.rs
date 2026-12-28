use std::{
    collections::BTreeMap,
    process::{Output, Stdio},
    sync::Arc,
    time::Duration,
};

use anyhow::Result;
use cast::server::token::{Access, Permissions};
use cast::server::{
    AppState, api,
    config::Config,
    database::{
        self,
        entities::{job, job_runtime, log, repo, run, token},
    },
    logs::LiveLog,
};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set, sea_query::Expr};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{Child, Command},
};

struct Fixture {
    root: tempfile::TempDir,
    state: AppState,
    address: String,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    async fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = format!("http://{}", listener.local_addr()?);
        let mut config = Config::default();
        config.state.path = root.path().into();
        config.build.gc_roots = root.path().join("roots");
        config.build.ssh_key_runtime_dir = root.path().join("ssh");
        config.database.url = format!(
            "sqlite://{}?mode=rwc",
            root.path().join("state.db").display()
        );
        config.api_endpoint = address.parse()?;
        config.allowed_hosts = vec!["127.0.0.1".into()];
        let secret = root.path().join("secret");
        std::fs::write(&secret, [42; 32])?;
        config.token.hs256_secret_file = Some(secret);
        let state = AppState::new(config).await?;
        let app = api::router(state.clone());
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let fixture = Self {
            root,
            state,
            address,
            server,
        };
        let token = fixture
            .token(Permissions {
                admin: true,
                ..Default::default()
            })
            .await?;
        fixture
            .ok(&["login", "fixture", &fixture.address, &token])
            .await?;
        Ok(fixture)
    }

    async fn token(&self, permissions: Permissions) -> Result<String> {
        let (encoded, claims) = self.state.token_key.as_ref().unwrap().issue(
            "cli-test".into(),
            Duration::from_secs(3600),
            Access {
                repos: BTreeMap::from([("*/*".into(), permissions)]),
                exec: false,
            },
        )?;
        token::ActiveModel {
            id: Set(claims.jti),
            name: Set("fixture".into()),
            subject: Set("cli-test".into()),
            scopes: Set(serde_json::to_value(claims.access)?),
            expiry: Set(claims.exp as i64),
            issued_by: Set("fixture".into()),
            revoked: Set(false),
            parent_jti: Set(None),
            admin: Set(Some(claims.admin)),
        }
        .insert(&self.state.db)
        .await?;
        Ok(encoded)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cast"));
        command
            .args(args)
            .env("CAST_CONFIG", self.root.path().join("client.toml"))
            .env("XDG_CONFIG_HOME", self.root.path().join("xdg-config"))
            .env("XDG_STATE_HOME", self.root.path().join("xdg-state"))
            .env("XDG_RUNTIME_DIR", self.root.path().join("xdg-runtime"))
            .current_dir(self.root.path())
            .stdin(Stdio::null())
            .kill_on_drop(true);
        command
    }

    async fn output(&self, args: &[&str], code: i32) -> Result<Output> {
        let output =
            tokio::time::timeout(Duration::from_secs(15), self.command(args).output()).await??;
        assert_eq!(
            output.status.code(),
            Some(code),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output)
    }

    async fn ok(&self, args: &[&str]) -> Result<Vec<u8>> {
        Ok(self.output(args, 0).await?.stdout)
    }

    async fn json(&self, args: &[&str]) -> Result<Value> {
        let mut with_json = vec!["--json"];
        with_json.extend_from_slice(args);
        Ok(serde_json::from_slice(&self.ok(&with_json).await?)?)
    }

    async fn seed(&self, id: &str, status: &str, branch: &str) -> Result<Arc<LiveLog>> {
        let repository = match database::find_repo(&self.state.db, "alias", "project").await? {
            Some(repo) => repo,
            None => database::add_repo(&self.state.db, serde_json::from_value(json!({"url":"https://example.org/team/project.git","owner":"alias","name":"project"}))?, "fixture").await?,
        };
        let now = database::now();
        let path = self.root.path().join("logs").join(id);
        let live = self.state.logs.create(id, path.clone(), 1024).await?;
        live.append(b"before\n".to_vec()).await?;
        log::ActiveModel {
            id: Set(id.into()),
            path: Set(path.display().to_string()),
            size: Set(0),
            truncated: Set(false),
        }
        .insert(&self.state.db)
        .await?;
        run::ActiveModel {
            id: Set(id.into()),
            repo_id: Set(repository.id),
            branch: Set(branch.into()),
            commit: Set(format!(
                "{:040x}",
                id.bytes().fold(0_u64, |hash, byte| hash
                    .wrapping_mul(31)
                    .wrapping_add(byte as u64))
            )),
            tree_hash: Set(None),
            status: Set(status.into()),
            priority: Set(0),
            created_at: Set(now),
            started_at: Set(Some(now)),
            finished_at: Set(None),
            eval_log_id: Set(Some(id.into())),
            config: Set(json!({})),
            error: Set(None),
            ..Default::default()
        }
        .insert(&self.state.db)
        .await?;
        job::ActiveModel {
            id: Set(id.into()),
            run_id: Set(id.into()),
            attr: Set("checks.x86_64-linux.test".into()),
            system: Set("x86_64-linux".into()),
            drv_path: Set("/nix/store/00000000000000000000000000000000-test.drv".into()),
            outputs: Set(json!({})),
            cache_status: Set("notBuilt".into()),
            status: Set("queued".into()),
            builder: Set(None),
            started_at: Set(None),
            finished_at: Set(None),
            log_id: Set(Some(id.into())),
            error: Set(None),
            attempts: Set(0),
        }
        .insert(&self.state.db)
        .await?;
        job_runtime::ActiveModel {
            id: Set(id.into()),
            ordinal: Set(0),
            cancel_requested: Set(false),
        }
        .insert(&self.state.db)
        .await?;
        Ok(live)
    }

    async fn status(&self, id: &str, status: &str) -> Result<()> {
        run::Entity::update_many()
            .col_expr(run::Column::Status, Expr::value(status))
            .filter(run::Column::Id.eq(id))
            .exec(&self.state.db)
            .await?;
        Ok(())
    }

    fn spawn(&self, args: &[&str]) -> Result<Child> {
        Ok(self
            .command(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?)
    }
}

#[tokio::test]
async fn attempt_history_observations_pagination_and_recovery_use_the_real_cli() -> Result<()> {
    use cast::server::core::build::observation::{Kind, Observation};
    use cast::server::{
        attempts,
        database::entities::{build_attempt, build_observation},
    };
    let f = Fixture::new().await?;
    let _live = f.seed("provenance", "building", "main").await?;
    let id = attempts::begin(&f.state, "provenance", "provenance", 1, false).await?;
    attempts::prepared(&f.state, &id, attempts::evidence(&[], None)?).await?;
    let endpoint = "ssh-ng://nix-ssh@fixture";
    let allowed = std::collections::BTreeSet::from([endpoint.to_owned()]);
    let event = |kind, endpoint: &str| Observation {
        activity: 20,
        parent: 9,
        derivation: "/nix/store/00000000000000000000000000000000-test.drv".into(),
        kind,
        endpoint: Some(endpoint.into()),
        dispatch_activity: Some(10),
    };
    attempts::observe(&f.state, &id, 1, event(Kind::Dispatch, endpoint), &allowed).await?;
    attempts::observe(&f.state, &id, 2, event(Kind::Execution, endpoint), &allowed).await?;
    assert!(
        attempts::observe(
            &f.state,
            &id,
            3,
            event(
                Kind::Execution,
                "ssh-ng://user:secret@forbidden?token=hidden"
            ),
            &allowed
        )
        .await
        .is_err()
    );
    let first = f
        .json(&["run", "job", "observations", &id, "--limit", "2"])
        .await?;
    assert_eq!(first["next_after"], 2);
    assert_eq!(first["records"][1]["kind"], "execution");
    assert_eq!(first["records"][1]["endpoint"], endpoint);
    let last = f
        .json(&["run", "job", "observations", &id, "--after", "2"])
        .await?;
    assert_eq!(last["records"].as_array().unwrap().len(), 1);
    assert_eq!(last["records"][0]["authorized"], false);
    assert!(!last.to_string().contains("secret") && !last.to_string().contains("hidden"));
    attempts::finish(&f.state, &id, &Err(anyhow::anyhow!("build cancelled"))).await?;
    let second = attempts::begin(&f.state, "provenance", "provenance", 2, true).await?;
    attempts::recover(&f.state).await?;
    let rows = f.json(&["run", "job", "attempts", "provenance"]).await?;
    assert_eq!(rows.as_array().unwrap().len(), 2);
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == second
                && row["status"] == "interrupted"
                && row["observations_complete"] == false)
    );
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == id && row["status"] == "cancelled")
    );
    f.output(&["run", "job", "observations", &id, "--limit", "1001"], 2)
        .await?;
    f.output(&["run", "job", "observations", "missing"], 5)
        .await?;
    job::Entity::delete_by_id("provenance")
        .exec(&f.state.db)
        .await?;
    assert!(
        build_attempt::Entity::find()
            .all(&f.state.db)
            .await?
            .is_empty()
    );
    assert!(
        build_observation::Entity::find()
            .all(&f.state.db)
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn configuration_repository_and_builder_commands_use_real_api_permissions() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new().await?;
    assert_eq!(
        std::fs::metadata(f.root.path().join("client.toml"))?
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    // Zero secrets written in client.toml or under XDG_CONFIG_HOME; tokens stored in XDG_STATE_HOME.
    let client_toml = std::fs::read_to_string(f.root.path().join("client.toml"))?;
    assert!(!client_toml.contains("token ="));
    assert!(!f.root.path().join("xdg-config").exists());
    let state_tokens = f.root.path().join("xdg-state/oath/tokens.toml");
    assert!(state_tokens.exists());
    assert_eq!(
        std::fs::metadata(&state_tokens)?.permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(f.json(&["system", "health"]).await?["status"], "ok");
    f.ok(&[
        "repo",
        "add",
        "https://example.org/team/test.git",
        "--branch",
        "topic/test",
        "--interval",
        "30s",
    ])
    .await?;
    assert_eq!(f.json(&["repo", "ls"]).await?[0]["poll_interval"], 30);
    assert_eq!(
        f.json(&["repo", "disable", "team/test"]).await?["enabled"],
        false
    );
    assert_eq!(
        f.json(&["repo", "enable", "team/test"]).await?["enabled"],
        true
    );
    assert_eq!(
        f.json(&["repo", "settings", "team/test"]).await?["default_branch"],
        "topic/test"
    );
    let updated = f
        .json(&[
            "repo",
            "settings",
            "team/test",
            "--set",
            r#"{"flake_dir":"nix","trigger":{"mode":"manual"}}"#,
        ])
        .await?;
    assert_eq!(updated["config"]["flake_dir"], "nix");
    assert_eq!(updated["config"]["trigger"]["mode"], "manual");
    let mut stdin_child = f
        .command(&["--json", "repo", "settings", "team/test", "--set", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    {
        use tokio::io::AsyncWriteExt;
        let mut stdin = stdin_child.stdin.take().unwrap();
        stdin.write_all(br#"{"flake_dir":"."}"#).await?;
    }
    let stdin_out = stdin_child.wait_with_output().await?;
    assert!(
        stdin_out.status.success(),
        "{}",
        String::from_utf8_lossy(&stdin_out.stderr)
    );
    let from_stdin: Value = serde_json::from_slice(&stdin_out.stdout)?;
    assert_eq!(from_stdin["config"]["flake_dir"], ".");
    f.ok(&[
        "builder",
        "add",
        "remote",
        "--address",
        "[::1]:2222",
        "--jobs",
        "7",
        "--systems",
        "x86_64-linux,aarch64-linux",
        "--features",
        "kvm,big-parallel",
    ])
    .await?;
    let builder = &f.json(&["builder", "ls"]).await?[0];
    assert_eq!(builder["jobs"], 7);
    assert_eq!(builder["enabled"], false);
    assert_eq!(builder["systems"].as_array().unwrap().len(), 2);
    f.ok(&["builder", "add", "spare", "--address", "spare.invalid"])
        .await?;
    f.ok(&[
        "builder",
        "system",
        "set",
        "x86_64-linux",
        "spare",
        "remote",
        "--overflow",
        "remote",
    ])
    .await?;
    let systems = f.json(&["builder", "system", "ls"]).await?;
    assert_eq!(systems[1]["builder_name"], "spare");
    assert_eq!(
        systems[1]["builders"][1],
        json!({"name":"remote","overflow":true})
    );
    f.ok(&["builder", "system", "rm", "x86_64-linux", "spare"])
        .await?;
    let systems = f.json(&["builder", "system", "ls"]).await?;
    assert_eq!(systems[1]["builder_name"], "remote");
    f.ok(&["builder", "rm", "spare"]).await?;
    assert_eq!(
        f.json(&["builder", "capabilities", "remote"]).await?,
        json!([])
    );
    f.output(
        &[
            "builder",
            "probe",
            "run",
            "remote",
            "--system",
            "x86_64-linux",
            "--no-wait",
        ],
        2,
    )
    .await?;
    f.output(
        &[
            "builder",
            "probe",
            "cancel",
            "remote",
            "--system",
            "x86_64-linux",
        ],
        5,
    )
    .await?;
    assert_eq!(
        f.json(&["builder", "system", "ls"])
            .await?
            .as_array()
            .unwrap()
            .len(),
        2
    );
    f.ok(&["builder", "system", "set", "riscv64-linux", "remote"])
        .await?;
    f.output(&["builder", "system", "set", "riscv64-linux", "missing"], 5)
        .await?;
    let check = f
        .output(&["--json", "builder", "check", "remote"], 1)
        .await?;
    assert_eq!(
        serde_json::from_slice::<Value>(&check.stdout)?["reachable"],
        false
    );
    let inspection = f
        .output(&["--json", "builder", "inspect", "remote"], 1)
        .await?;
    let inspection: Value = serde_json::from_slice(&inspection.stdout)?;
    assert_eq!(inspection["inspection_status"], "unavailable");
    assert!(inspection["error"].as_str().unwrap().contains("SSH key"));
    assert_eq!(
        f.json(&["builder", "capabilities", "remote"]).await?,
        json!([])
    );
    f.output(&["builder", "inspect", "missing"], 5).await?;
    f.output(
        &[
            "builder",
            "add",
            "bad",
            "--address",
            "localhost",
            "--enabled",
        ],
        1,
    )
    .await?;
    f.output(
        &[
            "builder",
            "add",
            "bad",
            "--address",
            "localhost",
            "--jobs",
            "0",
        ],
        1,
    )
    .await?;
    let read = f
        .token(Permissions {
            read: true,
            ..Default::default()
        })
        .await?;
    f.ok(&[
        "auth",
        "login",
        "reader",
        &f.address,
        &read,
        "--set-default",
    ])
    .await?;
    f.output(&["builder", "capabilities", "remote"], 4).await?;
    f.output(&["builder", "inspect", "remote"], 4).await?;
    f.output(&["builder", "rm", "remote"], 4).await?;
    f.output(&["repo", "rm", "team/test"], 4).await?;
    f.ok(&["repo", "ls", "--server", "fixture"]).await?;
    f.ok(&["auth", "profile", "use", "fixture"]).await?;
    f.ok(&["builder", "rm", "remote"]).await?;
    assert_eq!(f.json(&["builder", "system", "ls"]).await?, json!([]));
    f.ok(&["repo", "rm", "team/test"]).await?;
    assert_eq!(f.json(&["repo", "ls"]).await?, json!([]));
    Ok(())
}

#[tokio::test]
async fn run_listing_matches_origin_and_encodes_branch_queries() -> Result<()> {
    let f = Fixture::new().await?;
    let _first = f.seed("first", "failed", "main").await?;
    let _second = f.seed("second", "succeeded", "topic/a&branch=main").await?;
    assert_eq!(f.json(&["run", "list"]).await?.as_array().unwrap().len(), 2);
    let filtered = f
        .json(&[
            "run",
            "list",
            "alias/project",
            "--branch",
            "topic/a&branch=main",
        ])
        .await?;
    assert_eq!(filtered.as_array().unwrap().len(), 1);
    assert_eq!(filtered[0]["id"], "second");
    for args in [
        vec!["init", "-q"],
        vec![
            "remote",
            "add",
            "origin",
            "git@example.org:team/project.git",
        ],
    ] {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(f.root.path())
                .status()
                .await?
                .success()
        );
    }
    assert_eq!(f.json(&["run", "ls"]).await?.as_array().unwrap().len(), 2);
    let show = f.json(&["run", "show", "first"]).await?;
    assert_eq!(f.json(&["run", "manifests", "first"]).await?, json!([]));
    f.output(&["run", "manifests", "../repos"], 1).await?;
    assert_eq!(show["jobs"][0]["attr"], "checks.x86_64-linux.test");
    assert_eq!(show["jobs"][0]["cache_status"], "notBuilt");
    assert!(show["jobs"][0].get("started_at").is_some());
    assert!(
        Command::new("git")
            .args([
                "remote",
                "set-url",
                "origin",
                "https://other.org/team/project"
            ])
            .current_dir(f.root.path())
            .status()
            .await?
            .success()
    );
    f.output(&["run", "ls"], 1).await?;
    f.ok(&["run", "ls", "--all"]).await?;
    f.ok(&["run", "ls", "alias/project"]).await?;
    f.output(&["run", "ls", "alias/project", "--all"], 2)
        .await?;
    f.output(&["run", "show", "../repos"], 1).await?;
    f.output(&["run", "watch", "first", "--interval", "0s"], 2)
        .await?;
    let origin = tempfile::tempdir()?;
    let remote = format!(
        "../{}",
        origin.path().file_name().unwrap().to_str().unwrap()
    );
    let url = url::Url::from_directory_path(origin.path()).unwrap();
    database::add_repo(
        &f.state.db,
        serde_json::from_value(json!({"url":url.as_str(),"owner":"alias","name":"local"}))?,
        "fixture",
    )
    .await?;
    assert!(
        Command::new("git")
            .args(["remote", "set-url", "origin", &remote])
            .current_dir(f.root.path())
            .status()
            .await?
            .success()
    );
    let nested = f.root.path().join("nested");
    std::fs::create_dir(&nested)?;
    let output = f
        .command(&["--json", "run", "ls"])
        .current_dir(nested)
        .output()
        .await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(serde_json::from_slice::<Value>(&output.stdout)?, json!([]));
    Ok(())
}

#[tokio::test]
async fn watch_reports_terminal_exit_codes_and_interrupt_does_not_cancel() -> Result<()> {
    let f = Fixture::new().await?;
    let _live = f.seed("watch", "building", "main").await?;
    for (status, code) in [("succeeded", 0), ("failed", 1), ("cancelled", 3)] {
        f.status("watch", "building").await?;
        let mut child = f.spawn(&["--json", "run", "watch", "watch", "--interval", "100ms"])?;
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut bytes = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(10),
            stdout.read_until(b'\n', &mut bytes),
        )
        .await??;
        assert!(child.try_wait()?.is_none());
        f.status("watch", status).await?;
        tokio::time::timeout(Duration::from_secs(10), stdout.read_to_end(&mut bytes)).await??;
        assert_eq!(child.wait().await?.code(), Some(code));
        let updates = serde_json::Deserializer::from_slice(&bytes)
            .into_iter::<Value>()
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(updates.first().unwrap()["run"]["status"], "building");
        assert_eq!(updates.last().unwrap()["run"]["status"], status);
    }
    f.status("watch", "evaluating").await?;
    let mut child = f.spawn(&["run", "watch", "watch"])?;
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    tokio::time::timeout(
        Duration::from_secs(10),
        stdout.read_until(b'\n', &mut Vec::new()),
    )
    .await??;
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(child.id().unwrap() as i32),
        nix::sys::signal::Signal::SIGINT,
    )?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await??
            .code(),
        Some(130)
    );
    assert_eq!(
        run::Entity::find_by_id("watch")
            .one(&f.state.db)
            .await?
            .unwrap()
            .status,
        "evaluating"
    );
    f.ok(&["run", "cancel", "watch"]).await?;
    assert_eq!(
        run::Entity::find_by_id("watch")
            .one(&f.state.db)
            .await?
            .unwrap()
            .status,
        "cancelled"
    );
    assert_eq!(
        f.json(&["run", "restart", "watch"]).await?["status"],
        "queued"
    );
    f.output(&["run", "restart", "watch"], 6).await?;
    f.output(&["run", "watch", "missing"], 5).await?;
    Ok(())
}

#[tokio::test]
async fn logs_stream_raw_bytes_until_done_and_replay_retained_logs() -> Result<()> {
    let f = Fixture::new().await?;
    let live = f.seed("stream", "building", "main").await?;
    assert_eq!(f.ok(&["run", "job", "log", "stream"]).await?, b"before\n");
    let mut child = f.spawn(&["run", "job", "log", "stream", "--follow"])?;
    let mut stdout = child.stdout.take().unwrap();
    let mut prefix = [0; 7];
    tokio::time::timeout(Duration::from_secs(10), stdout.read_exact(&mut prefix)).await??;
    assert_eq!(&prefix, b"before\n");
    assert!(child.try_wait()?.is_none());
    live.append(vec![0xe2, 0x82]).await?;
    live.append(vec![0xac, 0, 0xff, b'\n']).await?;
    cast::server::logs::finish(&f.state, "stream", &live).await?;
    let mut suffix = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stdout.read_to_end(&mut suffix)).await??;
    assert_eq!(suffix, b"\xe2\x82\xac\0\xff\n");
    assert_eq!(child.wait().await?.code(), Some(0));
    let expected = [prefix.as_slice(), suffix.as_slice()].concat();
    assert_eq!(
        f.ok(&["run", "job", "log", "stream", "--follow"]).await?,
        expected
    );
    assert_eq!(
        f.ok(&["run", "job", "log", "stream", "--eval"]).await?,
        expected
    );
    let truncated = f.seed("truncated", "failed", "main").await?;
    truncated.append(vec![b'x'; 4096]).await?;
    cast::server::logs::finish(&f.state, "truncated", &truncated).await?;
    let stored = f.ok(&["run", "job", "log", "truncated"]).await?;
    assert!(stored.len() < 1200);
    assert_eq!(
        f.ok(&["run", "job", "log", "truncated", "--follow"])
            .await?,
        stored
    );
    f.output(&["run", "job", "log", "missing"], 5).await?;
    Ok(())
}

#[tokio::test]
async fn redirects_broken_streams_unknown_states_and_invalid_config_fail_closed() -> Result<()> {
    use axum::{
        Router,
        body::Body,
        response::{IntoResponse, Redirect},
        routing::get,
    };
    let f = Fixture::new().await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let app = Router::new()
        .route(
            "/api/v1/health",
            get(|| async { Redirect::temporary("/leaked") }),
        )
        .route(
            "/leaked",
            get(|| async {
                panic!("redirect followed");
                #[allow(unreachable_code)]
                "bad"
            }),
        )
        .route(
            "/api/v1/jobs/broken/log/stream",
            get(|| async {
                (
                    [("content-type", "text/event-stream")],
                    Body::from("event: reset\ndata: {\"offset\":0,\"truncated\":false}\n\n"),
                )
                    .into_response()
            }),
        );
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    f.ok(&[
        "auth",
        "login",
        "bad",
        &url,
        "fixture-token",
        "--set-default",
    ])
    .await?;
    f.output(&["system", "health"], 1).await?;
    let output = f
        .output(&["run", "job", "log", "broken", "--follow"], 1)
        .await?;
    assert!(String::from_utf8_lossy(&output.stderr).contains("before completion"));
    server.abort();
    f.ok(&["auth", "profile", "use", "fixture"]).await?;
    let _live = f.seed("unknown", "unexpected", "main").await?;
    f.output(&["run", "watch", "unknown"], 1).await?;
    f.output(
        &["auth", "login", "bad", "https://user:secret@example.org"],
        1,
    )
    .await?;
    f.output(
        &["auth", "login", "bad", "https://example.org", "bad\ntoken"],
        1,
    )
    .await?;
    f.output(&["auth", "profile", "use", "missing"], 1).await?;
    std::fs::write(
        f.root.path().join("client.toml"),
        "default_server = 'bad'\n[servers.bad]\nurl = 'ftp://example.org/'",
    )?;
    f.output(&["system", "health"], 1).await?;
    assert!(repo::Entity::find().all(&f.state.db).await?.len() == 1);
    Ok(())
}

#[tokio::test]
async fn job_artifacts_list_and_download_to_a_file_or_stdout() -> Result<()> {
    use cast::server::database::entities::job;
    use sea_orm::{ActiveModelTrait, IntoActiveModel};
    let f = Fixture::new().await?;
    let _live = f.seed("packaged", "succeeded", "main").await?;
    let mut row = job::Entity::find_by_id("packaged")
        .one(&f.state.db)
        .await?
        .unwrap()
        .into_active_model();
    row.attr = sea_orm::Set("@job::package".into());
    row.update(&f.state.db).await?;
    let archive = cast::server::ci::artifact_file(&f.state, "packaged", "package", "dist");
    std::fs::create_dir_all(archive.parent().unwrap())?;
    std::fs::write(&archive, b"\0archive-bytes\xff")?;
    std::fs::write(
        archive.parent().unwrap().join("index.json"),
        r#"[{"name":"dist","size":16}]"#,
    )?;
    let listed = f
        .json(&["run", "job", "artifact", "ls", "packaged"])
        .await?;
    assert_eq!(
        listed,
        serde_json::json!([{"name": "dist", "size": 16, "files": 0}])
    );
    assert_eq!(
        f.ok(&["run", "job", "artifact", "get", "packaged", "dist"])
            .await?,
        b"\0archive-bytes\xff"
    );
    let target = tempfile::tempdir()?;
    let path = target.path().join("out.tar");
    f.ok(&[
        "run",
        "job",
        "artifact",
        "get",
        "packaged",
        "dist",
        "--output",
        path.to_str().unwrap(),
    ])
    .await?;
    assert_eq!(std::fs::read(&path)?, b"\0archive-bytes\xff");
    f.output(&["run", "job", "artifact", "get", "packaged", "other"], 5)
        .await?;
    f.output(&["run", "job", "artifact", "ls", "missing"], 5)
        .await?;
    Ok(())
}

#[tokio::test]
async fn unified_cli_whoami_ssh_key_ssh_login_env_override_and_admin_token() -> Result<()> {
    let f = Fixture::new().await?;

    // whoami works with stored token (both hidden shortcut and `auth whoami`)
    let who = f.json(&["whoami"]).await?;
    assert_eq!(who["sub"], "cli-test");
    assert_eq!(who["admin"], true);
    assert_eq!(who["service"], "cast");
    assert!(who["jti"].as_str().is_some());
    assert!(who["exp"].as_u64().is_some());
    assert!(who["groups"].is_array());
    let auth_who = f.json(&["auth", "whoami"]).await?;
    assert_eq!(auth_who["sub"], "cli-test");

    // Human table/KV output by default (non-JSON)
    let human_who = String::from_utf8(f.ok(&["auth", "whoami"]).await?)?;
    assert!(human_who.contains("Subject:") && human_who.contains("cli-test"));

    // Generate Ed25519 SSH key, register via CLI, list, login --ssh, and revoke
    let key_path = f.root.path().join("cli_ed25519");
    let pub_path = f.root.path().join("cli_ed25519.pub");
    assert!(
        Command::new("ssh-keygen")
            .args(["-t", "ed25519", "-N", "", "-f"])
            .arg(&key_path)
            .status()
            .await?
            .success()
    );
    let added = f
        .json(&[
            "auth",
            "ssh-key",
            "add",
            "dev",
            pub_path.to_str().unwrap(),
            "--repo",
            "team/*:read,trigger",
        ])
        .await?;
    let key_id = added["id"].as_str().unwrap().to_owned();
    assert!(added["parent_jti"].as_str().is_some());
    assert!(added["expires_at"].as_i64().is_some());
    let listed = f.json(&["auth", "ssh-key", "ls"]).await?;
    assert_eq!(listed["ssh_keys"].as_array().unwrap().len(), 1);
    assert_eq!(listed["ssh_keys"][0]["id"], key_id);

    f.ok(&[
        "auth",
        "login",
        "ssh-profile",
        &f.address,
        "--ssh",
        "--identity",
        key_path.to_str().unwrap(),
        "--set-default",
    ])
    .await?;
    let ssh_who = f.json(&["whoami"]).await?;
    assert_eq!(ssh_who["sub"], "cli-test");
    assert_eq!(ssh_who["auth_method"], "jwt");

    // CAST_URL + CAST_TOKEN one-shot override without using config file
    let one_shot_token = f
        .token(Permissions {
            read: true,
            ..Default::default()
        })
        .await?;
    let out = f
        .command(&["--json", "whoami"])
        .env("CAST_CONFIG", f.root.path().join("nonexistent.toml"))
        .env("CAST_URL", &f.address)
        .env("CAST_TOKEN", &one_shot_token)
        .output()
        .await?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let one_shot_who: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(one_shot_who["sub"], "cli-test");

    // token_file in client config
    let tok_file = f.root.path().join("my.token");
    std::fs::write(&tok_file, format!("{one_shot_token}\n"))?;
    let tf_cfg = f.root.path().join("token_file.toml");
    std::fs::write(
        &tf_cfg,
        format!(
            "default_server = 'tf'\n[servers.tf]\nurl = '{}'\ntoken_file = '{}'\n",
            f.address,
            tok_file.display()
        ),
    )?;
    let tf_out = f
        .command(&["--json", "whoami"])
        .env("CAST_CONFIG", &tf_cfg)
        .output()
        .await?;
    assert!(
        tf_out.status.success(),
        "{}",
        String::from_utf8_lossy(&tf_out.stderr)
    );
    let tf_who: Value = serde_json::from_slice(&tf_out.stdout)?;
    assert_eq!(tf_who["sub"], "cli-test");

    f.ok(&["auth", "ssh-key", "rm", &key_id]).await?;
    assert_eq!(
        f.json(&["auth", "ssh-key", "ls"]).await?,
        json!({"ssh_keys": []})
    );

    // admin token keygen + create + ls + revoke tombstone (both human and --json)
    let hs512_key = f.root.path().join("admin-hs512");
    let mldsa_key = f.root.path().join("admin-mldsa65");
    f.ok(&[
        "admin",
        "token",
        "keygen",
        "--alg",
        "hs512",
        "--out",
        hs512_key.to_str().unwrap(),
    ])
    .await?;
    assert_eq!(
        cast::server::token::parse_hs512_secret(&std::fs::read(&hs512_key)?)?.len(),
        64
    );
    let mldsa_json = f
        .json(&[
            "admin",
            "token",
            "keygen",
            "--alg",
            "mldsa65",
            "--out",
            mldsa_key.to_str().unwrap(),
        ])
        .await?;
    assert_eq!(mldsa_json["alg"], "ML-DSA-65");
    use fips204::traits::SerDes;
    let (derived_pk, _) = cast::server::token::parse_mldsa65_secret(&std::fs::read(&mldsa_key)?)?;
    let loaded_pk = cast::server::token::parse_mldsa65_pubkey(&std::fs::read(
        f.root.path().join("admin-mldsa65.pub"),
    )?)?;
    assert_eq!(derived_pk.into_bytes(), loaded_pk.into_bytes());

    let server_toml = f.root.path().join("admin-server.toml");
    std::fs::write(
        &server_toml,
        format!(
            "api-endpoint = '{}'\n[database]\nurl = 'sqlite://{}?mode=rwc'\n[state]\npath = '{}'\n[build]\ngc-roots = '{}'\n[auth.token]\nhs512-secret-file = '{}'\nmldsa65-secret-file = '{}'\n",
            f.address,
            f.root.path().join("admin.db").display(),
            f.root.path().display(),
            f.root.path().join("roots").display(),
            hs512_key.display(),
            mldsa_key.display(),
        ),
    )?;
    // Human mode returns raw token (required by systemd cast-ui-token.service!)
    let minted = String::from_utf8(
        f.ok(&[
            "admin",
            "-f",
            server_toml.to_str().unwrap(),
            "token",
            "create",
            "--sub",
            "alice",
            "--server-admin",
            "--alg",
            "mldsa65",
        ])
        .await?,
    )?;
    assert_eq!(minted.trim().split('.').count(), 3);
    // --json mode returns structured JSON
    let minted_json = f
        .json(&[
            "admin",
            "-f",
            server_toml.to_str().unwrap(),
            "make-token",
            "--sub",
            "compat-bot",
            "--read",
            "team/*",
        ])
        .await?;
    assert_eq!(minted_json["subject"], "compat-bot");
    assert_eq!(minted_json["token"].as_str().unwrap().split('.').count(), 3);
    let list_json = f
        .json(&["admin", "-f", server_toml.to_str().unwrap(), "token", "ls"])
        .await?;
    assert!(list_json["tokens"].as_array().unwrap().len() >= 2);
    let revoke_out = String::from_utf8(
        f.ok(&[
            "admin",
            "-f",
            server_toml.to_str().unwrap(),
            "token",
            "revoke",
            "external-jti-1234",
        ])
        .await?,
    )?;
    assert!(revoke_out.contains("revoked external-jti-1234"));
    let list_after = String::from_utf8(
        f.ok(&[
            "admin",
            "-f",
            server_toml.to_str().unwrap(),
            "token",
            "list",
        ])
        .await?,
    )?;
    assert!(list_after.contains("external-jti-1234") && list_after.contains("tombstone"));
    // Step probe works via both hidden root `step` and `serve step`
    let step_probe: Value = serde_json::from_slice(&f.ok(&["step", "--probe"]).await?)?;
    assert!(step_probe["system"].as_str().is_some());
    let serve_step_probe: Value =
        serde_json::from_slice(&f.ok(&["serve", "step", "--probe"]).await?)?;
    assert_eq!(serve_step_probe["system"], step_probe["system"]);
    Ok(())
}

#[tokio::test]
async fn top_level_exec_cli_supports_inline_flags_and_builder_pinning() -> Result<()> {
    let f = Fixture::new().await?;

    let top_help = String::from_utf8(f.ok(&["exec", "--help"]).await?)?;
    for flag in [
        "--builder",
        "--label",
        "--shell",
        "--packages",
        "--cache",
        "--artifact",
        "--sh",
        "--no-network",
    ] {
        assert!(
            top_help.contains(flag),
            "top-level cast exec --help missing {flag}"
        );
    }

    let nested_help = String::from_utf8(f.ok(&["run", "exec", "--help"]).await?)?;
    assert!(nested_help.contains("--builder"));

    let conflict_local = f
        .output(&["exec", "--local", "--builder", "tron", "--", "true"], 2)
        .await?;
    assert!(
        String::from_utf8_lossy(&conflict_local.stderr).contains("--local")
            || String::from_utf8_lossy(&conflict_local.stderr).contains("cannot be used with")
    );

    let conflict_env = f
        .output(
            &[
                "exec", "--shell", ".#ci", "-p", "cargo", "--", "cargo", "test",
            ],
            2,
        )
        .await?;
    assert!(
        String::from_utf8_lossy(&conflict_env.stderr).contains("--packages")
            || String::from_utf8_lossy(&conflict_env.stderr).contains("cannot be used with")
    );

    let orphan_flag = f.output(&["exec", "-p", "cargo", "build"], 1).await?;
    assert!(String::from_utf8_lossy(&orphan_flag.stderr).contains("require -- <CMD...> or --sh"));

    std::fs::write(f.root.path().join("sample.txt"), "hello")?;
    let missing_builder = f
        .output(
            &["exec", "--builder", "ghost-worker", "--", "echo", "hi"],
            5,
        )
        .await?;
    let stderr = String::from_utf8_lossy(&missing_builder.stderr);
    assert!(
        stderr.contains("not found") || stderr.contains("404") || stderr.contains("submitting"),
        "expected remote submission error for missing builder, got: {stderr}"
    );
    Ok(())
}
