use std::{collections::BTreeMap, time::Duration};

use anyhow::Result;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use cast::server::token::{Access, Permissions};
use cast::server::{AppState, api::router, config::Config, database::entities::token};
use sea_orm::{ActiveModelTrait, EntityTrait, IntoActiveModel, Set};
use serde_json::{Value, json};
use tower::ServiceExt;

async fn app() -> Result<(tempfile::TempDir, AppState)> {
    app_on(|_| "sqlite::memory:".into()).await
}

/// An app whose database is a SQLite file that later connections share.
async fn shared_app() -> Result<(tempfile::TempDir, AppState)> {
    app_on(|root| format!("sqlite://{}?mode=rwc", root.join("api.db").display())).await
}

async fn app_on(
    database: impl FnOnce(&std::path::Path) -> String,
) -> Result<(tempfile::TempDir, AppState)> {
    let root = tempfile::tempdir()?;
    let secret = root.path().join("token-secret");
    std::fs::write(&secret, [42; 32])?;
    let mut config = Config::default();
    config.database.url = database(root.path());
    if let Ok(base) = std::env::var("CAST_TEST_FORGE_POSTGRES") {
        use sea_orm::{ConnectionTrait, Database, Statement};
        let db = Database::connect(&base).await?;
        let schema = format!("api_test_{}", uuid::Uuid::new_v4().simple());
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
    config.state.path = root.path().into();
    config.build.gc_roots = root.path().join("persistent-roots");
    config.token.hs256_secret_file = Some(secret);
    Ok((root, AppState::new(config).await?))
}

async fn issue(
    state: &AppState,
    pattern: &str,
    permissions: Permissions,
) -> Result<(String, String)> {
    let (encoded, claims) = state.token_key.as_ref().unwrap().issue(
        "tester".into(),
        Duration::from_secs(60),
        Access {
            repos: BTreeMap::from([(pattern.to_owned(), permissions)]),
            exec: false,
        },
    )?;
    token::ActiveModel {
        id: Set(claims.jti.clone()),
        name: Set("test".into()),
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
    Ok((encoded, claims.jti))
}

fn request(method: &str, path: &str, token: Option<&str>, body: Value) -> Request<Body> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost:8090")
        .header("content-type", "application/json");
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    request.body(Body::from(body.to_string())).unwrap()
}

fn new_repo() -> Value {
    json!({"url": "https://example.org/team/project.git", "owner": "team", "name": "project"})
}

#[tokio::test]
async fn repository_rules_require_scoped_admin_and_validate_all_fields() -> Result<()> {
    let (_root, state) = app().await?;
    cast::server::database::add_repo(&state.db, serde_json::from_value(new_repo())?, "fixture")
        .await?;
    let (admin, _) = issue(
        &state,
        "team/*",
        Permissions {
            admin: true,
            ..Default::default()
        },
    )
    .await?;
    let (control, _) = issue(
        &state,
        "team/*",
        Permissions {
            control: true,
            ..Default::default()
        },
    )
    .await?;
    let (other, _) = issue(
        &state,
        "other/*",
        Permissions {
            admin: true,
            ..Default::default()
        },
    )
    .await?;
    let app = router(state.clone());
    let path = "/api/v1/repos/team/project/settings";
    let config = json!({"trigger":{"mode":"tag", "branches":["main"], "tags":["v*"], "paths_ignore":["docs/**"]},
        "cache":{"pin":true, "pin_name":"{name}-{system}"}});
    for method in ["GET", "PUT"] {
        for (token, expected) in [
            (None, StatusCode::UNAUTHORIZED),
            (Some(control.as_str()), StatusCode::FORBIDDEN),
            (Some(other.as_str()), StatusCode::FORBIDDEN),
        ] {
            assert_eq!(
                app.clone()
                    .oneshot(request(method, path, token, config.clone()))
                    .await?
                    .status(),
                expected
            );
        }
    }
    for invalid in [
        json!({"trigger":{"mode":"tag", "tags":[]}}),
        json!({"trigger":{"typo":true}}),
        json!({"trigger":{"paths":["../secret"]}}),
        json!({"trigger":{"branches":["["]}}),
        json!({"cache":{"pin":true,"pin_name":"../bad"}}),
        json!({"other":false}),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(request("PUT", path, Some(&admin), invalid))
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    let response = app
        .clone()
        .oneshot(request("PUT", path, Some(&admin), config))
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let result: Value = serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
    assert_eq!(result["config"]["trigger"]["mode"], "tag");
    assert_eq!(result["config"]["cache"]["pin"], true);
    assert!(result["effective"].is_null());
    let response = app
        .oneshot(request("GET", path, Some(&admin), json!({})))
        .await?;
    let result: Value = serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
    assert_eq!(result["config"]["trigger"]["tags"], json!(["v*"]));
    Ok(())
}

async fn commit_trigger_source(path: &std::path::Path, initialize: bool) -> Result<String> {
    if initialize {
        std::fs::create_dir_all(path)?;
    }
    let commands: Vec<Vec<&str>> = if initialize {
        vec![
            vec!["init", "-b", "main"],
            vec!["commit", "--allow-empty", "-m", "test:manual trigger"],
        ]
    } else {
        vec![vec![
            "commit",
            "--allow-empty",
            "-m",
            "test:new trigger head",
        ]]
    };
    for args in commands {
        let status = cast::server::core::git::Git::default()
            .command()
            .arg("-C")
            .arg(path)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .status()
            .await?;
        anyhow::ensure!(status.success(), "trigger Git fixture failed");
    }
    cast::server::core::git::Git::default().head(path).await
}

#[tokio::test]
async fn manual_trigger_resolves_head_deduplicates_and_restarts_terminal_runs() -> Result<()> {
    use cast::server::database::{
        self,
        entities::{repo, run, run_policy},
    };
    use sea_orm::{ColumnTrait, PaginatorTrait, QueryFilter, sea_query::Expr};
    let (root, state) = app().await?;
    let source = root.path().join("source");
    let head = commit_trigger_source(&source, true).await?;
    let repository = database::add_repo(&state.db, serde_json::from_value(json!({
        "url": url::Url::from_directory_path(&source).unwrap().as_str(), "owner":"team", "name":"project"
    }))?, "fixture").await?;
    let (token, _) = issue(
        &state,
        "team/*",
        Permissions {
            control: true,
            ..Default::default()
        },
    )
    .await?;
    let app = router(state.clone());
    let path = "/api/v1/repos/team/project/trigger";
    let (a, b) = tokio::join!(
        app.clone()
            .oneshot(request("POST", path, Some(&token), json!({}))),
        app.clone()
            .oneshot(request("POST", path, Some(&token), json!({})))
    );
    let mut actions = Vec::new();
    for response in [a?, b?] {
        assert_eq!(response.status(), StatusCode::OK);
        let value: Value = serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
        actions.push(value["action"].as_str().unwrap().to_owned());
    }
    actions.sort();
    assert_eq!(actions, ["active", "queued"]);
    assert_eq!(run::Entity::find().count(&state.db).await?, 1);
    let first = run::Entity::find().one(&state.db).await?.unwrap();
    assert_eq!(first.commit, head);
    assert!(
        !run_policy::Entity::find_by_id(&first.id)
            .one(&state.db)
            .await?
            .unwrap()
            .reuse_failures
    );
    run::Entity::update_many()
        .col_expr(run::Column::Status, Expr::value("failed"))
        .filter(run::Column::Id.eq(&first.id))
        .exec(&state.db)
        .await?;
    let response = app
        .clone()
        .oneshot(request("POST", path, Some(&token), json!({})))
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let value: Value = serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
    assert_eq!(value["action"], "restarted");
    let restarted_id = value["run_id"].as_str().unwrap().to_owned();
    assert_ne!(restarted_id, first.id);
    assert_eq!(value["parent_run_id"], first.id);
    let new_head = commit_trigger_source(&source, false).await?;
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            path,
            Some(&token),
            json!({"url":"file:///untrusted"}),
        ))
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let runs = run::Entity::find().all(&state.db).await?;
    assert_eq!(runs.len(), 3);
    assert!(
        runs.iter()
            .any(|r| r.commit == new_head && r.status == "queued")
    );
    assert!(
        runs.iter()
            .any(|r| r.id == restarted_id && r.status == "cancelled")
    );
    assert!(
        runs.iter()
            .any(|r| r.id == first.id && r.status == "failed")
    );
    repo::Entity::update_many()
        .col_expr(repo::Column::Enabled, Expr::value(false))
        .filter(repo::Column::Id.eq(repository.id))
        .exec(&state.db)
        .await?;
    assert_eq!(
        app.oneshot(request("POST", path, Some(&token), json!({})))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(run::Entity::find().count(&state.db).await?, 3);
    Ok(())
}

#[tokio::test]
async fn manual_trigger_rejects_wrong_scope_missing_branch_and_failed_fetch() -> Result<()> {
    use cast::server::database::{
        self,
        entities::{repo, run},
    };
    use sea_orm::{ColumnTrait, PaginatorTrait, QueryFilter, sea_query::Expr};
    let (root, state) = app().await?;
    let source = root.path().join("source");
    commit_trigger_source(&source, true).await?;
    let repository = database::add_repo(&state.db, serde_json::from_value(json!({
        "url":url::Url::from_directory_path(&source).unwrap().as_str(), "owner":"team", "name":"project", "default_branch":"missing"
    }))?, "fixture").await?;
    let (control, _) = issue(
        &state,
        "team/*",
        Permissions {
            control: true,
            ..Default::default()
        },
    )
    .await?;
    let (other, _) = issue(
        &state,
        "other/*",
        Permissions {
            control: true,
            ..Default::default()
        },
    )
    .await?;
    let (read, _) = issue(
        &state,
        "team/*",
        Permissions {
            read: true,
            ..Default::default()
        },
    )
    .await?;
    let app = router(state.clone());
    let path = "/api/v1/repos/team/project/trigger";
    for (token, expected) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some(other.as_str()), StatusCode::FORBIDDEN),
        (Some(read.as_str()), StatusCode::FORBIDDEN),
        (Some(control.as_str()), StatusCode::BAD_REQUEST),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(request("POST", path, token, json!({})))
                .await?
                .status(),
            expected
        );
    }
    assert_eq!(
        app.clone()
            .oneshot(request("GET", path, Some(&control), json!({})))
            .await?
            .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    repo::Entity::update_many()
        .col_expr(repo::Column::DefaultBranch, Expr::value("main"))
        .filter(repo::Column::Id.eq(repository.id))
        .exec(&state.db)
        .await?;
    std::fs::remove_dir_all(source)?;
    let response = app
        .oneshot(request("POST", path, Some(&control), json!({})))
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let value: Value = serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
    assert_eq!(value["error"], "bad_request");
    assert_eq!(
        value["message"],
        "could not fetch the configured repository or resolve its rules; check repository settings"
    );
    assert_eq!(run::Entity::find().count(&state.db).await?, 0);
    Ok(())
}

#[tokio::test]
async fn scoped_run_control_and_framed_log_endpoints() -> Result<()> {
    use cast::server::database::{
        self,
        entities::{job, job_restart, job_reuse, job_runtime, log, run, run_policy},
    };
    use sea_orm::{ColumnTrait, QueryFilter, sea_query::Expr};
    let (root, state) = app().await?;
    let repository =
        database::add_repo(&state.db, serde_json::from_value(new_repo())?, "test").await?;
    let run_id = cast::server::pipeline::enqueue(&state, &repository.id, "main", &"a".repeat(40))
        .await?
        .unwrap();
    run::Entity::update_many()
        .col_expr(run::Column::Status, Expr::value("building"))
        .filter(run::Column::Id.eq(&run_id))
        .exec(&state.db)
        .await?;
    let log_path = root.path().join("logs/example");
    let live = state.logs.create("log", log_path.clone(), 1024).await?;
    live.append(b"hello\n".to_vec()).await?;
    live.close().await?;
    log::ActiveModel {
        id: Set("log".into()),
        path: Set(log_path.to_string_lossy().into_owned()),
        size: Set(6),
        truncated: Set(false),
    }
    .insert(&state.db)
    .await?;
    run::Entity::update_many()
        .col_expr(run::Column::EvalLogId, Expr::value("log"))
        .filter(run::Column::Id.eq(&run_id))
        .exec(&state.db)
        .await?;
    job::ActiveModel {
        id: Set("job".into()),
        run_id: Set(run_id.clone()),
        attr: Set("checks.example".into()),
        system: Set("x86_64-linux".into()),
        drv_path: Set("/nix/store/00000000000000000000000000000000-example.drv".into()),
        outputs: Set(json!({})),
        cache_status: Set("notBuilt".into()),
        status: Set("queued".into()),
        builder: Set(None),
        started_at: Set(None),
        finished_at: Set(None),
        log_id: Set(Some("log".into())),
        error: Set(None),
        attempts: Set(0),
    }
    .insert(&state.db)
    .await?;
    job_runtime::ActiveModel {
        id: Set("job".into()),
        ordinal: Set(0),
        cancel_requested: Set(false),
    }
    .insert(&state.db)
    .await?;
    let (control, _) = issue(
        &state,
        "team/*",
        Permissions {
            control: true,
            ..Default::default()
        },
    )
    .await?;
    let (other, _) = issue(
        &state,
        "other/*",
        Permissions {
            control: true,
            ..Default::default()
        },
    )
    .await?;
    let router = router(state.clone());
    let response = router
        .clone()
        .oneshot(request(
            "GET",
            &format!("/api/v1/runs/{run_id}/log"),
            None,
            Value::Null,
        ))
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        to_bytes(response.into_body(), 1024).await?.as_ref(),
        b"hello\n"
    );
    let response = router
        .clone()
        .oneshot(request(
            "GET",
            &format!("/api/v1/runs/{run_id}/log/stream"),
            None,
            Value::Null,
        ))
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let eval_events = String::from_utf8(to_bytes(response.into_body(), 4096).await?.to_vec())?;
    assert!(eval_events.contains("aGVsbG8K") && eval_events.contains("event: done\ndata: {}\n\n"));
    let response = router
        .clone()
        .oneshot(request("GET", "/api/v1/jobs/job/log", None, Value::Null))
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        to_bytes(response.into_body(), 1024).await?.as_ref(),
        b"hello\n"
    );
    let response = router
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/jobs/job/log/stream",
            None,
            Value::Null,
        ))
        .await?;
    let events = String::from_utf8(to_bytes(response.into_body(), 4096).await?.to_vec())?;
    assert!(
        events.contains("event: reset")
            && events.contains("aGVsbG8K")
            && events.contains("event: done"),
        "{events}"
    );
    let mut held = Vec::new();
    for _ in 0..state.config.api.max_log_streams {
        let response = router
            .clone()
            .oneshot(request("GET", "/api/v1/jobs/job/log", None, Value::Null))
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        held.push(response);
    }
    let refused = router
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/jobs/job/log/stream",
            None,
            Value::Null,
        ))
        .await?;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    drop(held);
    let response = router
        .clone()
        .oneshot(request("GET", "/api/v1/jobs/job/log", None, Value::Null))
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    for (token, status) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some(other.as_str()), StatusCode::FORBIDDEN),
    ] {
        assert_eq!(
            router
                .clone()
                .oneshot(request(
                    "POST",
                    "/api/v1/jobs/job/restart",
                    token,
                    Value::Null
                ))
                .await?
                .status(),
            status
        );
        for action in ["restart", "cancel"] {
            assert_eq!(
                router
                    .clone()
                    .oneshot(request(
                        "POST",
                        &format!("/api/v1/runs/{run_id}/{action}"),
                        token,
                        Value::Null
                    ))
                    .await?
                    .status(),
                status
            );
        }
    }
    assert_eq!(
        router
            .clone()
            .oneshot(request(
                "POST",
                &format!("/api/v1/runs/{run_id}/restart"),
                Some(&control),
                Value::Null
            ))
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/jobs/job/restart",
                Some(&control),
                Value::Null
            ))
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        router
            .clone()
            .oneshot(request(
                "POST",
                &format!("/api/v1/runs/{run_id}/cancel"),
                Some(&control),
                Value::Null
            ))
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        job::Entity::find_by_id("job")
            .one(&state.db)
            .await?
            .unwrap()
            .status,
        "skipped"
    );
    assert!(
        job_runtime::Entity::find_by_id("job")
            .one(&state.db)
            .await?
            .unwrap()
            .cancel_requested
    );
    job_reuse::ActiveModel {
        id: Set("job".into()),
        source_run_id: Set("source-run".into()),
        source_job_id: Set("source-job".into()),
        source_log_id: Set(Some("source-log".into())),
        source_finished_at: Set(123),
        source_error: Set(Some("source failure".into())),
    }
    .insert(&state.db)
    .await?;
    let response = router
        .clone()
        .oneshot(request(
            "GET",
            &format!("/api/v1/runs/{run_id}/jobs"),
            None,
            Value::Null,
        ))
        .await?;
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
    assert_eq!(body[0]["reused_from"]["source_error"], "source failure");
    let original_created = run::Entity::find_by_id(&run_id)
        .one(&state.db)
        .await?
        .unwrap()
        .created_at;
    let mut sibling = job::Entity::find_by_id("job")
        .one(&state.db)
        .await?
        .unwrap()
        .into_active_model();
    sibling.id = Set("sibling".into());
    sibling.attr = Set("checks.sibling".into());
    sibling.status = Set("cached".into());
    let sibling = sibling.insert(&state.db).await?;
    assert_eq!(
        router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/jobs/job/restart",
                Some(&control),
                Value::Null
            ))
            .await?
            .status(),
        StatusCode::OK
    );
    assert!(
        job_restart::Entity::find_by_id("job")
            .one(&state.db)
            .await?
            .is_some()
    );
    assert!(
        job_reuse::Entity::find_by_id("job")
            .one(&state.db)
            .await?
            .is_none()
    );
    assert!(
        !run_policy::Entity::find_by_id(&run_id)
            .one(&state.db)
            .await?
            .unwrap()
            .reuse_failures
    );
    assert_eq!(
        job::Entity::find_by_id("job")
            .one(&state.db)
            .await?
            .unwrap()
            .status,
        "queued"
    );
    assert!(
        !job_runtime::Entity::find_by_id("job")
            .one(&state.db)
            .await?
            .unwrap()
            .cancel_requested
    );
    assert_eq!(
        job::Entity::find_by_id("sibling").one(&state.db).await?,
        Some(sibling)
    );
    let queued = run::Entity::find_by_id(&run_id)
        .one(&state.db)
        .await?
        .unwrap();
    assert_eq!(queued.status, "queued");
    assert_eq!(queued.created_at, original_created);
    assert_eq!(
        router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/jobs/job/restart",
                Some(&control),
                Value::Null
            ))
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        router
            .clone()
            .oneshot(request(
                "POST",
                &format!("/api/v1/runs/{run_id}/cancel"),
                Some(&control),
                Value::Null
            ))
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    let restart = router
        .oneshot(request(
            "POST",
            &format!("/api/v1/runs/{run_id}/restart"),
            Some(&control),
            Value::Null,
        ))
        .await?;
    assert_eq!(restart.status(), StatusCode::OK);
    let restarted: Value = serde_json::from_slice(&to_bytes(restart.into_body(), 65536).await?)?;
    let new_run_id = restarted["run_id"].as_str().unwrap();
    assert_ne!(new_run_id, run_id);
    assert_eq!(restarted["parent_run_id"], run_id);
    assert_eq!(restarted["attempt"], 2);
    assert_eq!(
        run::Entity::find_by_id(run_id)
            .one(&state.db)
            .await?
            .unwrap()
            .status,
        "cancelled"
    );
    assert_eq!(
        run::Entity::find_by_id(new_run_id)
            .one(&state.db)
            .await?
            .unwrap()
            .status,
        "queued"
    );
    assert!(
        job::Entity::find_by_id("job")
            .one(&state.db)
            .await?
            .is_some()
    );
    assert!(
        job_runtime::Entity::find_by_id("job")
            .one(&state.db)
            .await?
            .is_some()
    );
    assert!(
        job_restart::Entity::find_by_id("job")
            .one(&state.db)
            .await?
            .is_some()
    );
    Ok(())
}

#[tokio::test]
async fn builders_are_admin_only_and_machine_state_is_reconciled() -> Result<()> {
    let (root, mut state) = app().await?;
    std::sync::Arc::make_mut(&mut state.config)
        .build
        .ssh_key_file = Some(root.path().join("ssh-key"));
    std::sync::Arc::make_mut(&mut state.config)
        .build
        .ssh_key_runtime_dir = root.path().join("runtime");
    std::fs::write(root.path().join("ssh-key"), "test credential")?;
    let (admin, _) = issue(
        &state,
        "*/*",
        Permissions {
            admin: true,
            ..Default::default()
        },
    )
    .await?;
    let (scoped, _) = issue(
        &state,
        "team/*",
        Permissions {
            admin: true,
            ..Default::default()
        },
    )
    .await?;
    let router = router(state.clone());
    let mut input = json!({"name": "tron", "address": "builder:2222", "user": "nix-ssh", "jobs": 4, "speed": 2, "features": ["kvm"], "systems": ["x86_64-linux"], "enabled": true, "host_key": "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"});
    for (token, status) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some(scoped.as_str()), StatusCode::FORBIDDEN),
    ] {
        for (method, path, body) in [
            ("POST", "/api/v1/builders", input.clone()),
            (
                "PUT",
                "/api/v1/systems/x86_64-linux",
                json!({"builder":"tron"}),
            ),
            ("POST", "/api/v1/builders/tron/check", Value::Null),
            ("POST", "/api/v1/builders/tron/inspect", Value::Null),
            ("POST", "/api/v1/builders/tron/hostkey", Value::Null),
            ("GET", "/api/v1/builders/tron/capabilities", Value::Null),
            (
                "POST",
                "/api/v1/builders/tron/probe",
                json!({"system":"x86_64-linux","native_system":"x86_64-linux","mode":"native"}),
            ),
            (
                "POST",
                "/api/v1/builders/tron/probe/x86_64-linux/cancel",
                Value::Null,
            ),
            ("DELETE", "/api/v1/builders/tron", Value::Null),
        ] {
            assert_eq!(
                router
                    .clone()
                    .oneshot(request(method, path, token, body))
                    .await?
                    .status(),
                status
            );
        }
    }
    let created = router
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/builders",
            Some(&admin),
            input.clone(),
        ))
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created_body: Value = serde_json::from_slice(&to_bytes(created.into_body(), 65536).await?)?;
    assert_eq!(created_body["name"], "tron");
    assert_eq!(created_body["draining"], false);
    let path = root.path().join("machines");
    let first = std::fs::read_to_string(&path)?;
    let private_key = root.path().join("runtime/builder-key");
    assert_eq!(std::fs::read_to_string(&private_key)?, "test credential");
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&private_key)?.permissions())
            & 0o777,
        0o600
    );
    assert!(first.is_empty());
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&path)?.permissions()) & 0o777,
        0o600
    );
    input["name"] = json!("second");
    input["address"] = json!("second");
    assert_eq!(
        router
            .clone()
            .oneshot(request("POST", "/api/v1/builders", Some(&admin), input))
            .await?
            .status(),
        StatusCode::CREATED
    );
    let second = std::fs::read_to_string(&path)?;
    assert!(!second.contains("@builder:"));
    assert!(second.is_empty());
    assert_eq!(
        router
            .clone()
            .oneshot(request(
                "PUT",
                "/api/v1/systems/aarch64-linux",
                Some(&admin),
                json!({"builder":"missing"})
            ))
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        router
            .clone()
            .oneshot(request(
                "PUT",
                "/api/v1/systems/aarch64-linux",
                Some(&admin),
                json!({"builder":"tron"})
            ))
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    for (method, path, body, status) in [
        ("PUT", "", json!({}), StatusCode::BAD_REQUEST),
        ("PUT", "", json!({"builders":[]}), StatusCode::BAD_REQUEST),
        (
            "PUT",
            "",
            json!({"builders":[{"name":"tron"},{"name":"missing"}]}),
            StatusCode::NOT_FOUND,
        ),
        (
            "PUT",
            "",
            json!({"builders":[{"name":"tron"},{"name":"second","overflow":true}]}),
            StatusCode::NO_CONTENT,
        ),
        (
            "DELETE",
            "/builders/missing",
            Value::Null,
            StatusCode::NOT_FOUND,
        ),
    ] {
        let uri = format!("/api/v1/systems/aarch64-linux{path}");
        for (token, expected) in [
            (None, StatusCode::UNAUTHORIZED),
            (Some(admin.as_str()), status),
        ] {
            let response = router
                .clone()
                .oneshot(request(method, &uri, token, body.clone()))
                .await?;
            assert_eq!(response.status(), expected, "{method} {uri} {body}");
        }
    }
    let response = router
        .clone()
        .oneshot(request("GET", "/api/v1/systems", None, Value::Null))
        .await?;
    let systems: Value = serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
    assert_eq!(systems[0]["system"], "aarch64-linux");
    assert_eq!(systems[0]["builder_name"], "tron");
    assert_eq!(
        systems[0]["builders"],
        json!([{"name":"tron","overflow":false},{"name":"second","overflow":true}])
    );
    std::fs::write(&path, "stale machines data")?;
    cast::server::builders::reconcile(&state).await?;
    let repaired = std::fs::read_to_string(&path)?;
    assert!(repaired.is_empty());
    let response = router
        .clone()
        .oneshot(request("GET", "/api/v1/builders", None, Value::Null))
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let list: Value = serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await?)?;
    assert_eq!(list.as_array().unwrap().len(), 2);
    assert!(list[0].get("last_check").is_some());
    assert!(list[0].get("address").is_some());
    let mut private = state.clone();
    std::sync::Arc::make_mut(&mut private.config)
        .ui
        .public_infrastructure = false;
    let private = cast::server::api::router(private);
    for token in [None, Some(admin.as_str())] {
        let response = private
            .clone()
            .oneshot(request("GET", "/api/v1/builders", token, Value::Null))
            .await?;
        let list: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await?)?;
        for field in ["address", "user", "host_key", "last_error"] {
            assert_eq!(list[0].get(field).is_none(), token.is_none(), "{field}");
        }
    }
    assert_eq!(
        router
            .clone()
            .oneshot(request(
                "DELETE",
                "/api/v1/builders/tron",
                Some(&admin),
                Value::Null
            ))
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    assert!(!std::fs::read_to_string(&path)?.contains("aarch64-linux"));
    assert_eq!(
        router
            .oneshot(request(
                "POST",
                "/api/v1/builders",
                Some(&admin),
                json!({"name":"unsafe", "address":"-oProxyCommand=evil"})
            ))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    Ok(())
}

#[tokio::test]
async fn explicit_probe_api_enqueues_and_cancels_without_enabling_a_worker() -> Result<()> {
    let (root, mut state) = app().await?;
    let build = &mut std::sync::Arc::make_mut(&mut state.config).build;
    build.ssh_key_file = Some(root.path().join("key"));
    build.ssh_key_runtime_dir = root.path().join("ssh");
    build.probe_expression = Some(root.path().join("probe.nix"));
    std::fs::write(root.path().join("key"), "fixture credential")?;
    let (admin, _) = issue(
        &state,
        "*/*",
        Permissions {
            admin: true,
            ..Default::default()
        },
    )
    .await?;
    cast::server::builders::save(&state, serde_json::from_value(json!({
        "name":"fixture", "address":"uncontacted.invalid", "systems":["x86_64-linux"],
        "host_key":"ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
    }))?).await?;
    let router = router(state.clone());
    let body = json!({"system":"x86_64-linux", "native_system":"x86_64-linux", "mode":"native"});
    let queued = router
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/builders/fixture/probe",
            Some(&admin),
            body.clone(),
        ))
        .await?;
    assert_eq!(queued.status(), StatusCode::ACCEPTED);
    let row: Value = serde_json::from_slice(&to_bytes(queued.into_body(), 1024 * 1024).await?)?;
    assert_eq!(row["status"], "queued");
    assert_eq!(
        router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/builders/fixture/probe",
                Some(&admin),
                body
            ))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/builders/fixture/probe/x86_64-linux/cancel",
                Some(&admin),
                Value::Null
            ))
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    let response = router
        .oneshot(request(
            "GET",
            "/api/v1/builders/fixture/capabilities",
            Some(&admin),
            Value::Null,
        ))
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let capabilities: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await?)?;
    assert_eq!(capabilities[0]["generation"], row["generation"]);
    assert_eq!(capabilities[0]["status"], "cancelled");
    assert_eq!(capabilities[0]["ready"], false);
    assert!(
        !cast::server::builders::get(&state, "fixture")
            .await?
            .unwrap()
            .enabled
    );
    assert!(std::fs::read_to_string(root.path().join("machines"))?.is_empty());
    Ok(())
}

#[tokio::test]
async fn health_public_reads_and_host_validation() -> Result<()> {
    let (_root, state) = app().await?;
    let router = router(state);
    for path in ["/health", "/api/v1/health", "/api/v1/repos"] {
        assert_eq!(
            router
                .clone()
                .oneshot(request("GET", path, None, Value::Null))
                .await?
                .status(),
            StatusCode::OK
        );
    }
    let mut bad_host = request("GET", "/health", None, Value::Null);
    let mut duplicate_host = request("GET", "/health", None, Value::Null);
    duplicate_host
        .headers_mut()
        .append("host", "localhost:8090".parse()?);
    assert_eq!(
        router.clone().oneshot(duplicate_host).await?.status(),
        StatusCode::BAD_REQUEST
    );
    bad_host
        .headers_mut()
        .insert("host", "attacker.example".parse()?);
    assert_eq!(
        router.oneshot(bad_host).await?.status(),
        StatusCode::BAD_REQUEST
    );
    Ok(())
}

#[tokio::test]
async fn anonymous_readonly_admin_crud_scope_and_revocation() -> Result<()> {
    let (_root, state) = app().await?;
    let (admin, _) = issue(
        &state,
        "*/*",
        Permissions {
            admin: true,
            ..Default::default()
        },
    )
    .await?;
    let (other, _) = issue(
        &state,
        "other/*",
        Permissions {
            admin: true,
            ..Default::default()
        },
    )
    .await?;
    let (control, id) = issue(
        &state,
        "team/*",
        Permissions {
            control: true,
            ..Default::default()
        },
    )
    .await?;
    let router = router(state.clone());
    assert_eq!(
        router
            .clone()
            .oneshot(request("POST", "/api/v1/repos", None, new_repo()))
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        router
            .clone()
            .oneshot(request("POST", "/api/v1/repos", Some(&control), new_repo()))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let created = router
        .clone()
        .oneshot(request("POST", "/api/v1/repos", Some(&admin), new_repo()))
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let body: Value = serde_json::from_slice(&to_bytes(created.into_body(), 1024 * 1024).await?)?;
    assert_eq!(body["added_by"], "tester");
    assert_eq!(
        router
            .clone()
            .oneshot(request("POST", "/api/v1/repos", Some(&admin), new_repo()))
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        router
            .clone()
            .oneshot(request(
                "DELETE",
                "/api/v1/repos/team/project",
                Some(&other),
                Value::Null
            ))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let disabled = router
        .clone()
        .oneshot(request(
            "PATCH",
            "/api/v1/repos/team/project",
            Some(&admin),
            json!({"enabled": false}),
        ))
        .await?;
    assert_eq!(disabled.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&to_bytes(disabled.into_body(), 1024 * 1024).await?)?;
    assert_eq!(body["enabled"], false);
    let mut issued = token::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .unwrap()
        .into_active_model();
    issued.revoked = Set(true);
    issued.update(&state.db).await?;
    assert_eq!(
        router
            .clone()
            .oneshot(request(
                "DELETE",
                "/api/v1/repos/team/project",
                Some(&control),
                Value::Null
            ))
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        router
            .clone()
            .oneshot(request(
                "DELETE",
                "/api/v1/repos/team/project",
                Some(&admin),
                Value::Null
            ))
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        router
            .oneshot(request(
                "GET",
                "/api/v1/repos/team/project",
                None,
                Value::Null
            ))
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    Ok(())
}

#[tokio::test]
async fn invalid_paths_and_payload_limits() -> Result<()> {
    let (_root, state) = app().await?;
    let (admin, _) = issue(
        &state,
        "*/*",
        Permissions {
            admin: true,
            ..Default::default()
        },
    )
    .await?;
    let router = router(state);
    let mut body = new_repo();
    body["owner"] = "..".into();
    assert_eq!(
        router
            .clone()
            .oneshot(request("POST", "/api/v1/repos", Some(&admin), body))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let oversized = request(
        "POST",
        "/api/v1/repos",
        Some(&admin),
        json!({"name": "x".repeat(1024 * 1024)}),
    );
    assert_eq!(
        router.oneshot(oversized).await?.status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    Ok(())
}

#[tokio::test]
async fn dispatch_validates_inputs_and_starts_one_run_per_input_set() -> Result<()> {
    use cast::server::database::{self, entities::run};
    use sea_orm::PaginatorTrait;
    let (root, state) = app().await?;
    let source = root.path().join("source");
    commit_trigger_source(&source, true).await?;
    let repository = database::add_repo(&state.db, serde_json::from_value(json!({
        "url": url::Url::from_directory_path(&source).unwrap().as_str(), "owner":"team", "name":"project"
    }))?, "fixture").await?;
    let (token, _) = issue(
        &state,
        "team/*",
        Permissions {
            control: true,
            ..Default::default()
        },
    )
    .await?;
    let app = router(state.clone());
    let path = "/api/v1/repos/team/project/dispatch";
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            path,
            Some(&token),
            json!({"inputs":{"seconds":"60"}}),
        ))
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(run::Entity::find().count(&state.db).await?, 0);
    let mut record = cast::server::rules::settings(&state, &repository).await?;
    let mut config = cast::server::core::repo_config::RepoConfig::from_snapshot(
        record.resolved.clone().unwrap(),
    )?;
    config.inputs = Some(vec![cast::server::core::schedule::Input {
        name: "seconds".into(),
        default: Some("600".into()),
        description: String::new(),
    }]);
    record.resolved = Some(config.snapshot()?);
    cast::server::rules::save(&state, record).await?;
    for seconds in ["60", "120"] {
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                path,
                Some(&token),
                json!({"inputs":{"seconds":seconds}}),
            ))
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
    }
    let runs = run::Entity::find().all(&state.db).await?;
    assert_eq!(runs.len(), 2);
    let mut given = Vec::new();
    for current in runs {
        let event = cast::server::rules::event(&state, &current.id)
            .await?
            .unwrap();
        given.push(event.inputs["seconds"].clone());
    }
    given.sort();
    assert_eq!(given, ["120", "60"]);
    Ok(())
}

#[tokio::test]
async fn feed_pages_by_cursor_scopes_by_repository_and_long_polls() -> Result<()> {
    use cast::server::database::{self, entities::run};
    let (_root, state) = app().await?;
    let mut parents = Vec::new();
    for owner in ["team", "other"] {
        let repository = database::add_repo(
            &state.db,
            serde_json::from_value(json!({"url":format!("https://example.org/{owner}/project"), "owner":owner, "name":"project"}))?,
            "fixture",
        )
        .await?;
        let id = cast::server::pipeline::enqueue(&state, &repository.id, "main", &"a".repeat(40))
            .await?
            .unwrap();
        parents.push(run::Entity::find_by_id(&id).one(&state.db).await?.unwrap());
    }
    let read = Permissions {
        read: true,
        ..Default::default()
    };
    let (token, _) = issue(&state, "team/*", read).await?;
    let app = router(state.clone());
    let get = |path: String, token: Option<String>| {
        let app = app.clone();
        async move {
            let response = app
                .oneshot(request("GET", &path, token.as_deref(), json!({})))
                .await?;
            let status = response.status();
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await?)?;
            Ok::<_, anyhow::Error>((status, body))
        }
    };
    assert_eq!(
        get("/api/v1/feed".into(), None).await?.0,
        StatusCode::UNAUTHORIZED
    );
    for parent in &parents {
        let mut data = serde_json::Map::new();
        data.insert("job".into(), json!("deploy"));
        cast::server::feed::append(&state, parent, "emit", data).await?;
    }
    let (status, page) = get("/api/v1/feed".into(), Some(token.clone())).await?;
    assert_eq!(status, StatusCode::OK);
    let kinds: Vec<&str> = page["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["run.created", "emit"]);
    assert_eq!(page["events"][0]["status"], "queued");
    let event = &page["events"][1];
    assert_eq!(event["repo"], "team/project");
    assert_eq!(event["kind"], "emit");
    assert_eq!(event["job"], "deploy");
    assert_eq!(event["commit"], "a".repeat(40));
    assert_eq!(page["cursor"], 4);
    let waiting = tokio::spawn(get(
        "/api/v1/feed?after=4&wait=10s".into(),
        Some(token.clone()),
    ));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = std::time::Instant::now();
    cast::server::feed::append(&state, &parents[0], "job.finished", Default::default()).await?;
    let (_, page) = waiting.await??;
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(page["events"][0]["kind"], "job.finished");
    assert_eq!(page["cursor"], 5);
    let (_, page) = get("/api/v1/feed?after=5".into(), Some(token.clone())).await?;
    assert!(page["events"].as_array().unwrap().is_empty());
    assert_eq!(page["cursor"], 5);
    cast::server::feed::append(&state, &parents[0], "run.finished", Default::default()).await?;
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert_eq!(cast::server::feed::expire(&state, Duration::ZERO).await?, 5);
    assert_eq!(
        get("/api/v1/feed?after=1".into(), Some(token.clone()))
            .await?
            .0,
        StatusCode::GONE
    );
    assert_eq!(
        get("/api/v1/feed?after=5".into(), Some(token)).await?.1["cursor"],
        6
    );
    Ok(())
}

#[tokio::test]
async fn slow_trigger_bodies_time_out_and_are_bounded_before_reading() -> Result<()> {
    let (_root, state) = app().await?;
    database_repo(&state).await?;
    let (token, _) = issue(
        &state,
        "team/*",
        Permissions {
            trigger: true,
            ..Default::default()
        },
    )
    .await?;
    let app = router(state.clone());
    let slow = |token: String| {
        let app = app.clone();
        async move {
            let body = Body::from_stream(async_stream::stream! {
                yield Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"{\"kind\""));
                std::future::pending::<()>().await;
            });
            let request = Request::builder()
                .method("POST")
                .uri("/api/v1/repos/team/project/triggers")
                .header("host", "localhost:8090")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {token}"))
                .body(body)?;
            Ok::<_, anyhow::Error>(app.oneshot(request).await?.status())
        }
    };
    let started = std::time::Instant::now();
    assert_eq!(slow(token.clone()).await?, StatusCode::BAD_REQUEST);
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "{:?}",
        started.elapsed()
    );
    let held: Vec<_> = (0..64).map(|_| tokio::spawn(slow(token.clone()))).collect();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        slow(token.clone()).await?,
        StatusCode::TOO_MANY_REQUESTS,
        "a 65th slow body is refused without being read"
    );
    for request in held {
        assert_eq!(request.await??, StatusCode::BAD_REQUEST);
    }
    let response = app
        .oneshot(request(
            "POST",
            "/api/v1/repos/team/project/triggers",
            Some(&token),
            json!({"kind": "push", "ref": "refs/heads/main", "commit": "x"}),
        ))
        .await?;
    assert_eq!(
        response.status(),
        StatusCode::BAD_REQUEST,
        "the pool is free again"
    );
    Ok(())
}

async fn database_repo(state: &AppState) -> Result<()> {
    cast::server::database::add_repo(
        &state.db,
        serde_json::from_value(
            json!({"url":"https://example.org/team/project", "owner":"team", "name":"project"}),
        )?,
        "fixture",
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn integration_scopes_register_and_trigger_without_control() -> Result<()> {
    let (_root, state) = app().await?;
    let (register, _) = issue(
        &state,
        "team/*",
        Permissions {
            register: true,
            trigger: true,
            ..Default::default()
        },
    )
    .await?;
    let app = router(state.clone());
    let send = |method: &str, path: &str, body: Value| {
        let app = app.clone();
        let request = request(method, path, Some(&register), body);
        async move { Ok::<_, anyhow::Error>(app.oneshot(request).await?.status()) }
    };
    let repo = |owner: &str| json!({"url": format!("https://example.org/{owner}/project"), "owner": owner, "name": "project"});
    assert_eq!(
        send("POST", "/api/v1/repos", repo("team")).await?,
        StatusCode::CREATED
    );
    assert_eq!(
        send("POST", "/api/v1/repos", repo("other")).await?,
        StatusCode::FORBIDDEN
    );
    let mut credentialed = repo("team");
    credentialed["name"] = json!("private");
    credentialed["url"] = json!("https://example.org/team/private");
    credentialed["credentials_ref"] = json!("gitea-token");
    assert_eq!(
        send("POST", "/api/v1/repos", credentialed).await?,
        StatusCode::FORBIDDEN,
        "only server administrators attach server credentials"
    );
    let id = cast::server::database::find_repo(&state.db, "team", "project")
        .await?
        .unwrap()
        .id;
    let run = cast::server::pipeline::enqueue(&state, &id, "main", &"a".repeat(40))
        .await?
        .unwrap();
    assert_eq!(
        send("POST", &format!("/api/v1/runs/{run}/cancel"), json!({})).await?,
        StatusCode::FORBIDDEN,
        "trigger does not include control"
    );
    assert_eq!(
        send("GET", "/api/v1/feed", json!({})).await?,
        StatusCode::OK
    );
    Ok(())
}

#[tokio::test]
async fn cancelling_announces_every_job_and_recipe_once_with_page_urls() -> Result<()> {
    use cast::server::database::{
        self,
        entities::{job, run},
    };
    let (_root, state) = app().await?;
    let repository = database::add_repo(
        &state.db,
        serde_json::from_value(
            json!({"url":"https://example.org/team/project", "owner":"team", "name":"project"}),
        )?,
        "fixture",
    )
    .await?;
    let id = cast::server::pipeline::enqueue(&state, &repository.id, "main", &"a".repeat(40))
        .await?
        .unwrap();
    let mut parent = run::Entity::find_by_id(&id)
        .one(&state.db)
        .await?
        .unwrap()
        .into_active_model();
    parent.status = Set("building".into());
    let parent = parent.update(&state.db).await?;
    for (row, attr, status) in [
        ("job-a", "@job::a", "queued"),
        ("job-b", "@job::b", "succeeded"),
        ("build-1", "checks::x86_64-linux.one", "succeeded"),
        ("build-2", "checks::x86_64-linux.two", "queued"),
    ] {
        job::ActiveModel {
            id: Set(row.into()),
            run_id: Set(parent.id.clone()),
            attr: Set(attr.into()),
            system: Set("x86_64-linux".into()),
            drv_path: Set(String::new()),
            outputs: Set(json!({})),
            cache_status: Set("unknown".into()),
            status: Set(status.into()),
            builder: Set(None),
            started_at: Set(None),
            finished_at: Set(None),
            log_id: Set(None),
            error: Set(None),
            attempts: Set(0),
        }
        .insert(&state.db)
        .await?;
    }
    cast::server::feed::append_job(&state, "job-b", "job.finished", Default::default()).await?;
    let mut emit = serde_json::Map::new();
    emit.insert("job_id".into(), json!("job-b"));
    emit.insert("artifacts".into(), json!([{"name": "dist", "size": 1}]));
    cast::server::feed::append(&state, &parent, "emit", emit).await?;
    let (control, _) = issue(
        &state,
        "team/*",
        Permissions {
            control: true,
            ..Default::default()
        },
    )
    .await?;
    let app = router(state.clone());
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/runs/{id}/cancel"),
            Some(&control),
            json!({}),
        ))
        .await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    cast::server::feed::append_finished(&state, &id).await?;
    let response = app
        .oneshot(request("GET", "/api/v1/feed", Some(&control), json!({})))
        .await?;
    let page: Value = serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await?)?;
    let events = page["events"].as_array().unwrap();
    let finished: Vec<(&str, &str, &str)> = events
        .iter()
        .filter(|event| event["kind"] == "job.finished")
        .map(|event| {
            (
                event["job"].as_str().unwrap(),
                event["type"].as_str().unwrap(),
                event["result"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        finished,
        [
            ("b", "job", "success"),
            ("a", "job", "cancelled"),
            ("checks", "recipe", "cancelled")
        ],
        "{events:#?}"
    );
    let a = events
        .iter()
        .find(|event| event["job"] == "a" && event["kind"] == "job.finished")
        .unwrap();
    assert_eq!(a["status"], "cancelled");
    assert_eq!(a["error"], "run cancelled");
    assert_eq!(a["url"], "http://localhost:8090/jobs/job-a/log");
    let emitted = events.iter().find(|event| event["kind"] == "emit").unwrap();
    assert_eq!(
        emitted["artifacts"][0]["url"],
        "http://localhost:8090/api/v1/jobs/job-b/artifacts/dist"
    );
    assert_eq!(emitted["url"], format!("http://localhost:8090/runs/{id}"));
    assert_eq!(events.last().unwrap()["kind"], "run.finished");
    Ok(())
}

#[tokio::test]
async fn triggers_are_hints_verified_against_the_repository() -> Result<()> {
    use cast::server::database::{
        self,
        entities::{run, trigger_delivery},
    };
    use sea_orm::PaginatorTrait;
    let (root, state) = app().await?;
    let source = root.path().join("source");
    let head = commit_trigger_source(&source, true).await?;
    database::add_repo(&state.db, serde_json::from_value(json!({
        "url": url::Url::from_directory_path(&source).unwrap().as_str(), "owner":"team", "name":"project"
    }))?, "fixture").await?;
    let control = Permissions {
        control: true,
        ..Default::default()
    };
    let read = Permissions {
        read: true,
        ..Default::default()
    };
    let (token, _) = issue(&state, "team/*", control).await?;
    let (reader, _) = issue(&state, "team/*", read).await?;
    let app = router(state.clone());
    let path = "/api/v1/repos/team/project/triggers";
    let send = |token: String, body: Value| {
        let app = app.clone();
        async move {
            let response = app
                .oneshot(request("POST", path, Some(&token), body))
                .await?;
            let status = response.status();
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
            Ok::<_, anyhow::Error>((status, body))
        }
    };
    let push = json!({"kind": "push", "ref": "refs/heads/main", "commit": head});
    assert_eq!(send(reader, push.clone()).await?.0, StatusCode::FORBIDDEN);
    for bad in [
        json!({"kind": "change", "ref": "refs/pull/1/head", "commit": head}),
        json!({"kind": "push", "ref": "main", "commit": head}),
        json!({"kind": "push", "ref": "refs/heads/main", "commit": "nope"}),
    ] {
        assert_eq!(send(token.clone(), bad).await?.0, StatusCode::BAD_REQUEST);
    }
    let (status, body) = send(token.clone(), push.clone()).await?;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["queued"], true);
    assert_eq!(send(token.clone(), push).await?.1["duplicate"], true);
    let stale = json!({"kind": "push", "ref": "refs/heads/main", "commit": "b".repeat(40)});
    assert_eq!(send(token.clone(), stale).await?.1["queued"], true);
    let ignored = json!({"kind": "push", "ref": "refs/heads/feature", "commit": head});
    assert_eq!(send(token, ignored).await?.1["ignored"], true);
    while cast::server::triggers::process_one(&state).await? {}
    let deliveries = trigger_delivery::Entity::find().all(&state.db).await?;
    let mut statuses: Vec<_> = deliveries.iter().map(|row| row.status.as_str()).collect();
    statuses.sort();
    assert_eq!(statuses, ["ignored", "processed"]);
    assert!(
        deliveries
            .iter()
            .all(|row| row.provider == "trigger:tester")
    );
    assert_eq!(run::Entity::find().count(&state.db).await?, 1);
    Ok(())
}

async fn git_in(path: &std::path::Path, args: &[&str]) -> Result<String> {
    let output = cast::server::core::git::Git::default()
        .command()
        .arg("-C")
        .arg(path)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .await?;
    anyhow::ensure!(output.status.success(), "git {args:?} failed");
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

#[tokio::test]
async fn change_triggers_decide_trust_from_the_repository() -> Result<()> {
    use cast::server::database::{
        self,
        entities::{feed, run},
    };
    let (root, state) = app().await?;
    let source = root.path().join("source");
    let main = commit_trigger_source(&source, true).await?;
    git_in(&source, &["checkout", "-q", "-b", "feature"]).await?;
    git_in(
        &source,
        &["commit", "-q", "--allow-empty", "-m", "test:feature"],
    )
    .await?;
    let feature = git_in(&source, &["rev-parse", "HEAD"]).await?;
    git_in(&source, &["checkout", "-q", "-b", "fork", "main"]).await?;
    git_in(
        &source,
        &["commit", "-q", "--allow-empty", "-m", "test:from a fork"],
    )
    .await?;
    let fork = git_in(&source, &["rev-parse", "HEAD"]).await?;
    git_in(&source, &["update-ref", "refs/pull/2/head", &fork]).await?;
    git_in(&source, &["checkout", "-q", "--detach", "main"]).await?;
    git_in(
        &source,
        &["commit", "-q", "--allow-empty", "-m", "test:only tagged"],
    )
    .await?;
    let tagged = git_in(&source, &["rev-parse", "HEAD"]).await?;
    git_in(&source, &["tag", "-a", "v9", "-m", "v9"]).await?;
    git_in(&source, &["update-ref", "refs/pull/4/head", &tagged]).await?;
    git_in(&source, &["checkout", "-q", "main"]).await?;
    git_in(&source, &["branch", "-q", "-D", "fork"]).await?;
    database::add_repo(&state.db, serde_json::from_value(json!({
        "url": url::Url::from_directory_path(&source).unwrap().as_str(), "owner":"team", "name":"project"
    }))?, "fixture").await?;
    let (token, _) = issue(
        &state,
        "team/*",
        Permissions {
            control: true,
            ..Default::default()
        },
    )
    .await?;
    let app = router(state.clone());
    let send = |body: Value| {
        let app = app.clone();
        let token = token.clone();
        async move {
            let response = app
                .oneshot(request(
                    "POST",
                    "/api/v1/repos/team/project/triggers",
                    Some(&token),
                    body,
                ))
                .await?;
            let status = response.status();
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
            Ok::<_, anyhow::Error>((status, body))
        }
    };
    let same = json!({"kind": "change", "ref": "refs/heads/feature", "commit": feature,
        "change": {"id": "1", "base_ref": "refs/heads/main", "head_ref": "refs/heads/feature", "meta": {"title": "Feature"}}});
    let (status, body) = send(same.clone()).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["action"], "queued");
    let trusted = run::Entity::find_by_id(body["run_id"].as_str().unwrap())
        .one(&state.db)
        .await?
        .unwrap();
    assert_eq!(trusted.branch, "feature");
    let event = cast::server::rules::event(&state, &trusted.id)
        .await?
        .unwrap();
    assert!(event.trusted());
    assert_eq!(event.change.as_ref().unwrap().meta["title"], "Feature");
    assert_eq!(event.base_commit.as_deref(), Some(main.as_str()));
    assert_eq!(send(same).await?.1["action"], "existing");
    let foreign = json!({"kind": "change", "ref": "refs/pull/2/head", "commit": fork,
        "change": {"id": "2", "base_ref": "refs/heads/main"}});
    let (_, body) = send(foreign).await?;
    let untrusted = run::Entity::find_by_id(body["run_id"].as_str().unwrap())
        .one(&state.db)
        .await?
        .unwrap();
    assert_eq!(untrusted.branch, "refs/pull/2/head");
    assert!(!cast::server::rules::trusted(&state, &untrusted.id).await?);
    let released = json!({"kind": "change", "ref": "refs/pull/4/head", "commit": tagged,
        "change": {"id": "4", "base_ref": "refs/heads/main"}});
    let (_, body) = send(released).await?;
    let released = run::Entity::find_by_id(body["run_id"].as_str().unwrap())
        .one(&state.db)
        .await?
        .unwrap();
    assert_eq!(
        released.branch, "v9",
        "a tagged commit is trusted under its tag"
    );
    let event = cast::server::rules::event(&state, &released.id)
        .await?
        .unwrap();
    assert!(event.trusted());
    assert_eq!(
        event.change.unwrap().head_ref.as_deref(),
        Some("refs/tags/v9")
    );
    let mirror = root.path().join("sources").join(&untrusted.repo_id);
    assert_eq!(
        git_in(&mirror, &["rev-parse", "refs/cast/changes/2"]).await?,
        fork
    );
    let stale = json!({"kind": "change", "ref": "refs/pull/2/head", "commit": main,
        "change": {"id": "2", "base_ref": "refs/heads/main"}});
    assert_eq!(send(stale).await?.1["ignored"], true);
    for bad in [
        json!({"kind": "change", "ref": "refs/pull/3/head", "commit": fork, "change": {"id": "3"}}),
        json!({"kind": "change", "ref": "refs/pull/3/head", "commit": fork, "change": {"id": "x y", "base_ref": "refs/heads/main"}}),
        json!({"kind": "change", "ref": "refs/pull/2/head", "commit": fork, "change": {"id": "3", "base_ref": "refs/heads/gone"}}),
        json!({"kind": "push", "ref": "refs/heads/main", "commit": main, "change": {"id": "3"}}),
    ] {
        assert_eq!(send(bad).await?.0, StatusCode::BAD_REQUEST);
    }
    let created = feed::Entity::find().all(&state.db).await?;
    let untrusted_event = created
        .iter()
        .find(|event| event.run_id.as_deref() == Some(untrusted.id.as_str()))
        .unwrap();
    assert_eq!(untrusted_event.data["trusted"], false);
    assert_eq!(untrusted_event.data["change"]["id"], "2");
    let closed = json!({"kind": "change.closed", "change": {"id": "2"}});
    assert_eq!(send(closed).await?.1["cancelled"], 1);
    let after = run::Entity::find_by_id(&untrusted.id)
        .one(&state.db)
        .await?
        .unwrap();
    assert_eq!(after.status, "cancelled");
    assert_eq!(
        run::Entity::find_by_id(&trusted.id)
            .one(&state.db)
            .await?
            .unwrap()
            .status,
        "queued"
    );
    Ok(())
}

async fn push_trigger(
    state: &AppState,
    token: &str,
    reference: &str,
    commit: &str,
) -> Result<Value> {
    let body = json!({"kind": "push", "ref": reference, "commit": commit});
    let path = "/api/v1/repos/team/project/triggers";
    let response = router(state.clone())
        .oneshot(request("POST", path, Some(token), body))
        .await?;
    anyhow::ensure!(
        response.status() == StatusCode::ACCEPTED,
        "trigger returned {}",
        response.status()
    );
    Ok(serde_json::from_slice(
        &to_bytes(response.into_body(), 65536).await?,
    )?)
}

async fn trigger_repository(
    state: &AppState,
    source: &std::path::Path,
) -> Result<(cast::server::database::entities::repo::Model, String)> {
    let repository = cast::server::database::add_repo(&state.db, serde_json::from_value(json!({
        "url": url::Url::from_directory_path(source).unwrap().as_str(), "owner": "team", "name": "project"
    }))?, "fixture").await?;
    let trigger = Permissions {
        trigger: true,
        ..Default::default()
    };
    let (token, _) = issue(state, "team/*", trigger).await?;
    Ok((repository, token))
}

#[tokio::test]
async fn trigger_admission_limits_are_atomic_and_retention_keeps_pending_work() -> Result<()> {
    use cast::server::database::{self, entities::trigger_delivery};
    use sea_orm::{ConnectionTrait, PaginatorTrait, Statement, sea_query::Expr};
    let (_root, state) = shared_app().await?;
    database_repo(&state).await?;
    let repository = database::find_repo(&state.db, "team", "project")
        .await?
        .unwrap();
    let trigger = Permissions {
        trigger: true,
        ..Default::default()
    };
    let (token, _) = issue(&state, "team/*", trigger).await?;
    for start in (0..9999).step_by(250) {
        let rows = (start..(start + 250).min(9999)).map(|index| trigger_delivery::ActiveModel {
            id: Set(format!("seed-{index}")),
            provider: Set("fixture".into()),
            body_hash: Set("hash".into()),
            repo_id: Set(repository.id.clone()),
            repo_url: Set(repository.url.clone()),
            branch: Set("main".into()),
            commit: Set("a".repeat(40)),
            status: Set("pending".into()),
            attempts: Set(0),
            next_attempt_at: Set(i64::MAX),
            received_at: Set(0),
            last_error: Set(None),
        });
        trigger_delivery::Entity::insert_many(rows)
            .exec(&state.db)
            .await?;
    }
    let push = |commit: char| {
        let body = json!({"kind": "push", "ref": "refs/heads/main", "commit": commit.to_string().repeat(40)});
        request(
            "POST",
            "/api/v1/repos/team/project/triggers",
            Some(&token),
            body,
        )
    };
    let count = || trigger_delivery::Entity::find().count(&state.db);
    let second = AppState::connect((*state.config).clone()).await?;
    let (left, right) = tokio::join!(
        router(state.clone()).oneshot(push('1')),
        router(second).oneshot(push('2')),
    );
    let mut statuses = [left?.status(), right?.status()];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::ACCEPTED, StatusCode::TOO_MANY_REQUESTS]
    );
    assert_eq!(count().await?, 10000);
    trigger_delivery::ActiveModel {
        id: Set("seed-0".into()),
        status: Set("processed".into()),
        ..Default::default()
    }
    .update(&state.db)
    .await?;
    assert_eq!(
        router(state.clone()).oneshot(push('3')).await?.status(),
        StatusCode::ACCEPTED
    );
    let kept = |id: &'static str| trigger_delivery::Entity::find_by_id(id).one(&state.db);
    assert!(
        kept("seed-0").await?.is_none(),
        "old finished work is pruned"
    );
    assert!(kept("seed-1").await?.is_some(), "old pending work is kept");
    assert_eq!(count().await?, 10000);
    trigger_delivery::Entity::update_many()
        .col_expr(trigger_delivery::Column::Status, Expr::value("processed"))
        .col_expr(
            trigger_delivery::Column::ReceivedAt,
            Expr::value(database::now()),
        )
        .exec(&state.db)
        .await?;
    state.db.execute(Statement::from_string(state.db.get_database_backend(),
        "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 90000) \
         INSERT INTO trigger_delivery (id, provider, body_hash, repo_id, repo_url, branch, \"commit\", status, attempts, next_attempt_at, received_at) \
         SELECT 'retained-' || CAST(x AS TEXT), 'fixture', 'hash', 'missing', 'https://example.org/repo', 'main', 'commit', 'processed', 0, 0, 9223372036854775807 FROM n"
    )).await?;
    assert_eq!(count().await?, 100000);
    assert_eq!(
        router(state.clone()).oneshot(push('4')).await?.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(count().await?, 100000);
    Ok(())
}

#[tokio::test]
async fn stale_trigger_hints_never_replace_newer_work_and_failed_fetches_retry() -> Result<()> {
    use cast::server::{
        database::{
            self,
            entities::{run, trigger_delivery},
        },
        triggers::process_one,
    };
    use sea_orm::{ColumnTrait, PaginatorTrait, QueryFilter};
    let (root, state) = shared_app().await?;
    let source = root.path().join("source");
    let first = commit_trigger_source(&source, true).await?;
    let (repository, token) = trigger_repository(&state, &source).await?;
    let main = "refs/heads/main";
    assert_eq!(
        push_trigger(&state, &token, main, &first).await?["queued"],
        true
    );
    let second = commit_trigger_source(&source, false).await?;
    cast::server::pipeline::enqueue(&state, &repository.id, "main", &second)
        .await?
        .unwrap();
    assert!(process_one(&state).await?);
    let stale = trigger_delivery::Entity::find()
        .one(&state.db)
        .await?
        .unwrap();
    assert_eq!(stale.status, "ignored");
    let runs = run::Entity::find().all(&state.db).await?;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].commit, second);
    let third = commit_trigger_source(&source, false).await?;
    assert_eq!(
        push_trigger(&state, &token, main, &third).await?["queued"],
        true
    );
    let away = root.path().join("away");
    std::fs::rename(&source, &away)?;
    assert!(process_one(&state).await?);
    let failed = trigger_delivery::Entity::find()
        .filter(trigger_delivery::Column::Status.eq("pending"))
        .one(&state.db)
        .await?
        .unwrap();
    assert_eq!(failed.attempts, 1);
    assert!(failed.next_attempt_at > database::now());
    let error = failed.last_error.clone().unwrap_or_default();
    assert!(error.contains("verifying the triggered ref"), "{error}");
    assert!(
        !process_one(&state).await?,
        "the retry waits for its backoff"
    );
    std::fs::rename(&away, &source)?;
    trigger_delivery::ActiveModel {
        id: Set(failed.id.clone()),
        next_attempt_at: Set(0),
        ..Default::default()
    }
    .update(&state.db)
    .await?;
    let reopened = AppState::connect((*state.config).clone()).await?;
    assert!(process_one(&reopened).await?);
    let retried = trigger_delivery::Entity::find_by_id(&failed.id)
        .one(&state.db)
        .await?
        .unwrap();
    assert_eq!(
        (retried.status.as_str(), retried.attempts),
        ("processed", 2)
    );
    assert!(retried.last_error.is_none());
    let built = run::Entity::find()
        .filter(run::Column::Commit.eq(&third))
        .count(&state.db)
        .await?;
    assert_eq!(built, 1);
    Ok(())
}

#[tokio::test]
async fn trigger_dispatch_rechecks_registration_and_loaded_branch_policy_without_fetching()
-> Result<()> {
    use cast::server::{
        database::entities::{run, trigger_delivery},
        pipeline, rules,
        triggers::process_one,
    };
    use sea_orm::{ColumnTrait, PaginatorTrait, QueryFilter};
    let (root, state) = app().await?;
    let source = root.path().join("source");
    let head = commit_trigger_source(&source, true).await?;
    git_in(&source, &["branch", "release/one"]).await?;
    let (repository, token) = trigger_repository(&state, &source).await?;
    let release = "refs/heads/release/one";
    assert_eq!(
        push_trigger(&state, &token, release, &head).await?["ignored"],
        true
    );
    let mut settings = rules::settings(&state, &repository).await?;
    settings.config = json!({"branches": ["release/*"]});
    rules::save(&state, settings).await?;
    assert_eq!(
        push_trigger(&state, &token, release, &head).await?["queued"],
        true
    );
    assert!(process_one(&state).await?);
    let released = run::Entity::find()
        .filter(run::Column::Branch.eq("release/one"))
        .count(&state.db)
        .await?;
    assert_eq!(released, 1);
    let runs = run::Entity::find().count(&state.db).await?;
    std::fs::rename(&source, root.path().join("away"))?;
    for (case, letter) in [
        ("policy", "c"),
        ("source", "d"),
        ("disabled", "e"),
        ("deleted", "f"),
    ] {
        let commit = letter.repeat(40);
        let reference = if case == "policy" {
            release
        } else {
            "refs/heads/main"
        };
        let admitted = push_trigger(&state, &token, reference, &commit).await?;
        assert_eq!(admitted["queued"], true, "{case}");
        let mut registration = sea_orm::IntoActiveModel::into_active_model(repository.clone());
        match case {
            "policy" => {
                let mut settings = rules::settings(&state, &repository).await?;
                settings.config = json!({"branches": []});
                settings.resolved = None;
                settings.source_head = None;
                rules::save(&state, settings).await?;
            }
            "source" => {
                registration.url = Set(format!("{}moved/", repository.url));
                registration.update(&state.db).await?;
            }
            "disabled" => {
                registration.url = Set(repository.url.clone());
                registration.enabled = Set(false);
                registration.update(&state.db).await?;
            }
            "deleted" => {
                assert!(cast::server::roots::delete_repo(&state, &repository.id).await?);
            }
            _ => unreachable!(),
        }
        assert!(process_one(&state).await?, "{case}");
        let row = trigger_delivery::Entity::find()
            .filter(trigger_delivery::Column::Commit.eq(&commit))
            .one(&state.db)
            .await?
            .unwrap();
        assert_eq!(
            (row.status.as_str(), row.last_error),
            ("ignored", None),
            "{case}"
        );
        if matches!(case, "disabled" | "deleted") {
            let enqueued = pipeline::enqueue(&state, &repository.id, "main", &commit).await?;
            assert!(enqueued.is_none(), "{case}");
        }
        if case == "disabled" {
            let mut enabled = sea_orm::IntoActiveModel::into_active_model(repository.clone());
            enabled.enabled = Set(true);
            enabled.update(&state.db).await?;
        }
        if case != "deleted" {
            assert_eq!(run::Entity::find().count(&state.db).await?, runs, "{case}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn reprocessed_triggers_and_concurrent_enqueues_start_one_run() -> Result<()> {
    use cast::server::{
        database::entities::{run, trigger_delivery},
        triggers::process_one,
    };
    use sea_orm::{ColumnTrait, PaginatorTrait, QueryFilter};
    let (root, state) = shared_app().await?;
    let source = root.path().join("source");
    let head = commit_trigger_source(&source, true).await?;
    let (repository, token) = trigger_repository(&state, &source).await?;
    let admitted = push_trigger(&state, &token, "refs/heads/main", &head).await?;
    assert_eq!(admitted["queued"], true);
    let reopened = AppState::connect((*state.config).clone()).await?;
    assert!(process_one(&reopened).await?);
    let row = trigger_delivery::Entity::find()
        .one(&reopened.db)
        .await?
        .unwrap();
    assert_eq!(row.status, "processed");
    trigger_delivery::ActiveModel {
        id: Set(row.id),
        status: Set("pending".into()),
        next_attempt_at: Set(0),
        ..Default::default()
    }
    .update(&reopened.db)
    .await?;
    assert!(process_one(&reopened).await?);
    assert_eq!(run::Entity::find().count(&reopened.db).await?, 1);
    let next = commit_trigger_source(&source, false).await?;
    let mut enqueues = tokio::task::JoinSet::new();
    for _ in 0..12 {
        let (state, id, commit) = (reopened.clone(), repository.id.clone(), next.clone());
        enqueues.spawn(async move {
            cast::server::pipeline::enqueue(&state, &id, "main", &commit).await
        });
    }
    let mut inserted = 0;
    while let Some(result) = enqueues.join_next().await {
        inserted += usize::from(result??.is_some());
    }
    assert_eq!(inserted, 1);
    assert_eq!(run::Entity::find().count(&reopened.db).await?, 2);
    let queued = run::Entity::find()
        .filter(run::Column::Status.eq("queued"))
        .count(&reopened.db)
        .await?;
    assert_eq!(queued, 1);
    Ok(())
}
