use std::{collections::BTreeMap, fs, process::Command, time::Duration};

use anyhow::Result;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
    response::Response,
};
use cast::server::{
    AppState, action_cache,
    api::router,
    cas::{self, TreeManifest},
    ci,
    config::Config,
    core::{artifacts::Artifact, jobs::JobSpec},
    database::{
        self,
        entities::{job, repo, run, token},
        migrations::Migrator,
    },
    token::{Access, Permissions},
};
use sea_orm::{ActiveModelTrait, EntityTrait, Set};
use sea_orm_migration::MigratorTrait;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn test_app(exec_enabled: bool) -> Result<(tempfile::TempDir, AppState, Router)> {
    let root = tempfile::tempdir()?;
    let secret = root.path().join("token-secret");
    fs::write(&secret, [7u8; 32])?;
    let mut config = Config::default();
    config.database.url = format!(
        "sqlite://{}?mode=rwc",
        root.path().join("exec.db").display()
    );
    config.state.path = root.path().into();
    config.build.gc_roots = root.path().join("roots");
    config.token.hs256_secret_file = Some(secret);
    config.exec.enabled = exec_enabled;
    let state = AppState::new(config).await?;
    database::add_repo(
        &state.db,
        serde_json::from_value(json!({
            "url": "https://example.org/team/project.git",
            "owner": "team",
            "name": "project"
        }))?,
        "test",
    )
    .await?;
    let router = router(state.clone());
    Ok((root, state, router))
}

async fn mint_token(state: &AppState, sub: &str, perms: Permissions) -> Result<String> {
    let (bearer, claims) = state.token_key.as_ref().unwrap().issue(
        sub.into(),
        Duration::from_secs(3600),
        Access {
            repos: BTreeMap::from([("*/*".into(), perms)]),
            exec: false,
        },
    )?;
    token::ActiveModel {
        id: Set(claims.jti),
        name: Set("test".into()),
        subject: Set(claims.sub),
        scopes: Set(serde_json::to_value(claims.access)?),
        expiry: Set(claims.exp as i64),
        issued_by: Set("test".into()),
        revoked: Set(false),
        parent_jti: Set(None),
        admin: Set(Some(claims.admin)),
    }
    .insert(&state.db)
    .await?;
    Ok(bearer)
}

fn req_json(method: &str, path: &str, token: Option<&str>, body: &Value) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost:8090")
        .header("content-type", "application/json");
    if let Some(tok) = token {
        builder = builder.header("authorization", format!("Bearer {tok}"));
    }
    builder
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap()
}

fn req_empty(method: &str, path: &str, token: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost:8090");
    if let Some(tok) = token {
        builder = builder.header("authorization", format!("Bearer {tok}"));
    }
    builder.body(Body::empty()).unwrap()
}

fn req_bytes(path: &str, token: Option<&str>, bytes: Vec<u8>) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(path)
        .header("host", "localhost:8090")
        .header("content-type", "application/octet-stream");
    if let Some(tok) = token {
        builder = builder.header("authorization", format!("Bearer {tok}"));
    }
    builder.body(Body::from(bytes)).unwrap()
}

async fn json_body(response: Response) -> Result<Value> {
    Ok(serde_json::from_slice(
        &to_bytes(response.into_body(), 1024 * 1024).await?,
    )?)
}

fn make_sample_workspace() -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    fs::create_dir_all(dir.path().join("src"))?;
    fs::write(dir.path().join(".castignore"), "ignored.tmp\ntarget/\n")?;
    fs::write(dir.path().join("ignored.tmp"), "do not upload")?;
    fs::write(
        dir.path().join(".cast.lua"),
        r#"
local cast = require("cast")
cast.job {
    name = "build",
    desc = "Build binary",
    packages = { "coreutils" },
    network = false,
    inputs = { "src/**", ".cast.lua" },
    artifacts = { "dist/**" },
    run = "mkdir -p dist && cp src/main.txt dist/out.txt",
}
cast.job {
    name = "test",
    desc = "Run test suite",
    needs = { "build" },
    packages = { "coreutils" },
    cacheable = false,
    run = "cat .cast/needs/build/dist/out.txt",
}
cast.recipe {
    name = "pkg",
    desc = "Nix package",
    attribute = "packages.x86_64-linux.default",
}
"#,
    )?;
    fs::write(dir.path().join("src/main.txt"), "hello generic builder\n")?;
    Ok(dir)
}

#[tokio::test]
async fn cas_delta_upload_missing_and_dedup() -> Result<()> {
    let (_root, state, router) = test_app(true).await?;
    let exec_tok = mint_token(
        &state,
        "alice",
        Permissions {
            exec: true,
            ..Default::default()
        },
    )
    .await?;
    let read_tok = mint_token(
        &state,
        "viewer",
        Permissions {
            read: true,
            ..Default::default()
        },
    )
    .await?;

    let ws = make_sample_workspace()?;
    let (manifest, paths) = cas::scan_local_workspace(ws.path())?;
    assert!(
        manifest.files.iter().all(|f| f.path != "ignored.tmp"),
        ".castignore must exclude ignored.tmp"
    );
    let hashes: Vec<String> = manifest.files.iter().map(|f| f.blake3.clone()).collect();
    assert!(hashes.len() >= 2);

    // Anonymous and read-only callers are rejected.
    let res = router
        .clone()
        .oneshot(req_json(
            "POST",
            "/api/v1/cas/missing",
            None,
            &json!({ "hashes": hashes }),
        ))
        .await?;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    let res = router
        .clone()
        .oneshot(req_json(
            "POST",
            "/api/v1/cas/missing",
            Some(&read_tok),
            &json!({ "hashes": hashes }),
        ))
        .await?;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // First missing query reports all blobs missing.
    let res = router
        .clone()
        .oneshot(req_json(
            "POST",
            "/api/v1/cas/missing",
            Some(&exec_tok),
            &json!({ "hashes": hashes }),
        ))
        .await?;
    assert_eq!(res.status(), StatusCode::OK);
    let body = json_body(res).await?;
    let missing: Vec<String> = serde_json::from_value(body["missing"].clone())?;
    assert_eq!(missing.len(), hashes.len());

    // Upload zstd-framed batch.
    let blobs: Vec<Vec<u8>> = missing
        .iter()
        .map(|h| fs::read(&paths[h]).unwrap())
        .collect();
    let batch = cas::encode_blob_batch(&blobs)?;
    let res = router
        .clone()
        .oneshot(req_bytes("/api/v1/cas/upload", Some(&exec_tok), batch))
        .await?;
    assert_eq!(res.status(), StatusCode::OK);
    let uploaded = json_body(res).await?;
    assert_eq!(uploaded["stored"].as_u64(), Some(missing.len() as u64));

    // Second missing query returns 0 missing blobs.
    let res = router
        .clone()
        .oneshot(req_json(
            "POST",
            "/api/v1/cas/missing",
            Some(&exec_tok),
            &json!({ "hashes": hashes }),
        ))
        .await?;
    assert_eq!(res.status(), StatusCode::OK);
    let body = json_body(res).await?;
    assert_eq!(body["missing"].as_array().unwrap().len(), 0);

    // Editing one file produces exactly one missing hash.
    fs::write(ws.path().join("src/main.txt"), "edited once\n")?;
    let (manifest2, _) = cas::scan_local_workspace(ws.path())?;
    let hashes2: Vec<String> = manifest2.files.iter().map(|f| f.blake3.clone()).collect();
    let res = router
        .clone()
        .oneshot(req_json(
            "POST",
            "/api/v1/cas/missing",
            Some(&exec_tok),
            &json!({ "hashes": hashes2 }),
        ))
        .await?;
    assert_eq!(res.status(), StatusCode::OK);
    let body = json_body(res).await?;
    assert_eq!(body["missing"].as_array().unwrap().len(), 1);
    Ok(())
}

#[tokio::test]
async fn remote_exec_auth_isolation_and_adhoc_hiding() -> Result<()> {
    let (_root, state, router) = test_app(true).await?;
    let alice = mint_token(
        &state,
        "alice",
        Permissions {
            exec: true,
            ..Default::default()
        },
    )
    .await?;
    let bob = mint_token(
        &state,
        "bob",
        Permissions {
            exec: true,
            ..Default::default()
        },
    )
    .await?;
    let reader = mint_token(
        &state,
        "reader",
        Permissions {
            read: true,
            ..Default::default()
        },
    )
    .await?;
    let admin = mint_token(
        &state,
        "root",
        Permissions {
            admin: true,
            ..Default::default()
        },
    )
    .await?;

    let ws = make_sample_workspace()?;
    let (manifest, paths) = cas::scan_local_workspace(ws.path())?;
    let blobs: Vec<Vec<u8>> = paths.values().map(|p| fs::read(p).unwrap()).collect();
    let batch = cas::encode_blob_batch(&blobs)?;
    let res = router
        .clone()
        .oneshot(req_bytes("/api/v1/cas/upload", Some(&alice), batch))
        .await?;
    assert_eq!(res.status(), StatusCode::OK);

    let payload = json!({
        "manifest": manifest,
        "targets": ["build"],
        "project_key": "demo",
        "repo_hint": "team/project",
        "event": "push",
        "only": false,
        "no_cache": false
    });

    // Reader without exec claim is forbidden.
    let res = router
        .clone()
        .oneshot(req_json("POST", "/api/v1/exec", Some(&reader), &payload))
        .await?;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // Alice triggers ad-hoc run.
    let res = router
        .clone()
        .oneshot(req_json("POST", "/api/v1/exec", Some(&alice), &payload))
        .await?;
    assert_eq!(res.status(), StatusCode::CREATED);
    let created = json_body(res).await?;
    let run_id = created["run_id"].as_str().unwrap().to_owned();
    assert_eq!(created["status"], "queued");

    // `_adhoc` repo and ad-hoc runs are hidden from public listings.
    let res = router
        .clone()
        .oneshot(req_empty("GET", "/api/v1/repos", Some(&admin)))
        .await?;
    assert_eq!(res.status(), StatusCode::OK);
    let repos = json_body(res).await?;
    assert!(
        repos
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["owner"] != "_adhoc"),
        "_adhoc internal repo must not leak into /api/v1/repos"
    );

    let res = router
        .clone()
        .oneshot(req_empty("GET", "/api/v1/runs", Some(&admin)))
        .await?;
    assert_eq!(res.status(), StatusCode::OK);
    let runs = json_body(res).await?;
    assert!(
        runs.as_array().unwrap().iter().all(|r| r["id"] != run_id),
        "ad-hoc run must not leak into /api/v1/runs"
    );

    // Cross-user isolation: anonymous and bob receive 404 on run & cancel.
    for tok in [None, Some(bob.as_str())] {
        let res = router
            .clone()
            .oneshot(req_empty("GET", &format!("/api/v1/runs/{run_id}"), tok))
            .await?;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        let res = router
            .clone()
            .oneshot(req_empty(
                "GET",
                &format!("/api/v1/runs/{run_id}/jobs"),
                tok,
            ))
            .await?;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        let res = router
            .clone()
            .oneshot(req_empty(
                "POST",
                &format!("/api/v1/runs/{run_id}/cancel"),
                tok,
            ))
            .await?;
        assert!(matches!(
            res.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
        ));
    }

    // Owner (alice) and admin can read the ad-hoc run.
    for tok in [&alice, &admin] {
        let res = router
            .clone()
            .oneshot(req_empty(
                "GET",
                &format!("/api/v1/runs/{run_id}"),
                Some(tok),
            ))
            .await?;
        assert_eq!(res.status(), StatusCode::OK);
    }

    // Owner (alice) can cancel her own ad-hoc run.
    let res = router
        .clone()
        .oneshot(req_empty(
            "POST",
            &format!("/api/v1/runs/{run_id}/cancel"),
            Some(&alice),
        ))
        .await?;
    assert_eq!(res.status(), StatusCode::NO_CONTENT);

    // When exec.enabled = false, /api/v1/exec is rejected with 403.
    let (_root2, state2, router2) = test_app(false).await?;
    let alice2 = mint_token(
        &state2,
        "alice",
        Permissions {
            exec: true,
            ..Default::default()
        },
    )
    .await?;
    let res = router2
        .clone()
        .oneshot(req_json("POST", "/api/v1/exec", Some(&alice2), &payload))
        .await?;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
async fn action_cache_roundtrip_and_invalidation() -> Result<()> {
    let (_root, state, _router) = test_app(true).await?;
    let ws = make_sample_workspace()?;
    let (manifest, _) = cas::scan_local_workspace(ws.path())?;

    let spec = JobSpec {
        name: "build".into(),
        desc: Some("Build binary".into()),
        run: "mkdir -p dist && cp src/main.txt dist/out.txt".into(),
        function: false,
        shell: None,
        auto_shell: false,
        packages: vec!["coreutils".into()],
        system: "x86_64-linux".into(),
        timeout_seconds: 600,
        needs: vec![],
        when: cast::server::core::jobs::When::Success,
        optional: false,
        artifacts: vec!["dist/**".into()],
        inputs: vec!["src/**".into()],
        cacheable: None,
        secrets: vec![],
        labels: vec![],
        features: vec![],
        network: false,
        resources: Default::default(),
        publish: None,
        concurrency: None,
        cancel: true,
        cache: None,
    };
    assert!(spec.is_action_cacheable());

    let ctx = cast::server::core::recipes::RunContext {
        event: "exec".into(),
        branch: "main".into(),
        ..Default::default()
    };
    let key1 = action_cache::compute_key(
        "adhoc:alice",
        "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-env",
        &spec,
        &manifest,
        &BTreeMap::new(),
        &BTreeMap::new(),
        &ctx,
    )?;

    // Miss before record.
    assert!(
        action_cache::lookup_and_materialize(&state, &key1, "run-2", "build")
            .await?
            .is_none()
    );

    // Seed an artifact archive and index for run-1.
    let art_dir = ci::job_artifacts(&state, "run-1", "build");
    fs::create_dir_all(&art_dir)?;
    let tar_name = cast::server::core::artifacts::file_name("build");
    fs::write(art_dir.join(&tar_name), b"synthetic-tar-bytes")?;
    let artifacts = vec![Artifact {
        name: "build".into(),
        size: 19,
        files: 1,
        nix_linked: vec![],
    }];
    fs::write(art_dir.join("index.json"), serde_json::to_vec(&artifacts)?)?;

    let mut outputs = BTreeMap::new();
    outputs.insert("bin".into(), "dist/out.txt".into());

    action_cache::record(
        &state,
        &key1,
        "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-env",
        "x86_64-linux",
        "run-1",
        "build",
        &outputs,
    )
    .await?;

    // Hit for run-2 restores both artifact tar and outputs JSON.
    let hit = action_cache::lookup_and_materialize(&state, &key1, "run-2", "build")
        .await?
        .expect("expected Action Cache hit");
    assert_eq!(
        hit.outputs.get("bin").map(String::as_str),
        Some("dist/out.txt")
    );
    assert_eq!(hit.artifacts.len(), 1);
    assert_eq!(
        fs::read(ci::job_artifacts(&state, "run-2", "build").join(&tar_name))?,
        b"synthetic-tar-bytes"
    );

    // Changing an input file invalidates the action key.
    fs::write(ws.path().join("src/main.txt"), "mutated content\n")?;
    let (manifest2, _) = cas::scan_local_workspace(ws.path())?;
    let key2 = action_cache::compute_key(
        "adhoc:alice",
        "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-env",
        &spec,
        &manifest2,
        &BTreeMap::new(),
        &BTreeMap::new(),
        &ctx,
    )?;
    assert_ne!(key1, key2);
    assert!(
        action_cache::lookup_and_materialize(&state, &key2, "run-3", "build")
            .await?
            .is_none()
    );

    // Unrelated file change does NOT invalidate key when inputs = ["src/**"].
    let mut manifest3 = TreeManifest {
        files: manifest.files.clone(),
        symlinks: manifest.symlinks.clone(),
    };
    manifest3.files.push(cas::ManifestFile {
        path: "README.md".into(),
        blake3: blake3::hash(b"docs").to_hex().to_string(),
        size: 4,
        mode: 0o644,
    });
    manifest3.normalize_and_validate()?;
    let key3 = action_cache::compute_key(
        "adhoc:alice",
        "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-env",
        &spec,
        &manifest3,
        &BTreeMap::new(),
        &BTreeMap::new(),
        &ctx,
    )?;
    assert_eq!(key1, key3);

    // GC with 0-byte limit evicts entries cleanly.
    let removed = action_cache::gc(&state.db, Duration::from_secs(3600), 1).await?;
    assert_eq!(removed, 1);
    Ok(())
}

#[tokio::test]
async fn nar_tar_endpoint_streams_store_output_safely() -> Result<()> {
    let (_root, state, router) = test_app(true).await?;
    let out_dir = tempfile::tempdir()?;
    fs::write(out_dir.path().join("evil"), b"outside nix store")?;

    let repos = repo::Entity::find().all(&state.db).await?;
    let repo_id = repos[0].id.clone();
    let now = database::now();
    let run_id = "run-nar-test".to_owned();
    let bad_job_id = "job-nar-bad".to_owned();

    run::ActiveModel {
        id: Set(run_id.clone()),
        repo_id: Set(repo_id),
        branch: Set("main".into()),
        commit: Set("a".repeat(40)),
        tree_hash: Set(None),
        status: Set("succeeded".into()),
        priority: Set(0),
        config: Set(json!({})),
        eval_log_id: Set(None),
        error: Set(None),
        created_at: Set(now),
        started_at: Set(Some(now)),
        finished_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(&state.db)
    .await?;

    // Output outside /nix/store must be rejected with 404.
    job::ActiveModel {
        id: Set(bad_job_id.clone()),
        run_id: Set(run_id.clone()),
        attr: Set("pkg::bad".into()),
        system: Set("x86_64-linux".into()),
        drv_path: Set("/nix/store/fake.drv".into()),
        status: Set("succeeded".into()),
        builder: Set(Some("local".into())),
        cache_status: Set("none".into()),
        outputs: Set(json!({ "out": out_dir.path().to_string_lossy() })),
        log_id: Set(None),
        error: Set(None),
        attempts: Set(1),
        started_at: Set(Some(now)),
        finished_at: Set(Some(now)),
    }
    .insert(&state.db)
    .await?;

    let reader = mint_token(
        &state,
        "reader",
        Permissions {
            read: true,
            ..Default::default()
        },
    )
    .await?;

    // Anonymous caller is rejected with 401.
    let res = router
        .clone()
        .oneshot(req_empty(
            "GET",
            &format!("/api/v1/jobs/{bad_job_id}/nar?format=tar"),
            None,
        ))
        .await?;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    // Authorized reader receives 404 for output outside /nix/store.
    let res = router
        .clone()
        .oneshot(req_empty(
            "GET",
            &format!("/api/v1/jobs/{bad_job_id}/nar?format=tar"),
            Some(&reader),
        ))
        .await?;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    // Find a small regular file in /nix/store (if available on this host) and stream it as tar.
    if let Ok(entries) = fs::read_dir("/nix/store")
        && let Some(store_file) = entries
            .flatten()
            .map(|e| e.path())
            .find(|p| p.is_file() && p.metadata().is_ok_and(|m| m.len() > 0 && m.len() < 65_536))
    {
        let good_job_id = "job-nar-good".to_owned();
        let expected_bytes = fs::read(&store_file)?;
        let expected_name = store_file.file_name().unwrap().to_os_string();
        job::ActiveModel {
            id: Set(good_job_id.clone()),
            run_id: Set(run_id),
            attr: Set("pkg::good".into()),
            system: Set("x86_64-linux".into()),
            drv_path: Set("/nix/store/fake.drv".into()),
            status: Set("succeeded".into()),
            builder: Set(Some("local".into())),
            cache_status: Set("none".into()),
            outputs: Set(json!([store_file.to_string_lossy()])),
            log_id: Set(None),
            error: Set(None),
            attempts: Set(1),
            started_at: Set(Some(now)),
            finished_at: Set(Some(now)),
        }
        .insert(&state.db)
        .await?;

        let res = router
            .clone()
            .oneshot(req_empty(
                "GET",
                &format!("/api/v1/jobs/{good_job_id}/nar?format=tar"),
                Some(&reader),
            ))
            .await?;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()["content-type"], "application/x-tar");
        let tar_bytes = to_bytes(res.into_body(), 1024 * 1024).await?;
        let mut archive = tar::Archive::new(tar_bytes.as_ref());
        let extracted = tempfile::tempdir()?;
        archive.unpack(extracted.path())?;
        assert_eq!(
            fs::read(extracted.path().join(expected_name))?,
            expected_bytes
        );
    }
    Ok(())
}

#[test]
fn cli_exec_list_json_on_non_git_project() -> Result<()> {
    let ws = make_sample_workspace()?;
    let output = Command::new(env!("CARGO_BIN_EXE_cast"))
        .current_dir(ws.path())
        .args(["run", "exec", "--list", "--json"])
        .output()?;
    assert!(
        output.status.success(),
        "cast exec --list --json failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let list: Value = serde_json::from_slice(&output.stdout)?;
    let arr = list.as_array().expect("expected JSON array");
    assert_eq!(arr.len(), 3);

    let build = arr.iter().find(|t| t["name"] == "build").unwrap();
    assert_eq!(build["kind"], "job");
    assert_eq!(build["desc"], "Build binary");
    assert_eq!(build["cacheable"], true);
    assert_eq!(build["inputs"], json!(["src/**", ".cast.lua"]));
    assert_eq!(build["artifacts"], json!(["dist/**"]));

    let test_job = arr.iter().find(|t| t["name"] == "test").unwrap();
    assert_eq!(test_job["kind"], "job");
    assert_eq!(test_job["cacheable"], false);
    assert_eq!(test_job["needs"], json!(["build"]));

    let pkg = arr.iter().find(|t| t["name"] == "pkg").unwrap();
    assert_eq!(pkg["kind"], "recipe");
    assert_eq!(pkg["desc"], "Nix package");

    let human = Command::new(env!("CARGO_BIN_EXE_cast"))
        .current_dir(ws.path())
        .args(["run", "exec", "--list"])
        .output()?;
    assert!(human.status.success());
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.contains("Build binary"));
    assert!(stdout.contains("Nix package"));
    Ok(())
}

#[tokio::test]
async fn migration_m0026_generic_exec_down_and_up() -> Result<()> {
    let root = tempfile::tempdir()?;
    let url = format!("sqlite://{}?mode=rwc", root.path().join("mig.db").display());
    let db = database::connect(&url).await?;
    Migrator::down(&db, Some(1)).await?;
    Migrator::up(&db, None).await?;
    // Verify tables are usable after rollback + re-apply.
    assert!(
        cast::server::database::entities::cas_blob::Entity::find()
            .all(&db)
            .await?
            .is_empty()
    );
    assert!(
        cast::server::database::entities::adhoc_run::Entity::find()
            .all(&db)
            .await?
            .is_empty()
    );
    assert!(
        cast::server::database::entities::action_cache::Entity::find()
            .all(&db)
            .await?
            .is_empty()
    );
    Ok(())
}

#[test]
fn lua_job_publish_field_parses_and_validates() -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join(".cast.lua"),
        r#"
local cast = require("cast")
cast.job {
    name = "release-bin",
    packages = { "coreutils" },
    artifacts = { "dist/**" },
    publish = {
        cache = "releases",
        kind = "release",
        platform = "x86_64-linux",
        latest = true,
    },
    run = "mkdir -p dist && echo hi > dist/app",
}
"#,
    )?;
    let cfg = cast::server::core::recipes::evaluate(
        dir.path(),
        ".cast.lua",
        &Default::default(),
        &Default::default(),
    )
    .config()?;
    let jobs = cfg.jobs.unwrap();
    assert_eq!(jobs.len(), 1);
    let pub_cfg = jobs[0].publish.as_ref().expect("publish config parsed");
    assert_eq!(pub_cfg.cache, "releases");
    assert_eq!(pub_cfg.kind, "release");
    assert_eq!(pub_cfg.platform.as_deref(), Some("x86_64-linux"));
    assert!(pub_cfg.latest);
    assert!(!pub_cfg.allow_nix_linked);
    Ok(())
}

#[tokio::test]
async fn adhoc_isolation_attempts_feed_reuse_priority_secrets_and_exec_scope() -> Result<()> {
    use cast::server::database::entities::{
        adhoc_run, build_attempt, build_observation, feed as feed_entity,
    };
    use sea_orm::{ActiveValue::NotSet, ColumnTrait, QueryFilter};

    let (_root, state, router) = test_app(true).await?;
    let alice = mint_token(
        &state,
        "alice",
        Permissions {
            exec: true,
            ..Default::default()
        },
    )
    .await?;
    let bob = mint_token(
        &state,
        "bob",
        Permissions {
            exec: true,
            ..Default::default()
        },
    )
    .await?;
    let admin = mint_token(
        &state,
        "root",
        Permissions {
            admin: true,
            ..Default::default()
        },
    )
    .await?;
    let (single_repo_exec, _) = state.token_key.as_ref().unwrap().issue(
        "scoped".into(),
        Duration::from_secs(3600),
        Access {
            repos: BTreeMap::from([(
                "team/project".into(),
                Permissions {
                    exec: true,
                    ..Default::default()
                },
            )]),
            exec: false,
        },
    )?;
    let (other_reader, _) = state.token_key.as_ref().unwrap().issue(
        "other-reader".into(),
        Duration::from_secs(3600),
        Access {
            repos: BTreeMap::from([(
                "other/*".into(),
                Permissions {
                    read: true,
                    ..Default::default()
                },
            )]),
            exec: false,
        },
    )?;

    let ws = make_sample_workspace()?;
    let (manifest, paths) = cas::scan_local_workspace(ws.path())?;
    let blobs: Vec<Vec<u8>> = paths.values().map(|p| fs::read(p).unwrap()).collect();
    let batch = cas::encode_blob_batch(&blobs)?;
    assert_eq!(
        router
            .clone()
            .oneshot(req_bytes("/api/v1/cas/upload", Some(&alice), batch))
            .await?
            .status(),
        StatusCode::OK
    );

    // Single-repo exec token cannot run global exec without repo_hint, but can with matching repo_hint.
    let no_hint_payload = json!({
        "manifest": manifest,
        "targets": ["build"],
    });
    assert_eq!(
        router
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/v1/exec",
                Some(&single_repo_exec),
                &no_hint_payload
            ))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let hint_payload = json!({
        "manifest": manifest,
        "targets": ["build"],
        "repo_hint": "team/project",
        "secrets": { "VALID_KEY": "value" },
    });
    assert_eq!(
        router
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/v1/exec",
                Some(&single_repo_exec),
                &hint_payload
            ))
            .await?
            .status(),
        StatusCode::CREATED
    );

    // Ephemeral secret validation rejects bad names, >32 entries, and >64 KiB values.
    let bad_name_payload = json!({
        "manifest": manifest,
        "targets": ["build"],
        "repo_hint": "team/project",
        "secrets": { "lowercase": "x" },
    });
    assert_eq!(
        router
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/v1/exec",
                Some(&alice),
                &bad_name_payload
            ))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let mut too_many = serde_json::Map::new();
    for i in 0..33 {
        too_many.insert(format!("KEY_{i}"), json!("v"));
    }
    let too_many_payload = json!({
        "manifest": manifest,
        "targets": ["build"],
        "repo_hint": "team/project",
        "secrets": too_many,
    });
    assert_eq!(
        router
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/v1/exec",
                Some(&alice),
                &too_many_payload
            ))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let huge_secret_payload = json!({
        "manifest": manifest,
        "targets": ["build"],
        "repo_hint": "team/project",
        "secrets": { "BIG": "x".repeat(64 * 1024 + 1) },
    });
    assert_eq!(
        router
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/v1/exec",
                Some(&alice),
                &huge_secret_payload
            ))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );

    // Alice creates an ad-hoc run; verify expires_at is in milliseconds.
    let before = database::now();
    let created = router
        .clone()
        .oneshot(req_json(
            "POST",
            "/api/v1/exec",
            Some(&alice),
            &hint_payload,
        ))
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let run_id = json_body(created).await?["run_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let adhoc_row = adhoc_run::Entity::find_by_id(&run_id)
        .one(&state.db)
        .await?
        .unwrap();
    let expected_ms = state.config.exec.adhoc_age.as_millis() as i64;
    assert!(
        adhoc_row.expires_at >= before + expected_ms - 5_000,
        "expires_at should use milliseconds"
    );

    // `_adhoc/exec` endpoints and badge return 404 even to admin.
    for path in [
        "/api/v1/repos/_adhoc/exec",
        "/api/v1/repos/_adhoc/exec/runs",
        "/badge/_adhoc/exec.svg",
    ] {
        assert_eq!(
            router
                .clone()
                .oneshot(req_empty("GET", path, Some(&admin)))
                .await?
                .status(),
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }

    // Priority change on ad-hoc run: 403 for owner Alice, 404 for Bob, 200 for admin.
    let prio_path = format!("/api/v1/runs/{run_id}/priority");
    assert_eq!(
        router
            .clone()
            .oneshot(req_json(
                "POST",
                &prio_path,
                Some(&alice),
                &json!({"priority": 50})
            ))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        router
            .clone()
            .oneshot(req_json(
                "POST",
                &prio_path,
                Some(&bob),
                &json!({"priority": 50})
            ))
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        router
            .clone()
            .oneshot(req_json(
                "POST",
                &prio_path,
                Some(&admin),
                &json!({"priority": 50})
            ))
            .await?
            .status(),
        StatusCode::OK
    );

    // Attempts & observations on ad-hoc jobs enforce owner/admin isolation.
    let job_id = "adhoc-job-1".to_owned();
    let attempt_id = "adhoc-attempt-1".to_owned();
    let now = database::now();
    job::ActiveModel {
        id: Set(job_id.clone()),
        run_id: Set(run_id.clone()),
        attr: Set("pkg::a".into()),
        system: Set("x86_64-linux".into()),
        drv_path: Set(format!("/nix/store/{}-a.drv", "0".repeat(32))),
        outputs: Set(json!({})),
        cache_status: Set("notBuilt".into()),
        status: Set("failed".into()),
        builder: Set(None),
        started_at: Set(Some(now)),
        finished_at: Set(Some(now)),
        log_id: Set(None),
        error: Set(Some(
            "nix build exited with exit status: 100: deterministic error".into(),
        )),
        attempts: Set(1),
    }
    .insert(&state.db)
    .await?;
    build_attempt::ActiveModel {
        id: Set(attempt_id.clone()),
        job_id: Set(job_id.clone()),
        log_id: Set("log-1".into()),
        ordinal: Set(1),
        mode: Set("build".into()),
        status: Set("failed".into()),
        started_at: Set(now),
        finished_at: Set(Some(now)),
        dispatch: Set(json!({})),
        observations_complete: Set(true),
        error: Set(None),
    }
    .insert(&state.db)
    .await?;
    build_observation::ActiveModel {
        id: Set("adhoc-obs-1".into()),
        attempt_id: Set(attempt_id.clone()),
        sequence: Set(1),
        observed_at: Set(now),
        kind: Set("note".into()),
        derivation: Set(format!("/nix/store/{}-a.drv", "0".repeat(32))),
        endpoint: Set(None),
        authorized: Set(true),
        evidence: Set(json!({"secret": "private"})),
    }
    .insert(&state.db)
    .await?;

    for path in [
        format!("/api/v1/jobs/{job_id}/attempts"),
        format!("/api/v1/attempts/{attempt_id}/observations"),
    ] {
        assert_eq!(
            router
                .clone()
                .oneshot(req_empty("GET", &path, None))
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            router
                .clone()
                .oneshot(req_empty("GET", &path, Some(&bob)))
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            router
                .clone()
                .oneshot(req_empty("GET", &path, Some(&alice)))
                .await?
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            router
                .clone()
                .oneshot(req_empty("GET", &path, Some(&admin)))
                .await?
                .status(),
            StatusCode::OK
        );
    }

    // Feed never records ad-hoc events and filters out any existing `_adhoc` rows defensively.
    cast::server::feed::append_run(&state, &run_id).await?;
    assert!(
        feed_entity::Entity::find()
            .filter(feed_entity::Column::RepoId.eq("_adhoc"))
            .all(&state.db)
            .await?
            .is_empty()
    );
    feed_entity::Entity::insert(feed_entity::ActiveModel {
        seq: NotSet,
        repo_id: Set("_adhoc".into()),
        run_id: Set(Some(run_id.clone())),
        kind: Set("run.created".into()),
        data: Set(json!({})),
        created_at: Set(now),
    })
    .exec(&state.db)
    .await?;
    let feed_resp = router
        .clone()
        .oneshot(req_empty("GET", "/api/v1/feed", Some(&admin)))
        .await?;
    assert_eq!(feed_resp.status(), StatusCode::OK);
    let feed_json = json_body(feed_resp).await?;
    assert!(
        feed_json["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["repo"] != "_adhoc/exec")
    );

    // Cross-run failure reuse is disabled for ad-hoc runs.
    let run1 = run::Entity::find_by_id(&run_id)
        .one(&state.db)
        .await?
        .unwrap();
    let run2 = run::ActiveModel {
        id: Set("adhoc-run-2".into()),
        repo_id: Set("_adhoc".into()),
        branch: Set("adhoc/adhoc-run-2".into()),
        commit: Set(run1.commit.clone()),
        tree_hash: Set(run1.tree_hash.clone()),
        status: Set("building".into()),
        priority: Set(10),
        created_at: Set(now + 1),
        started_at: Set(Some(now + 1)),
        finished_at: Set(None),
        eval_log_id: Set(None),
        config: Set(json!({})),
        error: Set(None),
        ..Default::default()
    }
    .insert(&state.db)
    .await?;
    let job2 = job::ActiveModel {
        id: Set("adhoc-job-2".into()),
        run_id: Set(run2.id.clone()),
        attr: Set("pkg::a".into()),
        system: Set("x86_64-linux".into()),
        drv_path: Set(format!("/nix/store/{}-a.drv", "0".repeat(32))),
        outputs: Set(json!({})),
        cache_status: Set("notBuilt".into()),
        status: Set("building".into()),
        builder: Set(None),
        started_at: Set(Some(now + 1)),
        finished_at: Set(None),
        log_id: Set(None),
        error: Set(None),
        attempts: Set(0),
    }
    .insert(&state.db)
    .await?;
    assert!(matches!(
        cast::server::reuse::lookup(&state, &run2, &job2).await?,
        cast::server::reuse::Candidate::None
    ));

    // Non-adhoc job `/nar` rejects signed-in users lacking Permission::Read on that repo.
    let repo_row = database::find_repo(&state.db, "team", "project")
        .await?
        .unwrap();
    let ci_run = run::ActiveModel {
        id: Set("ci-private-run".into()),
        repo_id: Set(repo_row.id.clone()),
        branch: Set("main".into()),
        commit: Set("b".repeat(40)),
        tree_hash: Set(None),
        status: Set("succeeded".into()),
        priority: Set(0),
        created_at: Set(now),
        started_at: Set(Some(now)),
        finished_at: Set(Some(now)),
        eval_log_id: Set(None),
        config: Set(json!({})),
        error: Set(None),
        ..Default::default()
    }
    .insert(&state.db)
    .await?;
    job::ActiveModel {
        id: Set("ci-private-job".into()),
        run_id: Set(ci_run.id),
        attr: Set("pkg::out".into()),
        system: Set("x86_64-linux".into()),
        drv_path: Set(format!("/nix/store/{}-p.drv", "1".repeat(32))),
        outputs: Set(json!([format!("/nix/store/{}-p", "1".repeat(32))])),
        cache_status: Set("local".into()),
        status: Set("succeeded".into()),
        builder: Set(None),
        started_at: Set(Some(now)),
        finished_at: Set(Some(now)),
        log_id: Set(None),
        error: Set(None),
        attempts: Set(1),
    }
    .insert(&state.db)
    .await?;
    assert_eq!(
        router
            .clone()
            .oneshot(req_empty(
                "GET",
                "/api/v1/jobs/ci-private-job/nar?format=tar",
                Some(&other_reader),
            ))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );

    // `disallowed_caches` includes `job.publish.cache`.
    let cfg = cast::server::core::repo_config::RepoConfig {
        jobs: Some(vec![JobSpec::from_lua(
            &Value::Null,
            &json!({
                "name": "rel",
                "run": "echo hi",
                "publish": { "cache": "forbidden-cache", "kind": "release" },
            }),
            "x86_64-linux",
        )?]),
        ..Default::default()
    };
    let disallowed =
        cast::server::publishing::disallowed_caches(&state, &repo_row.id, &cfg).await?;
    assert!(disallowed.contains(&"forbidden-cache".to_owned()));
    Ok(())
}

#[tokio::test]
async fn publish_job_artifacts_uses_event_tag_streams_and_rejects_duplicate_basenames() -> Result<()>
{
    use axum::{
        body::to_bytes,
        extract::{Path as AxumPath, State},
        http::HeaderMap,
        routing::{post, put},
    };
    use std::sync::{Arc, Mutex};

    type UploadLog = Arc<Mutex<Vec<(String, Vec<u8>)>>>;
    let uploaded: UploadLog = Arc::new(Mutex::new(Vec::new()));
    let uploaded_put = uploaded.clone();
    let mock = Router::new()
        .route(
            "/_api/v1/blobs/missing",
            post(|| async { axum::Json(json!({ "missing": ["x"] })) }),
        )
        .route(
            "/{*rest}",
            put(
                move |State(store): State<UploadLog>,
                      AxumPath(rest): AxumPath<String>,
                      _headers: HeaderMap,
                      body: Body| async move {
                    let bytes = to_bytes(body, 1024 * 1024).await.unwrap().to_vec();
                    store.lock().unwrap().push((rest, bytes));
                    StatusCode::OK
                },
            ),
        )
        .with_state(uploaded_put);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let bank_url = url::Url::parse(&format!("http://{}/", listener.local_addr()?))?;
    let server = tokio::spawn(async move {
        axum::serve(listener, mock).await.unwrap();
    });

    let root = tempfile::tempdir()?;
    let bank_token_path = root.path().join("bank-token");
    fs::write(&bank_token_path, "bank-secret\n")?;
    let mut config = Config::default();
    config.database.url = "sqlite::memory:".into();
    config.state.path = root.path().into();
    config.build.gc_roots = root.path().join("roots");
    config.publish.bank_endpoint = Some(bank_url);
    config.publish.bank_token_file = Some(bank_token_path);
    config.publish.default_cache = "releases".into();
    let state = AppState::new(config).await?;
    let repo_row = database::add_repo(
        &state.db,
        serde_json::from_value(json!({
            "url": "https://example.org/team/project.git",
            "owner": "team",
            "name": "project"
        }))?,
        "test",
    )
    .await?;

    let now = database::now();
    let parent = run::ActiveModel {
        id: Set("tag-pub-run".into()),
        repo_id: Set(repo_row.id.clone()),
        branch: Set("main".into()),
        commit: Set("c".repeat(40)),
        tree_hash: Set(None),
        status: Set("building".into()),
        priority: Set(0),
        created_at: Set(now),
        started_at: Set(Some(now)),
        finished_at: Set(None),
        eval_log_id: Set(None),
        config: Set(json!({})),
        error: Set(None),
        ..Default::default()
    }
    .insert(&state.db)
    .await?;
    let event: cast::server::rules::Event = serde_json::from_value(json!({
        "key": "tag-v1",
        "kind": "tag",
        "tag": "refs/tags/v1.2.3",
        "manual": false,
        "source": "lua",
        "policy_commit": "c".repeat(40),
        "fallback": null,
        "changed_files": []
    }))?;
    cast::server::rules::record(&state.db, &parent.id, &event).await?;

    let spec = JobSpec::from_lua(
        &Value::Null,
        &json!({
            "name": "release",
            "run": "true",
            "publish": { "cache": "releases", "kind": "release", "latest": true }
        }),
        "x86_64-linux",
    )?;

    // Build an artifact tar with one regular file and verify release URL uses stripped tag `v1.2.3`.
    let art_dir = ci::job_artifacts(&state, &parent.id, "release");
    fs::create_dir_all(&art_dir)?;
    let tar_path = ci::artifact_file(&state, &parent.id, "release", "release");
    {
        let mut builder = tar::Builder::new(fs::File::create(&tar_path)?);
        let mut hdr = tar::Header::new_gnu();
        hdr.set_entry_type(tar::EntryType::Regular);
        hdr.set_size(5);
        hdr.set_mode(0o755);
        hdr.set_cksum();
        builder.append_data(&mut hdr, "dist/app", &b"hello"[..])?;
        builder.finish()?;
    }
    let idx = vec![Artifact {
        name: "release".into(),
        size: fs::metadata(&tar_path)?.len(),
        files: 1,
        nix_linked: vec![],
    }];
    fs::write(art_dir.join("index.json"), serde_json::to_vec(&idx)?)?;

    cast::server::publishing::publish_job_artifacts(&state, &parent, &spec).await?;
    {
        let items = uploaded.lock().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].0, "releases/releases/team/project/v1.2.3/app");
        assert_eq!(items[0].1, b"hello");
        assert_eq!(items[1].0, "releases/releases/team/project/-/refs/latest");
    }

    // Duplicate flattened basenames (`a/app` and `b/app`) must be rejected.
    {
        let mut builder = tar::Builder::new(fs::File::create(&tar_path)?);
        for rel in ["a/app", "b/app"] {
            let mut hdr = tar::Header::new_gnu();
            hdr.set_entry_type(tar::EntryType::Regular);
            hdr.set_size(2);
            hdr.set_mode(0o644);
            hdr.set_cksum();
            builder.append_data(&mut hdr, rel, &b"hi"[..])?;
        }
        builder.finish()?;
    }
    let err = cast::server::publishing::publish_job_artifacts(&state, &parent, &spec)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("duplicate flattened artifact filename"));

    server.abort();
    Ok(())
}

#[tokio::test]
async fn adhoc_control_enforces_exec_scope_and_enabled_flag_and_protects_adhoc_repo() -> Result<()>
{
    let (_root, state, app) = test_app(true).await?;
    let alice_exec = mint_token(
        &state,
        "alice",
        Permissions {
            exec: true,
            ..Default::default()
        },
    )
    .await?;
    let alice_read = mint_token(
        &state,
        "alice",
        Permissions {
            read: true,
            ..Default::default()
        },
    )
    .await?;
    let alice_trigger = mint_token(
        &state,
        "alice",
        Permissions {
            trigger: true,
            ..Default::default()
        },
    )
    .await?;
    let alice_control = mint_token(
        &state,
        "alice",
        Permissions {
            control: true,
            ..Default::default()
        },
    )
    .await?;
    let admin = mint_token(
        &state,
        "root",
        Permissions {
            admin: true,
            ..Default::default()
        },
    )
    .await?;

    let ws = make_sample_workspace()?;
    let (manifest, paths) = cas::scan_local_workspace(ws.path())?;
    let blobs: Vec<Vec<u8>> = paths.values().map(|p| fs::read(p).unwrap()).collect();
    let batch = cas::encode_blob_batch(&blobs)?;
    assert_eq!(
        app.clone()
            .oneshot(req_bytes("/api/v1/cas/upload", Some(&alice_exec), batch))
            .await?
            .status(),
        StatusCode::OK
    );

    let res = app
        .clone()
        .oneshot(req_json(
            "POST",
            "/api/v1/exec",
            Some(&alice_exec),
            &json!({
                "manifest": manifest,
                "targets": ["build"],
                "project_key": "demo",
                "repo_hint": "team/project",
            }),
        ))
        .await?;
    assert_eq!(res.status(), StatusCode::CREATED);
    let run_id = json_body(res).await?["run_id"].as_str().unwrap().to_owned();

    // Read-only and trigger-only tokens for the same subject must not cancel or restart ad-hoc runs.
    for tok in [&alice_read, &alice_trigger] {
        assert_eq!(
            app.clone()
                .oneshot(req_empty(
                    "POST",
                    &format!("/api/v1/runs/{run_id}/cancel"),
                    Some(tok)
                ))
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(req_empty(
                    "POST",
                    &format!("/api/v1/runs/{run_id}/restart"),
                    Some(tok)
                ))
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
    }

    // `*/*` control-only token may cancel, but cannot restart without exec permission.
    assert_eq!(
        app.clone()
            .oneshot(req_empty(
                "POST",
                &format!("/api/v1/runs/{run_id}/cancel"),
                Some(&alice_control),
            ))
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        app.clone()
            .oneshot(req_empty(
                "POST",
                &format!("/api/v1/runs/{run_id}/restart"),
                Some(&alice_control),
            ))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );

    // Seed an interrupted job on the ad-hoc run and verify disabled exec blocks restart and restart_job.
    let job_id = "adhoc-interrupted-job";
    job::ActiveModel {
        id: Set(job_id.into()),
        run_id: Set(run_id.clone()),
        attr: Set("@job::build".into()),
        system: Set("x86_64-linux".into()),
        drv_path: Set(String::new()),
        outputs: Set(Value::Null),
        cache_status: Set("notBuilt".into()),
        status: Set("interrupted".into()),
        builder: Set(None),
        started_at: Set(None),
        finished_at: Set(None),
        log_id: Set(None),
        error: Set(None),
        attempts: Set(0),
    }
    .insert(&state.db)
    .await?;

    let mut disabled_state = state.clone();
    std::sync::Arc::make_mut(&mut disabled_state.config)
        .exec
        .enabled = false;
    let disabled_app = router(disabled_state);
    assert_eq!(
        disabled_app
            .clone()
            .oneshot(req_empty(
                "POST",
                &format!("/api/v1/runs/{run_id}/restart"),
                Some(&alice_exec),
            ))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        disabled_app
            .oneshot(req_empty(
                "POST",
                &format!("/api/v1/jobs/{job_id}/restart"),
                Some(&alice_exec),
            ))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );

    // `_adhoc` owner cannot be registered or mutated via repo endpoints.
    assert_eq!(
        app.clone()
            .oneshot(req_json(
                "POST",
                "/api/v1/repos",
                Some(&admin),
                &json!({
                    "url": "https://example.org/_adhoc/fake.git",
                    "owner": "_adhoc",
                    "name": "fake"
                }),
            ))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    for (method, path, body) in [
        ("DELETE", "/api/v1/repos/_adhoc/exec", None),
        (
            "PATCH",
            "/api/v1/repos/_adhoc/exec",
            Some(json!({"enabled": true})),
        ),
        ("POST", "/api/v1/repos/_adhoc/exec/trigger", None),
        ("GET", "/api/v1/repos/_adhoc/exec/settings", None),
        ("PUT", "/api/v1/repos/_adhoc/exec/settings", Some(json!({}))),
        ("GET", "/api/v1/repos/_adhoc/exec/secrets", None),
        ("GET", "/api/v1/repos/_adhoc/exec/caches", None),
        (
            "PUT",
            "/api/v1/repos/_adhoc/exec/caches",
            Some(json!({"caches": ["packages"]})),
        ),
        (
            "POST",
            "/api/v1/repos/_adhoc/exec/triggers",
            Some(json!({"kind": "push", "ref": "refs/heads/main", "commit": "a".repeat(40)})),
        ),
    ] {
        let req = match body {
            Some(val) => req_json(method, path, Some(&admin), &val),
            None => req_empty(method, path, Some(&admin)),
        };
        assert_eq!(
            app.clone().oneshot(req).await?.status(),
            StatusCode::NOT_FOUND,
            "{method} {path}"
        );
    }

    // Action cache upsert replaces existing key cleanly on concurrent/repeated record.
    let art_dir = ci::job_artifacts(&state, "upsert-run", "build");
    fs::create_dir_all(&art_dir)?;
    let tar_name = cast::server::core::artifacts::file_name("build");
    fs::write(art_dir.join(&tar_name), b"v1")?;
    fs::write(
        art_dir.join("index.json"),
        serde_json::to_vec(&vec![Artifact {
            name: "build".into(),
            size: 2,
            files: 1,
            nix_linked: vec![],
        }])?,
    )?;
    let mut out1 = BTreeMap::new();
    out1.insert("k".into(), "v1".into());
    action_cache::record(
        &state,
        "upsert-key",
        "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-env",
        "x86_64-linux",
        "upsert-run",
        "build",
        &out1,
    )
    .await?;

    fs::write(art_dir.join(&tar_name), b"v2-updated")?;
    let mut out2 = BTreeMap::new();
    out2.insert("k".into(), "v2".into());
    action_cache::record(
        &state,
        "upsert-key",
        "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-env",
        "x86_64-linux",
        "upsert-run",
        "build",
        &out2,
    )
    .await?;
    let hit = action_cache::lookup_and_materialize(&state, "upsert-key", "upsert-hit", "build")
        .await?
        .expect("cache hit");
    assert_eq!(hit.outputs.get("k").map(String::as_str), Some("v2"));
    assert_eq!(
        fs::read(ci::job_artifacts(&state, "upsert-hit", "build").join(&tar_name))?,
        b"v2-updated"
    );
    Ok(())
}

#[tokio::test]
async fn inline_exec_validation_builder_pinning_and_auto_system() -> Result<()> {
    use cast::server::{
        api::InlineExecSpec,
        core::{
            builder::Builder,
            worker::{ExecutionMode, ProbeRequest, WorkerProfile},
        },
        database::entities::{adhoc_run, builder, worker_jobs, worker_policy},
    };
    use sea_orm::{ColumnTrait, IntoActiveModel, QueryFilter};

    let root = tempfile::tempdir()?;
    let secret = root.path().join("token-secret");
    fs::write(&secret, [7u8; 32])?;
    let ssh_key = root.path().join("ssh-key");
    fs::write(&ssh_key, "fixture credential")?;
    let mut config = Config::default();
    config.database.url = format!(
        "sqlite://{}?mode=rwc",
        root.path().join("inline-exec.db").display()
    );
    config.state.path = root.path().into();
    config.build.gc_roots = root.path().join("roots");
    config.build.ssh_key_runtime_dir = root.path().join("ssh");
    config.build.ssh_key_file = Some(ssh_key);
    config.build.probe_expression = Some(root.path().join("probe.nix"));
    config.token.hs256_secret_file = Some(secret);
    config.exec.enabled = true;
    let state = AppState::new(config).await?;
    let app = router(state.clone());
    let admin = mint_token(
        &state,
        "admin-user",
        Permissions {
            admin: true,
            ..Default::default()
        },
    )
    .await?;
    let (alice, alice_claims) = state.token_key.as_ref().unwrap().issue(
        "alice".into(),
        Duration::from_secs(3600),
        Access {
            repos: BTreeMap::new(),
            exec: true,
        },
    )?;
    token::ActiveModel {
        id: Set(alice_claims.jti),
        name: Set("test-global-exec".into()),
        subject: Set(alice_claims.sub),
        scopes: Set(serde_json::to_value(alice_claims.access)?),
        expiry: Set(alice_claims.exp as i64),
        issued_by: Set("test".into()),
        revoked: Set(false),
        parent_jti: Set(None),
        admin: Set(Some(alice_claims.admin)),
    }
    .insert(&state.db)
    .await?;

    let ws = tempfile::tempdir()?;
    fs::write(ws.path().join("hello.txt"), "hi")?;
    let (manifest, by_hash) = cas::scan_local_workspace(ws.path())?;
    let blobs: Vec<Vec<u8>> = by_hash
        .values()
        .map(|p| fs::read(p).map_err(Into::into))
        .collect::<Result<_>>()?;
    let encoded = cas::encode_blob_batch(&blobs)?;
    assert_eq!(
        app.clone()
            .oneshot(req_bytes("/api/v1/cas/upload", Some(&alice), encoded))
            .await?
            .status(),
        StatusCode::OK
    );

    assert_eq!(
        app.clone()
            .oneshot(req_json(
                "POST",
                "/api/v1/exec",
                Some(&alice),
                &json!({ "manifest": manifest }),
            ))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );

    assert_eq!(
        app.clone()
            .oneshot(req_json(
                "POST",
                "/api/v1/exec",
                Some(&alice),
                &json!({
                    "manifest": manifest,
                    "targets": ["build"],
                    "inline": { "run": "echo hi" },
                }),
            ))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );

    assert_eq!(
        app.clone()
            .oneshot(req_json(
                "POST",
                "/api/v1/exec",
                Some(&alice),
                &json!({
                    "manifest": manifest,
                    "inline": { "run": "echo hi", "packages": ["bad package name"] },
                }),
            ))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );

    assert_eq!(
        app.clone()
            .oneshot(req_json(
                "POST",
                "/api/v1/exec",
                Some(&alice),
                &json!({
                    "manifest": manifest,
                    "builder": "nonexistent",
                    "inline": { "run": "echo hi" },
                }),
            ))
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );

    const HOST_KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let seed_worker = |state: AppState,
                       name: &'static str,
                       addr: &'static str,
                       system: &'static str,
                       enabled: bool,
                       draining: bool,
                       trusted: bool,
                       with_jobs: bool| async move {
        let machine: Builder = serde_json::from_value(json!({
            "name": name,
            "address": addr,
            "systems": [system],
            "host_key": HOST_KEY,
            "enabled": enabled,
        }))?;
        cast::server::builders::save(&state, machine).await?;
        if draining {
            let row = builder::Entity::find()
                .filter(builder::Column::Name.eq(name))
                .one(&state.db)
                .await?
                .unwrap();
            let mut active = row.into_active_model();
            active.draining = Set(true);
            active.update(&state.db).await?;
        }
        let row = cast::server::workers::enqueue(
            &state,
            name,
            ProbeRequest {
                system: system.into(),
                native_system: system.into(),
                mode: ExecutionMode::Native,
            },
        )
        .await?;
        let mut profile: WorkerProfile = serde_json::from_value(if with_jobs {
            json!({
                "protocol": "cast-worker-v3",
                "policy": "local-only",
                "package_system": system,
                "nix_version": "2.31.4",
                "cores": 2,
                "max_jobs": 2,
                "jobs": {
                    "memory_max": "8G",
                    "tasks_max": 4096,
                    "cpus_max": 16,
                    "timeout_max": 86400,
                    "features": []
                },
                "profile_id": ""
            })
        } else {
            json!({
                "protocol": "cast-worker-v3",
                "policy": "local-only",
                "package_system": system,
                "nix_version": "2.31.4",
                "cores": 2,
                "max_jobs": 2,
                "profile_id": ""
            })
        })?;
        profile.profile_id = profile.identity()?;
        let hosttype = if system == "aarch64-linux" {
            "aarch64"
        } else {
            "x86_64"
        };
        let proof = json!({
            "probe_schema": 4,
            "execution_verified": true,
            "report": {
                "schema_version": 1,
                "nonce": row.generation,
                "system": system,
                "bash_hosttype": hosttype,
                "build_cores": 1
            },
            "profile": profile
        });
        let builder_id = row.builder_id.clone();
        let mut active = row.into_active_model();
        active.status = Set("verified".into());
        active.verified_at = Set(Some(1));
        active.proof = Set(proof);
        active.update(&state.db).await?;
        worker_policy::ActiveModel {
            id: Set(builder_id.clone()),
            trusted: Set(trusted),
            labels: Set(json!([])),
        }
        .insert(&state.db)
        .await?;
        worker_jobs::ActiveModel {
            id: Set(builder_id),
            slots: Set(4),
            probe: Set(Some(json!({"ok": true, "at": database::now()}))),
        }
        .insert(&state.db)
        .await?;
        Ok::<_, anyhow::Error>(())
    };

    seed_worker(
        state.clone(),
        "disabled-w",
        "10.0.0.1",
        "x86_64-linux",
        false,
        false,
        false,
        true,
    )
    .await?;
    seed_worker(
        state.clone(),
        "draining-w",
        "10.0.0.2",
        "x86_64-linux",
        true,
        true,
        false,
        true,
    )
    .await?;
    seed_worker(
        state.clone(),
        "build-only",
        "10.0.0.3",
        "x86_64-linux",
        true,
        false,
        false,
        false,
    )
    .await?;
    seed_worker(
        state.clone(),
        "trusted-arm",
        "10.0.0.4",
        "aarch64-linux",
        true,
        false,
        true,
        true,
    )
    .await?;
    seed_worker(
        state.clone(),
        "arm-worker",
        "10.0.0.5",
        "aarch64-linux",
        true,
        false,
        false,
        true,
    )
    .await?;

    for bad_builder in ["disabled-w", "draining-w", "build-only"] {
        assert_eq!(
            app.clone()
                .oneshot(req_json(
                    "POST",
                    "/api/v1/exec",
                    Some(&alice),
                    &json!({
                        "manifest": manifest,
                        "builder": bad_builder,
                        "inline": { "run": "echo hi" },
                    }),
                ))
                .await?
                .status(),
            StatusCode::BAD_REQUEST,
            "builder {bad_builder} should be rejected"
        );
    }

    assert_eq!(
        app.clone()
            .oneshot(req_json(
                "POST",
                "/api/v1/exec",
                Some(&alice),
                &json!({
                    "manifest": manifest,
                    "builder": "trusted-arm",
                    "inline": { "run": "uname -m" },
                }),
            ))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );

    let admin_resp = app
        .clone()
        .oneshot(req_json(
            "POST",
            "/api/v1/exec",
            Some(&admin),
            &json!({
                "manifest": manifest,
                "builder": "trusted-arm",
                "inline": {
                    "run": "uname -m",
                    "cache_paths": ["target"],
                    "artifacts": ["dist/**"]
                },
            }),
        ))
        .await?;
    assert_eq!(admin_resp.status(), StatusCode::CREATED);
    let admin_body = json_body(admin_resp).await?;
    let admin_run_id = admin_body["run_id"].as_str().unwrap();
    let adhoc_row = adhoc_run::Entity::find_by_id(admin_run_id)
        .one(&state.db)
        .await?
        .expect("adhoc_run stored");
    assert_eq!(adhoc_row.system_override.as_deref(), Some("aarch64-linux"));
    let stored_payload: Value = serde_json::from_str(&adhoc_row.targets_json)?;
    assert_eq!(stored_payload["builder"], "trusted-arm");
    assert_eq!(stored_payload["allow_trusted"], true);

    assert_eq!(
        app.clone()
            .oneshot(req_json(
                "POST",
                "/api/v1/exec",
                Some(&alice),
                &json!({
                    "manifest": manifest,
                    "builder": "arm-worker",
                    "system": "x86_64-linux",
                    "inline": { "run": "uname -m" },
                }),
            ))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );

    let ok_resp = app
        .clone()
        .oneshot(req_json(
            "POST",
            "/api/v1/exec",
            Some(&alice),
            &json!({
                "manifest": manifest,
                "builder": "arm-worker",
                "secrets": { "MY_TOKEN": "s3cr3t" },
                "inline": { "run": "echo ok" },
            }),
        ))
        .await?;
    assert_eq!(ok_resp.status(), StatusCode::CREATED);
    let ok_body = json_body(ok_resp).await?;
    let ok_run_id = ok_body["run_id"].as_str().unwrap();
    let ok_row = adhoc_run::Entity::find_by_id(ok_run_id)
        .one(&state.db)
        .await?
        .expect("adhoc_run stored");
    assert_eq!(ok_row.system_override.as_deref(), Some("aarch64-linux"));

    let inline = InlineExecSpec {
        run: "cargo test".into(),
        shell: None,
        packages: Vec::new(),
        cache_key: None,
        cache_paths: vec!["target".into()],
        artifacts: vec!["dist/**".into()],
        network: true,
        timeout_seconds: Some(600),
        resources: None,
    };
    let job_spec = inline.to_job_spec(
        "aarch64-linux",
        &["gpu".into()],
        &["MY_TOKEN".into()],
        "proj",
    )?;
    assert!(job_spec.auto_shell);
    assert_eq!(job_spec.name, "exec");
    assert_eq!(job_spec.labels, ["gpu"]);
    assert_eq!(job_spec.secrets, ["MY_TOKEN"]);
    assert!(job_spec.cache.as_ref().unwrap().key.starts_with("exec-"));
    Ok(())
}
