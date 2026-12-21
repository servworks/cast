use std::{collections::BTreeMap, path::Path, time::Duration};

use anyhow::Result;
use axum::{
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use cast::server::{
    AppState, api,
    config::Config,
    core::{git::References, logstore},
    database::{
        self,
        entities::{
            build_attempt, builder, job, job_reuse, log, publish_payload, publish_queue,
            repo_settings, run, run_event, run_manifest, token,
        },
    },
    manifests, secrets,
    token::{Access, Permissions},
    workers,
};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use serde_json::{Value, json};
use tower::ServiceExt;

async fn setup_app(key_hex: Option<&str>) -> Result<(tempfile::TempDir, AppState)> {
    let root = tempfile::tempdir()?;
    let token_secret = root.path().join("token-secret");
    std::fs::write(&token_secret, "test-hs256-token-secret-value-0123456789")?;
    let mut cfg = Config::default();
    cfg.database.url = "sqlite::memory:".into();
    cfg.state.path = root.path().join("state");
    cfg.build.gc_roots = root.path().join("gcroots");
    cfg.build.ssh_key_file = Some(root.path().join("ssh-key"));
    cfg.build.ssh_key_runtime_dir = root.path().join("runtime");
    cfg.token.hs256_secret_file = Some(token_secret);
    std::fs::write(root.path().join("ssh-key"), "test ssh key")?;
    if let Some(hex) = key_hex {
        let key_path = root.path().join("secrets.key");
        std::fs::write(&key_path, hex)?;
        cfg.secrets.key_file = Some(key_path);
    }
    let state = AppState::new(cfg).await?;
    Ok((root, state))
}

async fn issue_token(state: &AppState, pattern: &str, permissions: Permissions) -> Result<String> {
    let is_admin = permissions.admin;
    let (encoded, claims) = state.token_key.as_ref().unwrap().issue(
        "tester".into(),
        Duration::from_secs(3600),
        Access {
            repos: BTreeMap::from([(pattern.to_owned(), permissions)]),
            exec: is_admin,
        },
    )?;
    token::ActiveModel {
        id: Set(claims.jti.clone()),
        name: Set("test-token".into()),
        subject: Set(claims.sub),
        scopes: Set(serde_json::to_value(&claims.access)?),
        expiry: Set(claims.exp as i64),
        issued_by: Set("test".into()),
        revoked: Set(false),
        parent_jti: Set(None),
        admin: Set(Some(claims.admin)),
    }
    .insert(&state.db)
    .await?;
    Ok(encoded)
}

fn req(method: &str, uri: &str, token: Option<&str>, body: Value) -> Request<Body> {
    let mut builder = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(uri)
        .header("host", "localhost");
    if let Some(t) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    if body.is_null() {
        builder.body(Body::empty()).unwrap()
    } else {
        builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap()
    }
}

async fn json_of(resp: axum::response::Response) -> Result<Value> {
    let bytes = to_bytes(resp.into_body(), 2 * 1024 * 1024).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn make_run_model(
    id: &str,
    repo_id: &str,
    branch: &str,
    commit: &str,
    status: &str,
    ts: i64,
) -> run::ActiveModel {
    run::ActiveModel {
        id: Set(id.into()),
        repo_id: Set(repo_id.into()),
        branch: Set(branch.into()),
        commit: Set(commit.into()),
        tree_hash: Set(None),
        status: Set(status.into()),
        priority: Set(0),
        created_at: Set(ts),
        started_at: Set(Some(ts)),
        finished_at: Set(matches!(status, "succeeded" | "failed" | "cancelled").then_some(ts + 5)),
        eval_log_id: Set(None),
        config: Set(json!({})),
        error: Set(None),
        parent_run_id: Set(None),
        run_number: Set(Some(1)),
        attempt: Set(1),
        pr_number: Set(None),
    }
}

#[allow(clippy::too_many_arguments)]
fn make_job_model(
    id: &str,
    run_id: &str,
    attr: &str,
    system: &str,
    status: &str,
    cached: bool,
    log_id: Option<String>,
    ts: i64,
) -> job::ActiveModel {
    job::ActiveModel {
        id: Set(id.into()),
        run_id: Set(run_id.into()),
        attr: Set(attr.into()),
        system: Set(system.into()),
        drv_path: Set(format!(
            "/nix/store/00000000000000000000000000000000-{attr}.drv"
        )),
        outputs: Set(json!({"out": format!("/nix/store/11111111111111111111111111111111-{attr}")})),
        cache_status: Set(if cached { "cached" } else { "not_cached" }.into()),
        status: Set(status.into()),
        builder: Set(Some("local".into())),
        started_at: Set(Some(ts)),
        finished_at: Set(matches!(status, "succeeded" | "failed" | "cancelled").then_some(ts + 10)),
        log_id: Set(log_id),
        error: Set((status == "failed").then_some("build failed".into())),
        attempts: Set(1),
    }
}

async fn write_log(state: &AppState, log_id: &str, content: &[u8]) -> Result<()> {
    let logs_root = state.config.state.path.join("logs");
    std::fs::create_dir_all(&logs_root)?;
    let log_dir = logs_root.join(log_id);
    let mut writer = logstore::Writer::create(&log_dir, 64 * 1024)?;
    writer.append(content)?;
    let meta = writer.close()?;
    log::ActiveModel {
        id: Set(log_id.into()),
        path: Set(log_dir.to_string_lossy().into_owned()),
        size: Set(meta.size as i64),
        truncated: Set(meta.truncated),
    }
    .insert(&state.db)
    .await?;
    Ok(())
}

async fn init_git_repo(dir: &Path) -> Result<(String, String)> {
    let run_git = |args: &[&str]| -> Result<String> {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Cast Test")
            .env("GIT_AUTHOR_EMAIL", "test@cast.local")
            .env("GIT_COMMITTER_NAME", "Cast Test")
            .env("GIT_COMMITTER_EMAIL", "test@cast.local")
            .output()?;
        anyhow::ensure!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };
    run_git(&["init", "-b", "main"])?;
    std::fs::write(dir.join("flake.nix"), "{ outputs = _: {}; }\n")?;
    run_git(&["add", "."])?;
    run_git(&["commit", "-m", "init"])?;
    let main_head = run_git(&["rev-parse", "HEAD"])?;
    run_git(&["tag", "v1.0.0"])?;
    run_git(&["checkout", "-b", "release"])?;
    std::fs::write(dir.join("README.md"), "release\n")?;
    run_git(&["add", "."])?;
    run_git(&["commit", "-m", "release"])?;
    let release_head = run_git(&["rev-parse", "HEAD"])?;
    run_git(&["checkout", "main"])?;
    Ok((main_head, release_head))
}

#[tokio::test]
async fn phase1_nested_repo_crud_overrides_settings_caches_secrets_and_privacy() -> Result<()> {
    let key_hex = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
    let (_root, state) = setup_app(Some(key_hex)).await?;
    let app = api::router(state.clone());
    let admin = issue_token(
        &state,
        "*/*",
        Permissions {
            admin: true,
            control: true,
            trigger: true,
            ..Default::default()
        },
    )
    .await?;
    let reader = issue_token(
        &state,
        "acme/platform/svc",
        Permissions {
            read: true,
            ..Default::default()
        },
    )
    .await?;

    // Register nested repository owner/team/name.
    let resp = app
        .clone()
        .oneshot(req(
            "POST",
            "/api/v1/repos",
            Some(&admin),
            json!({
                "owner": "acme/platform",
                "name": "svc",
                "url": "https://git.example/acme/platform/svc.git",
                "default_branch": "main",
                "poll_interval_secs": 300
            }),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let created = json_of(resp).await?;
    let repo_id = created["id"].as_str().unwrap().to_owned();

    // Seed an existing run, job, and log before editing repo.
    let log_id = "priv-log-1";
    write_log(&state, log_id, b"secret build output\n").await?;
    make_run_model(
        "priv-run-1",
        &repo_id,
        "main",
        &"a".repeat(40),
        "succeeded",
        1000,
    )
    .insert(&state.db)
    .await?;
    make_job_model(
        "priv-job-1",
        "priv-run-1",
        "packages.x86_64-linux.default",
        "x86_64-linux",
        "succeeded",
        false,
        Some(log_id.into()),
        1000,
    )
    .insert(&state.db)
    .await?;

    // Partial PATCH updates fields without deleting existing runs.
    let resp = app
        .clone()
        .oneshot(req(
            "PATCH",
            "/api/v1/repos/acme/platform/svc",
            Some(&admin),
            json!({
                "url": "https://git.example/acme/platform/svc-v2.git",
                "default_branch": "trunk",
                "poll_interval_secs": 120,
                "private": true,
                "forge": "gitea",
                "description": "Nested service repository",
                "default_priority": 10,
                "build_timeout_secs": 900,
                "eval_timeout_secs": 180,
                "max_concurrent_jobs": 4,
                "retention_run_age_secs": 86400,
                "retention_runs_per_repo": 25
            }),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let patched = json_of(resp).await?;
    assert_eq!(
        patched["url"],
        "https://git.example/acme/platform/svc-v2.git"
    );
    assert_eq!(patched["default_branch"], "trunk");
    assert_eq!(patched["private"], true);
    assert_eq!(patched["forge"], "gitea");
    assert_eq!(patched["description"], "Nested service repository");
    assert_eq!(patched["default_priority"], 10);
    assert_eq!(patched["build_timeout_secs"], 900);
    assert_eq!(patched["eval_timeout_secs"], 180);
    assert_eq!(patched["max_concurrent_jobs"], 4);
    assert_eq!(patched["retention_run_age_secs"], 86400);
    assert_eq!(patched["retention_runs_per_repo"], 25);
    assert!(
        run::Entity::find_by_id("priv-run-1")
            .one(&state.db)
            .await?
            .is_some()
    );

    // Repo settings precedence metadata and nested PUT/GET.
    let resp = app
        .clone()
        .oneshot(req(
            "PUT",
            "/api/v1/repos/acme/platform/svc/settings",
            Some(&admin),
            json!({
                "branches": ["trunk"],
                "schedules": [{"name": "nightly", "cron": "0 3 * * *"}],
                "inputs_defaults": [{"name": "env", "default": "staging"}]
            }),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let settings = json_of(resp).await?;
    assert_eq!(settings["lua_override"], false);
    assert_eq!(settings["effective_source"], "settings");
    assert_eq!(settings["schedules"][0]["name"], "nightly");
    assert_eq!(settings["inputs_defaults"][0]["name"], "env");
    assert_eq!(settings["inputs_defaults"][0]["default"], "staging");

    // Nested caches PUT & DELETE must NOT delete the repository.
    let resp = app
        .clone()
        .oneshot(req(
            "PUT",
            "/api/v1/repos/acme/platform/svc/caches",
            Some(&admin),
            json!({"caches": ["main"]}),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = app
        .clone()
        .oneshot(req(
            "DELETE",
            "/api/v1/repos/acme/platform/svc/caches",
            Some(&admin),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        database::find_repo(&state.db, "acme/platform", "svc")
            .await?
            .is_some()
    );

    // Nested repo secrets PUT, PATCH (without re-sending value), and DELETE must NOT delete repo.
    let resp = app
        .clone()
        .oneshot(req(
            "PUT",
            "/api/v1/repos/acme/platform/svc/secrets/DEPLOY_KEY",
            Some(&admin),
            json!({
                "value": "super-secret-value",
                "refs": ["trunk"],
                "environment": "staging",
                "description": "Deploy token"
            }),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let resp = app
        .clone()
        .oneshot(req(
            "PATCH",
            "/api/v1/repos/acme/platform/svc/secrets/DEPLOY_KEY",
            Some(&admin),
            json!({
                "environment": "prod",
                "description": "Updated description"
            }),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let patched_secret = json_of(resp).await?;
    assert_eq!(patched_secret["environment"], "prod");
    assert_eq!(patched_secret["description"], "Updated description");

    let mut trunk_run = make_run_model(
        "priv-run-trunk",
        &repo_id,
        "trunk",
        &"b".repeat(40),
        "building",
        1001,
    )
    .insert(&state.db)
    .await?;
    trunk_run.branch = "trunk".into();
    let granted = secrets::grant_for_env(
        &state,
        &trunk_run,
        &["DEPLOY_KEY".into()],
        true,
        Some("prod"),
    )
    .await?;
    assert_eq!(
        granted.get("DEPLOY_KEY").map(String::as_str),
        Some("super-secret-value")
    );
    let wrong_env = secrets::grant_for_env(
        &state,
        &trunk_run,
        &["DEPLOY_KEY".into()],
        true,
        Some("dev"),
    )
    .await;
    assert!(wrong_env.is_err());

    let resp = app
        .clone()
        .oneshot(req(
            "DELETE",
            "/api/v1/repos/acme/platform/svc/secrets/DEPLOY_KEY",
            Some(&admin),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert!(
        database::find_repo(&state.db, "acme/platform", "svc")
            .await?
            .is_some()
    );

    // Private repository visibility: anonymous is blocked, scoped token is allowed.
    let anon_repos = json_of(
        app.clone()
            .oneshot(req("GET", "/api/v1/repos", None, Value::Null))
            .await?,
    )
    .await?;
    assert_eq!(anon_repos.as_array().unwrap().len(), 0);
    let anon_runs = json_of(
        app.clone()
            .oneshot(req("GET", "/api/v1/runs", None, Value::Null))
            .await?,
    )
    .await?;
    assert_eq!(anon_runs.as_array().unwrap().len(), 0);

    for private_path in [
        "/api/v1/repos/acme/platform/svc",
        "/api/v1/repos/acme/platform/svc/runs",
        "/api/v1/repos/acme/platform/svc/refs",
        "/api/v1/repos/acme/platform/svc/outputs",
        "/api/v1/repos/acme/platform/svc/schedules",
        "/api/v1/repos/acme/platform/svc/badge",
        "/api/v1/runs/priv-run-1",
        "/api/v1/runs/priv-run-1/jobs",
        "/api/v1/jobs/priv-job-1",
        "/api/v1/jobs/priv-job-1/log",
    ] {
        let anon = app
            .clone()
            .oneshot(req("GET", private_path, None, Value::Null))
            .await?;
        assert!(
            matches!(
                anon.status(),
                StatusCode::UNAUTHORIZED | StatusCode::NOT_FOUND
            ),
            "expected anonymous denied on {private_path}, got {}",
            anon.status()
        );
        let authed = app
            .clone()
            .oneshot(req("GET", private_path, Some(&reader), Value::Null))
            .await?;
        assert_eq!(
            authed.status(),
            StatusCode::OK,
            "expected scoped reader allowed on {private_path}"
        );
    }

    Ok(())
}

#[tokio::test]
async fn phase1_builders_drain_systems_secrets_rotation_and_daemon_credentials() -> Result<()> {
    let old_key = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
    let new_key = "ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100";
    let (root, mut state) = setup_app(Some(old_key)).await?;
    let app = api::router(state.clone());
    let admin = issue_token(
        &state,
        "*/*",
        Permissions {
            admin: true,
            ..Default::default()
        },
    )
    .await?;

    let host_key =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let payload = json!({
        "name": "worker-a",
        "address": "worker-a:2222",
        "user": "nix-ssh",
        "jobs": 4,
        "speed": 2,
        "features": ["kvm"],
        "systems": ["x86_64-linux"],
        "enabled": true,
        "host_key": host_key
    });

    // POST /api/v1/builders -> 201 on create, 200 on update.
    let resp = app
        .clone()
        .oneshot(req(
            "POST",
            "/api/v1/builders",
            Some(&admin),
            payload.clone(),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let created = json_of(resp).await?;
    assert_eq!(created["name"], "worker-a");
    assert_eq!(created["draining"], false);

    let resp = app
        .clone()
        .oneshot(req("POST", "/api/v1/builders", Some(&admin), payload))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);

    // Seed last_check and last_error, then PATCH builder and ensure both survive.
    let row = builder::Entity::find()
        .filter(builder::Column::Name.eq("worker-a"))
        .one(&state.db)
        .await?
        .unwrap();
    let mut active: builder::ActiveModel = row.into();
    active.last_check = Set(Some(1_700_000_000));
    active.last_error = Set(Some("previous timeout".into()));
    active.update(&state.db).await?;

    let resp = app
        .clone()
        .oneshot(req(
            "PATCH",
            "/api/v1/builders/worker-a",
            Some(&admin),
            json!({"jobs": 8, "features": ["kvm", "big-parallel"]}),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let patched = json_of(resp).await?;
    assert_eq!(patched["jobs"], 8);
    assert_eq!(patched["last_check"], 1_700_000_000);
    assert_eq!(patched["last_error"], "previous timeout");

    // GET /api/v1/builders/{name} and ?include=capabilities,policy.
    let resp = app
        .clone()
        .oneshot(req(
            "GET",
            "/api/v1/builders/worker-a",
            Some(&admin),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let detail = json_of(resp).await?;
    assert_eq!(detail["jobs"], 8);

    let resp = app
        .clone()
        .oneshot(req(
            "GET",
            "/api/v1/builders?include=capabilities,policy",
            Some(&admin),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let included = json_of(resp).await?;
    assert!(included[0].get("capabilities").is_some());
    assert!(included[0].get("policy").is_some());

    // Drain & undrain builder; verify draining excludes builder from workers::eligible.
    let resp = app
        .clone()
        .oneshot(req(
            "POST",
            "/api/v1/builders/worker-a/drain",
            Some(&admin),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(json_of(resp).await?["draining"], true);
    let eligible = workers::eligible(&state).await?;
    assert!(eligible.is_empty());

    let resp = app
        .clone()
        .oneshot(req(
            "POST",
            "/api/v1/builders/worker-a/undrain",
            Some(&admin),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(json_of(resp).await?["draining"], false);

    // PUT /api/v1/systems/{system} with builder_name alias and DELETE /api/v1/systems/{system}.
    let resp = app
        .clone()
        .oneshot(req(
            "PUT",
            "/api/v1/systems/aarch64-linux",
            Some(&admin),
            json!({"builder_name": "worker-a"}),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let resp = app
        .clone()
        .oneshot(req(
            "DELETE",
            "/api/v1/systems/aarch64-linux",
            Some(&admin),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Global secret PUT + PATCH metadata + key rotation + daemon credentials CRUD.
    let resp = app
        .clone()
        .oneshot(req(
            "PUT",
            "/api/v1/secrets/GLOBAL_TOK",
            Some(&admin),
            json!({"value": "v1-secret-data", "refs": ["*"], "description": "initial"}),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let resp = app
        .clone()
        .oneshot(req(
            "PATCH",
            "/api/v1/secrets/GLOBAL_TOK",
            Some(&admin),
            json!({"environment": "ci", "description": "rotated-ready"}),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(json_of(resp).await?["environment"], "ci");

    // Admin daemon credentials CRUD.
    let resp = app
        .clone()
        .oneshot(req(
            "PUT",
            "/api/v1/daemon/credentials/bank-token",
            Some(&admin),
            json!({"value": "bank-secret-token-xyz"}),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = app
        .clone()
        .oneshot(req(
            "GET",
            "/api/v1/daemon/credentials",
            Some(&admin),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let creds = json_of(resp).await?;
    assert_eq!(creds[0]["name"], "bank-token");
    assert_eq!(
        secrets::get_daemon_credential_value(&state, "bank-token").await?,
        Some("bank-secret-token-xyz".into())
    );

    // Rotate secrets key with old key in previous_key_files.
    let old_key_file = root.path().join("old.key");
    let new_key_file = root.path().join("new.key");
    std::fs::write(&old_key_file, old_key)?;
    std::fs::write(&new_key_file, new_key)?;
    let cfg_mut = std::sync::Arc::make_mut(&mut state.config);
    cfg_mut.secrets.key_file = Some(new_key_file);
    cfg_mut.secrets.previous_key_files = vec![old_key_file];

    let rotated = secrets::rotate_all_secrets(&state).await?;
    assert_eq!(rotated, 2);
    // Remove previous key file and confirm re-encrypted secret and daemon cred decrypt with new key alone.
    std::sync::Arc::make_mut(&mut state.config)
        .secrets
        .previous_key_files
        .clear();
    let dummy_run = run::Model {
        id: "rot-run".into(),
        repo_id: "any-repo".into(),
        branch: "main".into(),
        commit: "a".repeat(40),
        tree_hash: None,
        status: "building".into(),
        priority: 0,
        created_at: 1000,
        started_at: Some(1000),
        finished_at: None,
        eval_log_id: None,
        config: json!({}),
        error: None,
        parent_run_id: None,
        run_number: Some(1),
        attempt: 1,
        pr_number: None,
    };
    let decrypted =
        secrets::grant_for_env(&state, &dummy_run, &["GLOBAL_TOK".into()], true, Some("ci"))
            .await?;
    assert_eq!(
        decrypted.get("GLOBAL_TOK").map(String::as_str),
        Some("v1-secret-data")
    );
    assert_eq!(
        secrets::get_daemon_credential_value(&state, "bank-token").await?,
        Some("bank-secret-token-xyz".into())
    );

    let resp = app
        .clone()
        .oneshot(req(
            "DELETE",
            "/api/v1/daemon/credentials/bank-token",
            Some(&admin),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    Ok(())
}

#[tokio::test]
async fn phase1_pagination_filters_feed_since_and_openapi_schema() -> Result<()> {
    let (_root, state) = setup_app(None).await?;
    let app = api::router(state.clone());
    let admin = issue_token(
        &state,
        "*/*",
        Permissions {
            admin: true,
            ..Default::default()
        },
    )
    .await?;

    let resp = app
        .clone()
        .oneshot(req(
            "POST",
            "/api/v1/repos",
            Some(&admin),
            json!({"owner": "org", "name": "app", "url": "https://git.example/org/app.git"}),
        ))
        .await?;
    let repo_id = json_of(resp).await?["id"].as_str().unwrap().to_owned();

    for (idx, (id, branch, status, ts)) in [
        ("r1", "main", "succeeded", 1000_i64),
        ("r2", "main", "failed", 2000),
        ("r3", "refs/tags/v1.0.0", "succeeded", 3000),
    ]
    .into_iter()
    .enumerate()
    {
        let commit = format!("{:040x}", idx + 1);
        make_run_model(id, &repo_id, branch, &commit, status, ts)
            .insert(&state.db)
            .await?;
        let ev = cast::server::rules::Event {
            key: format!("event-{id}"),
            kind: if branch.starts_with("refs/tags/") {
                "release".into()
            } else {
                "push".into()
            },
            tag: branch.strip_prefix("refs/tags/").map(str::to_owned),
            manual: false,
            source: "settings".into(),
            policy_commit: commit.clone(),
            fallback: json!({}),
            changed_files: Vec::new(),
            changed_incomplete: false,
            schedule: None,
            inputs: BTreeMap::new(),
            change: None,
            base_commit: None,
            attributes: Vec::new(),
        };
        run_event::ActiveModel {
            id: Set(id.into()),
            key: Set(ev.key.clone()),
            context: Set(serde_json::to_value(&ev)?),
        }
        .insert(&state.db)
        .await?;
    }

    make_job_model(
        "j1",
        "r1",
        "checks.x86_64-linux.lint",
        "x86_64-linux",
        "succeeded",
        true,
        None,
        1000,
    )
    .insert(&state.db)
    .await?;
    make_job_model(
        "j2",
        "r1",
        "packages.aarch64-linux.app",
        "aarch64-linux",
        "failed",
        false,
        None,
        1001,
    )
    .insert(&state.db)
    .await?;

    // Pagination headers and envelope mode.
    let resp = app
        .clone()
        .oneshot(req(
            "GET",
            "/api/v1/runs?limit=2&offset=0",
            None,
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get("x-total-count").unwrap(), "3");
    assert_eq!(resp.headers().get("x-has-more").unwrap(), "true");
    assert_eq!(json_of(resp).await?.as_array().unwrap().len(), 2);

    let env = json_of(
        app.clone()
            .oneshot(req(
                "GET",
                "/api/v1/runs?limit=2&offset=1&envelope=true",
                None,
                Value::Null,
            ))
            .await?,
    )
    .await?;
    assert_eq!(env["total"], 3);
    assert_eq!(env["limit"], 2);
    assert_eq!(env["offset"], 1);
    assert_eq!(env["has_more"], false);
    assert_eq!(env["items"].as_array().unwrap().len(), 2);

    // Run filters: status, kind, tag, since, until, repo.
    let failed = json_of(
        app.clone()
            .oneshot(req(
                "GET",
                "/api/v1/runs?repo=org/app&status=failed&since=1500&until=2500",
                None,
                Value::Null,
            ))
            .await?,
    )
    .await?;
    assert_eq!(failed.as_array().unwrap().len(), 1);
    assert_eq!(failed[0]["id"], "r2");

    let tagged = json_of(
        app.clone()
            .oneshot(req(
                "GET",
                "/api/v1/runs?kind=release&tag=v1.0.0",
                None,
                Value::Null,
            ))
            .await?,
    )
    .await?;
    assert_eq!(tagged.as_array().unwrap().len(), 1);
    assert_eq!(tagged[0]["id"], "r3");

    // Job filters + include=artifacts.
    let jobs = json_of(
        app.clone()
            .oneshot(req(
                "GET",
                "/api/v1/runs/r1/jobs?status=failed&system=aarch64-linux&cached=false&attr=app&include=artifacts",
                None,
                Value::Null,
            ))
            .await?,
    )
    .await?;
    assert_eq!(jobs.as_array().unwrap().len(), 1);
    assert_eq!(jobs[0]["id"], "j2");
    assert!(jobs[0]["artifacts"].is_array());

    // Feed accepts since alias for after.
    let feed = app
        .clone()
        .oneshot(req(
            "GET",
            "/api/v1/feed?since=0",
            Some(&admin),
            Value::Null,
        ))
        .await?;
    assert_eq!(feed.status(), StatusCode::OK);

    // OpenAPI 3.1 schema endpoint.
    let schema = json_of(
        app.clone()
            .oneshot(req("GET", "/api/v1/schema", None, Value::Null))
            .await?,
    )
    .await?;
    assert_eq!(schema["openapi"], "3.1.0");
    assert!(schema["paths"]["/api/v1/runs/compare"].is_object());
    assert!(schema["paths"]["/api/v1/repos/{repo}/refs"].is_object());
    assert!(schema["paths"]["/api/v1/publications"].is_object());

    Ok(())
}

#[tokio::test]
async fn phase2_refs_flake_inputs_outputs_interactive_triggers_and_schedules() -> Result<()> {
    let (root, state) = setup_app(None).await?;
    let git_dir = root.path().join("repo-src");
    std::fs::create_dir_all(&git_dir)?;
    let (main_head, release_head) = init_git_repo(&git_dir).await?;
    let app = api::router(state.clone());
    let admin = issue_token(
        &state,
        "*/*",
        Permissions {
            admin: true,
            control: true,
            trigger: true,
            ..Default::default()
        },
    )
    .await?;

    let resp = app
        .clone()
        .oneshot(req(
            "POST",
            "/api/v1/repos",
            Some(&admin),
            json!({
                "owner": "acme",
                "name": "demo",
                "url": format!("file://{}", git_dir.display()),
                "default_branch": "main"
            }),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let repo_id = json_of(resp).await?["id"].as_str().unwrap().to_owned();

    // Configure schedules and seed discovered refs.
    let resp = app
        .clone()
        .oneshot(req(
            "PUT",
            "/api/v1/repos/acme/demo/settings",
            Some(&admin),
            json!({
                "branches": ["main", "release"],
                "schedules": [{"name": "hourly", "cron": "0 * * * *"}]
            }),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);

    let mut branches = BTreeMap::new();
    branches.insert("main".into(), main_head.clone());
    branches.insert("release".into(), release_head.clone());
    let mut tags = BTreeMap::new();
    tags.insert("v1.0.0".into(), main_head.clone());
    let refs_state = References { branches, tags };
    let settings_row = repo_settings::Entity::find_by_id(&repo_id)
        .one(&state.db)
        .await?
        .unwrap();
    let mut settings_active: repo_settings::ActiveModel = settings_row.into();
    settings_active.refs = Set(serde_json::to_value(&refs_state)?);
    settings_active.update(&state.db).await?;

    // Seed two runs on main with different flake.lock contents and jobs.
    let lock_v1 = json!({
        "version": 7,
        "root": "root",
        "nodes": {
            "root": {"inputs": {"nixpkgs": "nixpkgs"}},
            "nixpkgs": {
                "locked": {
                    "type": "github",
                    "owner": "NixOS",
                    "repo": "nixpkgs",
                    "rev": "1111111111111111111111111111111111111111",
                    "narHash": "sha256-aaa",
                    "lastModified": 1700000000
                }
            }
        }
    });
    let lock_v2 = json!({
        "version": 7,
        "root": "root",
        "nodes": {
            "root": {"inputs": {"nixpkgs": "nixpkgs", "crane": "crane"}},
            "nixpkgs": {
                "locked": {
                    "type": "github",
                    "owner": "NixOS",
                    "repo": "nixpkgs",
                    "rev": "2222222222222222222222222222222222222222",
                    "narHash": "sha256-bbb",
                    "lastModified": 1700000500
                }
            },
            "crane": {
                "locked": {
                    "type": "github",
                    "owner": "ipetkov",
                    "repo": "crane",
                    "rev": "3333333333333333333333333333333333333333",
                    "narHash": "sha256-ccc",
                    "lastModified": 1700000600
                }
            }
        }
    });
    let nodes_v1 = manifests::parse_flake_lock_nodes(&lock_v1);
    let nodes_v2 = manifests::parse_flake_lock_nodes(&lock_v2);
    assert_eq!(nodes_v1.len(), 1);
    assert_eq!(nodes_v2.len(), 2);

    make_run_model(
        "p2-r1",
        &repo_id,
        "main",
        &"1".repeat(40),
        "succeeded",
        1000,
    )
    .insert(&state.db)
    .await?;
    run_manifest::ActiveModel {
        id: Set("m-p2-r1".into()),
        run_id: Set("p2-r1".into()),
        content: Set(json!({"inputs": [{"lock_file": "flake.lock", "nodes": nodes_v1}]})),
        created_at: Set(1000),
    }
    .insert(&state.db)
    .await?;

    make_run_model("p2-r2", &repo_id, "main", &main_head, "succeeded", 2000)
        .insert(&state.db)
        .await?;
    run_manifest::ActiveModel {
        id: Set("m-p2-r2".into()),
        run_id: Set("p2-r2".into()),
        content: Set(json!({"inputs": [{"lock_file": "flake.lock", "nodes": nodes_v2}]})),
        created_at: Set(2000),
    }
    .insert(&state.db)
    .await?;
    make_job_model(
        "p2-j1",
        "p2-r2",
        "packages.x86_64-linux.demo",
        "x86_64-linux",
        "succeeded",
        false,
        None,
        2000,
    )
    .insert(&state.db)
    .await?;

    // GET /api/v1/repos/{owner}/{name}/refs with filtering.
    let all_refs = json_of(
        app.clone()
            .oneshot(req(
                "GET",
                "/api/v1/repos/acme/demo/refs",
                None,
                Value::Null,
            ))
            .await?,
    )
    .await?;
    assert_eq!(all_refs["total"], 3);
    let main_ref = all_refs["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "main")
        .unwrap();
    assert_eq!(main_ref["kind"], "branch");
    assert_eq!(main_ref["latest_run_id"], "p2-r2");
    assert_eq!(main_ref["latest_run_status"], "succeeded");

    let tags_only = json_of(
        app.clone()
            .oneshot(req(
                "GET",
                "/api/v1/repos/acme/demo/refs?kind=tag&q=v1",
                None,
                Value::Null,
            ))
            .await?,
    )
    .await?;
    assert_eq!(tags_only["total"], 1);
    assert_eq!(tags_only["items"][0]["name"], "v1.0.0");

    // Flake inputs & diff against previous run on same ref.
    let fi = json_of(
        app.clone()
            .oneshot(req(
                "GET",
                "/api/v1/runs/p2-r2/flake-inputs",
                None,
                Value::Null,
            ))
            .await?,
    )
    .await?;
    assert_eq!(fi["previous_run_id"], "p2-r1");
    assert_eq!(fi["diff"]["added"].as_array().unwrap().len(), 1);
    assert_eq!(fi["diff"]["changed"].as_array().unwrap().len(), 1);

    let repo_fi = json_of(
        app.clone()
            .oneshot(req(
                "GET",
                "/api/v1/repos/acme/demo/flake-inputs",
                None,
                Value::Null,
            ))
            .await?,
    )
    .await?;
    assert_eq!(repo_fi["run_id"], "p2-r2");

    // Outputs catalog.
    let outputs = json_of(
        app.clone()
            .oneshot(req(
                "GET",
                "/api/v1/repos/acme/demo/outputs?ref=main",
                None,
                Value::Null,
            ))
            .await?,
    )
    .await?;
    assert_eq!(outputs["total"], 1);
    assert_eq!(outputs["items"][0]["attr"], "packages.x86_64-linux.demo");
    assert_eq!(outputs["items"][0]["last_duration_ms"], 10);

    // Interactive trigger targeting release branch with custom attributes & priority.
    let trig = app
        .clone()
        .oneshot(req(
            "POST",
            "/api/v1/repos/acme/demo/trigger",
            Some(&admin),
            json!({
                "branch": "release",
                "attributes": ["packages.x86_64-linux.demo"],
                "priority": 7,
                "force_rebuild": true
            }),
        ))
        .await?;
    assert_eq!(trig.status(), StatusCode::OK);
    let trig_body = json_of(trig).await?;
    assert_eq!(trig_body["commit"], release_head);
    assert_eq!(trig_body["branch"], "release");

    // Authenticated POST /triggers with omitted commit resolves automatically.
    let trig_hint = app
        .clone()
        .oneshot(req(
            "POST",
            "/api/v1/repos/acme/demo/triggers",
            Some(&admin),
            json!({"kind": "push", "ref": "refs/heads/release"}),
        ))
        .await?;
    assert_eq!(trig_hint.status(), StatusCode::ACCEPTED);

    // Schedules: list repo, list global, pause, resume, fire.
    let scheds = json_of(
        app.clone()
            .oneshot(req(
                "GET",
                "/api/v1/repos/acme/demo/schedules",
                None,
                Value::Null,
            ))
            .await?,
    )
    .await?;
    assert_eq!(scheds["total"], 1);
    assert_eq!(scheds["items"][0]["name"], "hourly");
    assert!(scheds["items"][0]["next_fire_at"].as_i64().is_some());

    let global_scheds = json_of(
        app.clone()
            .oneshot(req("GET", "/api/v1/schedules", None, Value::Null))
            .await?,
    )
    .await?;
    assert_eq!(global_scheds["total"], 1);

    let paused = json_of(
        app.clone()
            .oneshot(req(
                "POST",
                "/api/v1/repos/acme/demo/schedules/hourly/pause",
                Some(&admin),
                Value::Null,
            ))
            .await?,
    )
    .await?;
    assert_eq!(paused["paused"], true);

    let resumed = json_of(
        app.clone()
            .oneshot(req(
                "POST",
                "/api/v1/repos/acme/demo/schedules/hourly/resume",
                Some(&admin),
                Value::Null,
            ))
            .await?,
    )
    .await?;
    assert_eq!(resumed["paused"], false);

    let fired = app
        .clone()
        .oneshot(req(
            "POST",
            "/api/v1/repos/acme/demo/schedules/hourly/fire",
            Some(&admin),
            Value::Null,
        ))
        .await?;
    assert_eq!(fired.status(), StatusCode::OK);

    Ok(())
}

#[tokio::test]
async fn phase3_non_destructive_restart_compare_job_control_publications_and_rich_logs()
-> Result<()> {
    let (_root, state) = setup_app(None).await?;
    let app = api::router(state.clone());
    let admin = issue_token(
        &state,
        "*/*",
        Permissions {
            admin: true,
            control: true,
            ..Default::default()
        },
    )
    .await?;

    let resp = app
        .clone()
        .oneshot(req(
            "POST",
            "/api/v1/repos",
            Some(&admin),
            json!({"owner": "acme", "name": "core", "url": "https://git.example/acme/core.git"}),
        ))
        .await?;
    let repo_id = json_of(resp).await?["id"].as_str().unwrap().to_owned();

    // Seed run with 2 jobs (1 succeeded, 1 failed) + log with timestamps + attempt + publication.
    let log_id = "rich-log-1";
    write_log(
        &state,
        log_id,
        b"line one alpha\nline two needle match\nline three beta\nline four needle end\n",
    )
    .await?;

    make_run_model("p3-r1", &repo_id, "main", &"a".repeat(40), "failed", 1000)
        .insert(&state.db)
        .await?;
    make_job_model(
        "p3-j-ok",
        "p3-r1",
        "checks.x86_64-linux.fmt",
        "x86_64-linux",
        "succeeded",
        false,
        None,
        1000,
    )
    .insert(&state.db)
    .await?;
    make_job_model(
        "p3-j-fail",
        "p3-r1",
        "checks.x86_64-linux.test",
        "x86_64-linux",
        "failed",
        false,
        Some(log_id.into()),
        1001,
    )
    .insert(&state.db)
    .await?;
    build_attempt::ActiveModel {
        id: Set("att-1".into()),
        job_id: Set("p3-j-fail".into()),
        log_id: Set(log_id.into()),
        ordinal: Set(1),
        mode: Set("native".into()),
        status: Set("failed".into()),
        started_at: Set(1001),
        finished_at: Set(Some(1011)),
        dispatch: Set(json!({"builder": "local"})),
        observations_complete: Set(true),
        error: Set(Some("exit 1".into())),
    }
    .insert(&state.db)
    .await?;

    publish_queue::ActiveModel {
        id: Set("pub-1".into()),
        job_id: Set("p3-j-fail".into()),
        target_cache: Set("https://bank.example".into()),
        pin_name: Set(Some("core-main".into())),
        attempts: Set(3),
        last_error: Set(Some("503 unavailable".into())),
        next_attempt_at: Set(2000),
        status: Set("failed".into()),
    }
    .insert(&state.db)
    .await?;
    let snap = cast::server::publishing::Snapshot {
        repo_id: repo_id.clone(),
        owner: "acme".into(),
        project: "core".into(),
        url: "https://git.example/acme/core.git".into(),
        run_id: "p3-r1".into(),
        generation: log_id.into(),
        branch: "main".into(),
        default_branch: "main".into(),
        revision: "a".repeat(40),
        tree: None,
        attr: "checks.x86_64-linux.test".into(),
        system: "x86_64-linux".into(),
        drv_path: "/nix/store/00000000000000000000000000000000-checks.x86_64-linux.test.drv".into(),
        outputs: BTreeMap::from([(
            "out".into(),
            "/nix/store/11111111111111111111111111111111-test".into(),
        )]),
        run_created_at: 1000,
        cached: false,
        publish: true,
        commands: Vec::new(),
    };
    publish_payload::ActiveModel {
        id: Set("pub-1".into()),
        snapshot: Set(serde_json::to_value(&snap)?),
        created_at: Set(1002),
        post_index: Set(0),
    }
    .insert(&state.db)
    .await?;

    // Non-destructive restart with failed_only=true.
    let restart = app
        .clone()
        .oneshot(req(
            "POST",
            "/api/v1/runs/p3-r1/restart",
            Some(&admin),
            json!({"failed_only": true, "priority": 5}),
        ))
        .await?;
    assert_eq!(restart.status(), StatusCode::OK);
    let restarted = json_of(restart).await?;
    let r2_id = restarted["run_id"].as_str().unwrap().to_owned();
    assert_eq!(restarted["parent_run_id"], "p3-r1");
    assert_eq!(restarted["attempt"], 2);
    assert_eq!(restarted["failed_only"], true);
    assert_eq!(restarted["priority"], 5);

    // Original run & jobs are intact; new run has reused passed job + queued failed job.
    assert!(
        run::Entity::find_by_id("p3-r1")
            .one(&state.db)
            .await?
            .is_some()
    );
    let r2_jobs = job::Entity::find()
        .filter(job::Column::RunId.eq(&r2_id))
        .all(&state.db)
        .await?;
    assert_eq!(r2_jobs.len(), 2);
    let reused_job = r2_jobs
        .iter()
        .find(|j| j.attr == "checks.x86_64-linux.fmt")
        .unwrap();
    assert_eq!(reused_job.status, "succeeded");
    assert!(
        job_reuse::Entity::find_by_id(&reused_job.id)
            .one(&state.db)
            .await?
            .is_some()
    );
    let requeued_job = r2_jobs
        .iter()
        .find(|j| j.attr == "checks.x86_64-linux.test")
        .unwrap();
    assert_eq!(requeued_job.status, "queued");

    // Mark requeued job succeeded so compare detects a fix.
    let mut active_j: job::ActiveModel = requeued_job.clone().into();
    active_j.status = Set("succeeded".into());
    active_j.started_at = Set(Some(2000));
    active_j.finished_at = Set(Some(2004));
    active_j.update(&state.db).await?;

    // GET /api/v1/runs/compare?from=p3-r1&to=r2_id.
    let cmp = json_of(
        app.clone()
            .oneshot(req(
                "GET",
                &format!("/api/v1/runs/compare?from=p3-r1&to={r2_id}"),
                None,
                Value::Null,
            ))
            .await?,
    )
    .await?;
    assert_eq!(cmp["summary"]["fixes"], 1);
    assert_eq!(cmp["summary"]["unchanged"], 1);

    // GET /api/v1/jobs/{id} returns full metadata.
    let job_detail = json_of(
        app.clone()
            .oneshot(req("GET", "/api/v1/jobs/p3-j-fail", None, Value::Null))
            .await?,
    )
    .await?;
    assert_eq!(job_detail["id"], "p3-j-fail");
    assert_eq!(job_detail["attempts_history"].as_array().unwrap().len(), 1);

    // Rich logs: tail, head, offset+limit, q search, timestamps, Range, download.
    let tail_resp = app
        .clone()
        .oneshot(req(
            "GET",
            "/api/v1/jobs/p3-j-fail/log?tail=2",
            None,
            Value::Null,
        ))
        .await?;
    assert_eq!(tail_resp.status(), StatusCode::OK);
    let tail_text = String::from_utf8(to_bytes(tail_resp.into_body(), 65536).await?.to_vec())?;
    assert_eq!(tail_text, "line three beta\nline four needle end\n");

    let head_resp = app
        .clone()
        .oneshot(req(
            "GET",
            "/api/v1/jobs/p3-j-fail/log?head=1",
            None,
            Value::Null,
        ))
        .await?;
    let head_text = String::from_utf8(to_bytes(head_resp.into_body(), 65536).await?.to_vec())?;
    assert_eq!(head_text, "line one alpha\n");

    let slice_resp = app
        .clone()
        .oneshot(req(
            "GET",
            "/api/v1/jobs/p3-j-fail/log?offset=1&limit=2",
            None,
            Value::Null,
        ))
        .await?;
    let slice_text = String::from_utf8(to_bytes(slice_resp.into_body(), 65536).await?.to_vec())?;
    assert_eq!(slice_text, "line two needle match\nline three beta\n");

    let search = json_of(
        app.clone()
            .oneshot(req(
                "GET",
                "/api/v1/jobs/p3-j-fail/log?q=needle",
                None,
                Value::Null,
            ))
            .await?,
    )
    .await?;
    assert_eq!(search["total_matches"], 2);
    assert_eq!(search["matches"][0]["line"], 2);
    assert_eq!(search["matches"][1]["line"], 4);

    let ts_resp = app
        .clone()
        .oneshot(req(
            "GET",
            "/api/v1/jobs/p3-j-fail/log?timestamps=true&head=1",
            None,
            Value::Null,
        ))
        .await?;
    let ts_text = String::from_utf8(to_bytes(ts_resp.into_body(), 65536).await?.to_vec())?;
    assert!(ts_text.contains('T') && ts_text.contains("Z line one alpha\n"));

    let dl_resp = app
        .clone()
        .oneshot(req(
            "GET",
            "/api/v1/jobs/p3-j-fail/log?download=1",
            None,
            Value::Null,
        ))
        .await?;
    assert_eq!(dl_resp.status(), StatusCode::OK);
    assert!(
        dl_resp
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .unwrap()
            .to_str()?
            .contains("attachment")
    );

    let range_req = Request::builder()
        .method("GET")
        .uri("/api/v1/jobs/p3-j-fail/log")
        .header("host", "localhost")
        .header(header::RANGE, "bytes=0-7")
        .body(Body::empty())?;
    let range_resp = app.clone().oneshot(range_req).await?;
    assert_eq!(range_resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        to_bytes(range_resp.into_body(), 65536).await?,
        &b"line one"[..]
    );

    let bad_range = Request::builder()
        .method("GET")
        .uri("/api/v1/jobs/p3-j-fail/log")
        .header("host", "localhost")
        .header(header::RANGE, "bytes=9999-10000")
        .body(Body::empty())?;
    assert_eq!(
        app.clone().oneshot(bad_range).await?.status(),
        StatusCode::RANGE_NOT_SATISFIABLE
    );

    // Publications list & retry-failed.
    let pubs = json_of(
        app.clone()
            .oneshot(req(
                "GET",
                "/api/v1/publications?status=failed&repo=acme/core",
                None,
                Value::Null,
            ))
            .await?,
    )
    .await?;
    assert_eq!(pubs["total"], 1);
    assert_eq!(pubs["items"][0]["id"], "pub-1");

    let retried = json_of(
        app.clone()
            .oneshot(req(
                "POST",
                "/api/v1/publications/retry-failed",
                Some(&admin),
                Value::Null,
            ))
            .await?,
    )
    .await?;
    assert_eq!(retried["retried"], 1);
    assert_eq!(
        publish_queue::Entity::find_by_id("pub-1")
            .one(&state.db)
            .await?
            .unwrap()
            .status,
        "queued"
    );

    // Job cancel & cancel-all & delete run (reject active, allow terminal).
    make_run_model(
        "p3-active",
        &repo_id,
        "main",
        &"b".repeat(40),
        "building",
        3000,
    )
    .insert(&state.db)
    .await?;
    make_job_model(
        "p3-aj1",
        "p3-active",
        "a",
        "x86_64-linux",
        "queued",
        false,
        None,
        3000,
    )
    .insert(&state.db)
    .await?;
    make_job_model(
        "p3-aj2",
        "p3-active",
        "b",
        "x86_64-linux",
        "queued",
        false,
        None,
        3001,
    )
    .insert(&state.db)
    .await?;

    let cancel_one = app
        .clone()
        .oneshot(req(
            "POST",
            "/api/v1/jobs/p3-aj1/cancel",
            Some(&admin),
            Value::Null,
        ))
        .await?;
    assert_eq!(cancel_one.status(), StatusCode::OK);
    assert_eq!(
        job::Entity::find_by_id("p3-aj1")
            .one(&state.db)
            .await?
            .unwrap()
            .status,
        "cancelled"
    );
    assert_eq!(
        job::Entity::find_by_id("p3-aj2")
            .one(&state.db)
            .await?
            .unwrap()
            .status,
        "queued"
    );

    // Deleting active run returns 409 Conflict.
    assert_eq!(
        app.clone()
            .oneshot(req(
                "DELETE",
                "/api/v1/runs/p3-active",
                Some(&admin),
                Value::Null,
            ))
            .await?
            .status(),
        StatusCode::CONFLICT
    );

    // Cancel all remaining active runs for acme/core.
    let cancelled_all = json_of(
        app.clone()
            .oneshot(req(
                "POST",
                "/api/v1/runs/cancel-all?repo=acme/core",
                Some(&admin),
                Value::Null,
            ))
            .await?,
    )
    .await?;
    assert!(cancelled_all["cancelled"].as_u64().unwrap() >= 2);

    // Finish the building job on p3-r1 so deleting terminal run p3-r1 succeeds and cleans up logs.
    let mut j_fail: job::ActiveModel = job::Entity::find_by_id("p3-j-fail")
        .one(&state.db)
        .await?
        .unwrap()
        .into();
    j_fail.status = Set("cancelled".into());
    j_fail.update(&state.db).await?;
    assert_eq!(
        app.clone()
            .oneshot(req(
                "DELETE",
                "/api/v1/runs/p3-r1",
                Some(&admin),
                Value::Null,
            ))
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    assert!(
        run::Entity::find_by_id("p3-r1")
            .one(&state.db)
            .await?
            .is_none()
    );
    assert!(
        log::Entity::find_by_id(log_id)
            .one(&state.db)
            .await?
            .is_none()
    );

    Ok(())
}

#[tokio::test]
async fn rotate_key_reencrypts_webhook_secrets() -> Result<()> {
    let old_key = "11".repeat(32);
    let new_key = "22".repeat(32);
    let (root, mut state) = setup_app(Some(&old_key)).await?;
    let admin = issue_token(
        &state,
        "*/*",
        Permissions {
            admin: true,
            ..Default::default()
        },
    )
    .await?;

    let app = api::router(state.clone());
    let created = app
        .clone()
        .oneshot(req(
            "POST",
            "/api/v1/webhooks",
            Some(&admin),
            json!({
                "url": "https://hooks.example.org/cast",
                "format": "generic",
                "events": ["run.failed"],
                "secret": "whsec-before-rotation"
            }),
        ))
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let wh_id = json_of(created).await?["id"].as_str().unwrap().to_owned();

    let before = cast::server::database::entities::webhook::Entity::find_by_id(&wh_id)
        .one(&state.db)
        .await?
        .unwrap();
    let old_ct = before.secret_ciphertext.clone().unwrap();
    assert!(old_ct.starts_with("v1:"));

    let old_key_file = root.path().join("old.key");
    let new_key_file = root.path().join("new.key");
    std::fs::write(&old_key_file, &old_key)?;
    std::fs::write(&new_key_file, &new_key)?;
    let cfg_mut = std::sync::Arc::make_mut(&mut state.config);
    cfg_mut.secrets.key_file = Some(new_key_file);
    cfg_mut.secrets.previous_key_files = vec![old_key_file];

    let app = api::router(state.clone());
    let resp = app
        .oneshot(req(
            "POST",
            "/api/v1/secrets/rotate-key",
            Some(&admin),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_of(resp).await?;
    assert_eq!(body["rotated"], 1);

    std::sync::Arc::make_mut(&mut state.config)
        .secrets
        .previous_key_files
        .clear();

    let after = cast::server::database::entities::webhook::Entity::find_by_id(&wh_id)
        .one(&state.db)
        .await?
        .unwrap();
    let new_ct = after.secret_ciphertext.clone().unwrap();
    assert!(new_ct.starts_with("v1:"));
    assert_ne!(new_ct, old_ct);
    assert_eq!(
        cast::server::webhooks::decrypt_secret(&state, &wh_id, &new_ct).await?,
        "whsec-before-rotation"
    );
    Ok(())
}

#[tokio::test]
async fn rotate_key_upgrades_fallback_webhook_secrets() -> Result<()> {
    let (root, mut state) = setup_app(None).await?;
    let admin = issue_token(
        &state,
        "*/*",
        Permissions {
            admin: true,
            ..Default::default()
        },
    )
    .await?;

    let app = api::router(state.clone());
    let created = app
        .oneshot(req(
            "POST",
            "/api/v1/webhooks",
            Some(&admin),
            json!({
                "url": "https://hooks.example.org/fallback",
                "format": "generic",
                "events": ["run.failed"],
                "secret": "whsec-fallback-upgrade"
            }),
        ))
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let wh_id = json_of(created).await?["id"].as_str().unwrap().to_owned();

    let before = cast::server::database::entities::webhook::Entity::find_by_id(&wh_id)
        .one(&state.db)
        .await?
        .unwrap();
    let fb_ct = before.secret_ciphertext.clone().unwrap();
    assert!(fb_ct.starts_with("fb:"));

    let key_file = root.path().join("primary.key");
    std::fs::write(&key_file, "33".repeat(32))?;
    std::sync::Arc::make_mut(&mut state.config).secrets.key_file = Some(key_file);

    let app = api::router(state.clone());
    let resp = app
        .oneshot(req(
            "POST",
            "/api/v1/secrets/rotate-key",
            Some(&admin),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_of(resp).await?;
    assert_eq!(body["rotated"], 1);

    let after = cast::server::database::entities::webhook::Entity::find_by_id(&wh_id)
        .one(&state.db)
        .await?
        .unwrap();
    let v1_ct = after.secret_ciphertext.clone().unwrap();
    assert!(v1_ct.starts_with("v1:"));
    assert_eq!(
        cast::server::webhooks::decrypt_secret(&state, &wh_id, &v1_ct).await?,
        "whsec-fallback-upgrade"
    );
    Ok(())
}
