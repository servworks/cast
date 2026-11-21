use std::{net::SocketAddr, sync::Arc};

use anyhow::Result;
use axum::{
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode},
    response::Response,
};
use muros_server::{
    AppState,
    api::router,
    config::{Config, Proxy},
    database::{
        self,
        entities::{job, job_runtime, log, run, token},
    },
    logs::LiveLog,
};
use sea_orm::{ActiveModelTrait, EntityTrait, Set};
use serde_json::json;
use tower::ServiceExt;

struct Fixture {
    _root: tempfile::TempDir,
    state: AppState,
    log: Arc<LiveLog>,
}
impl Fixture {
    async fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let mut config = Config::default();
        config.state.path = root.path().into();
        config.build.gc_roots = root.path().join("roots");
        config.build.ssh_key_runtime_dir = root.path().join("ssh");
        config.database.url = format!("sqlite://{}?mode=rwc", root.path().join("ui.db").display());
        if let Ok(base) = std::env::var("MUROS_TEST_UI_POSTGRES") {
            use sea_orm::{ConnectionTrait, Database, Statement};
            let db = Database::connect(&base).await?;
            let schema = format!("ui_test_{}", uuid::Uuid::new_v4().simple());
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
        let secret = root.path().join("secret");
        std::fs::write(&secret, [42; 32])?;
        config.token.hs256_secret_file = Some(secret);
        let secrets = root.path().join("secrets-key");
        std::fs::write(&secrets, "ab".repeat(32))?;
        config.secrets.key_file = Some(secrets);
        config.auth.proxy = Some(Proxy {
            header: "x-user".into(),
            groups_header: "x-groups".into(),
            trusted_proxies: vec!["127.0.0.1".parse()?],
            admin_group: "admin".into(),
        });
        let state = AppState::new(config).await?;
        let repo = database::add_repo(&state.db, serde_json::from_value(json!({"url":"https://example.org/team/project.git","owner":"team","name":"project"}))?, "fixture").await?;
        let now = database::now();
        let path = root.path().join("logs/fixture");
        let live = state
            .logs
            .create("log", path.clone(), 8 * 1024 * 1024)
            .await?;
        live.append(b"building checks.example\n<script>alert('log')</script>\n".to_vec())
            .await?;
        log::ActiveModel {
            id: Set("log".into()),
            path: Set(path.display().to_string()),
            size: Set(0),
            truncated: Set(false),
        }
        .insert(&state.db)
        .await?;
        run::ActiveModel {
            id: Set("run".into()),
            repo_id: Set(repo.id),
            branch: Set("main".into()),
            commit: Set("a".repeat(40)),
            tree_hash: Set(None),
            status: Set("failed".into()),
            created_at: Set(now),
            started_at: Set(Some(now - 16000)),
            finished_at: Set(Some(now)),
            eval_log_id: Set(Some("log".into())),
            config: Set(json!({})),
            error: Set(Some("<img src=x onerror=alert('run')>".into())),
        }
        .insert(&state.db)
        .await?;
        job::ActiveModel {
            id: Set("job".into()),
            run_id: Set("run".into()),
            attr: Set("checks.example".into()),
            system: Set("x86_64-linux".into()),
            drv_path: Set("/nix/store/00000000000000000000000000000000-example.drv".into()),
            outputs: Set(json!({})),
            cache_status: Set("notBuilt".into()),
            status: Set("failed".into()),
            builder: Set(None),
            started_at: Set(Some(now - 15000)),
            finished_at: Set(Some(now)),
            log_id: Set(Some("log".into())),
            error: Set(Some("Build exited with status 1".into())),
            attempts: Set(1),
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
        Ok(Self {
            _root: root,
            state,
            log: live,
        })
    }

    async fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        form: &[(&str, &str)],
    ) -> Result<Response> {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost:8090")
            .header("content-type", "application/x-www-form-urlencoded");
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form.iter().copied())
            .finish();
        let mut req = req.body(Body::from(body))?;
        req.extensions_mut()
            .insert(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>()?));
        Ok(router(self.state.clone()).oneshot(req).await?)
    }

    async fn session(&self) -> Result<(String, String)> {
        let response = self
            .request(
                "GET",
                "/",
                &[("x-user", "alice"), ("x-groups", "admin")],
                &[],
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers()["set-cookie"]
            .to_str()?
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let text = body(response).await?;
        let csrf = text
            .split("name=\"csrf\" value=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .to_owned();
        Ok((cookie, csrf))
    }
}

async fn body(response: Response) -> Result<String> {
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 8 * 1024 * 1024)
            .await?
            .to_vec(),
    )?)
}

#[tokio::test]
async fn public_pages_escape_content_and_hide_controls() -> Result<()> {
    let fixture = Fixture::new().await?;
    for path in [
        "/",
        "/repos/team/project",
        "/runs/run",
        "/jobs/job/log",
        "/runs/run/log",
        "/builders",
        "/settings",
    ] {
        let response = fixture.request("GET", path, &[], &[]).await?;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert!(
            response.headers()["content-security-policy"]
                .to_str()?
                .contains("frame-ancestors 'none'")
        );
        assert!(response.headers().get("set-cookie").is_none());
        let text = body(response).await?;
        assert!(text.contains("Sign in"));
        assert!(!text.contains("<form"), "{path}");
        assert!(!text.contains("<img"));
    }
    let text = body(fixture.request("GET", "/runs/run", &[], &[]).await?).await?;
    assert!(text.contains("&#60;img"));
    let notfound = fixture.request("GET", "/runs/missing", &[], &[]).await?;
    assert_eq!(notfound.status(), StatusCode::NOT_FOUND);
    assert!(body(notfound).await?.contains("does not exist"));
    Ok(())
}

#[tokio::test]
async fn forms_enforce_session_origin_role_and_confirmation() -> Result<()> {
    let fixture = Fixture::new().await?;
    let (cookie, csrf) = fixture.session().await?;
    let path = "/actions/repos/team/project/toggle";
    let fields = [("csrf", csrf.as_str()), ("enabled", "false")];
    for (headers, expected) in [
        (vec![], StatusCode::UNAUTHORIZED),
        (vec![("cookie", cookie.as_str())], StatusCode::UNAUTHORIZED),
        (
            vec![
                ("x-user", "alice"),
                ("x-groups", "admin"),
                ("origin", "http://localhost:8090"),
            ],
            StatusCode::FORBIDDEN,
        ),
        (
            vec![
                ("x-user", "alice"),
                ("x-groups", "admin"),
                ("cookie", cookie.as_str()),
                ("origin", "https://evil.example"),
            ],
            StatusCode::FORBIDDEN,
        ),
        (
            vec![
                ("x-user", "alice"),
                ("x-groups", "users"),
                ("cookie", cookie.as_str()),
                ("origin", "http://localhost:8090"),
            ],
            StatusCode::FORBIDDEN,
        ),
    ] {
        assert_eq!(
            fixture
                .request("POST", path, &headers, &fields)
                .await?
                .status(),
            expected
        );
    }
    let headers = [
        ("x-user", "alice"),
        ("x-groups", "admin"),
        ("cookie", cookie.as_str()),
        ("origin", "http://localhost:8090"),
    ];
    assert_eq!(
        fixture
            .request(
                "POST",
                path,
                &headers,
                &[("csrf", "wrong"), ("enabled", "false")]
            )
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        fixture
            .request("POST", path, &headers, &fields)
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    assert!(
        !database::find_repo(&fixture.state.db, "team", "project")
            .await?
            .unwrap()
            .enabled
    );
    let remove = "/actions/repos/team/project/remove";
    assert_eq!(
        fixture
            .request(
                "POST",
                remove,
                &headers,
                &[("csrf", &csrf), ("confirm", "wrong")]
            )
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert!(
        database::find_repo(&fixture.state.db, "team", "project")
            .await?
            .is_some()
    );
    Ok(())
}

#[tokio::test]
async fn form_controls_use_the_existing_restart_and_builder_services() -> Result<()> {
    let fixture = Fixture::new().await?;
    let (cookie, csrf) = fixture.session().await?;
    let headers = [
        ("x-user", "alice"),
        ("x-groups", "admin"),
        ("cookie", cookie.as_str()),
        ("origin", "http://localhost:8090"),
    ];
    assert_eq!(
        fixture
            .request(
                "POST",
                "/actions/jobs/job/restart",
                &headers,
                &[("csrf", &csrf)]
            )
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        job::Entity::find_by_id("job")
            .one(&fixture.state.db)
            .await?
            .unwrap()
            .status,
        "queued"
    );
    assert_eq!(
        fixture
            .request(
                "POST",
                "/actions/runs/run/restart",
                &headers,
                &[("csrf", &csrf)]
            )
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        fixture
            .request(
                "POST",
                "/actions/runs/run/cancel",
                &headers,
                &[("csrf", &csrf)]
            )
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    let fields = [
        ("csrf", csrf.as_str()),
        ("name", "remote"),
        ("address", "localhost:22"),
        ("user", "nix-ssh"),
        ("jobs", "2"),
        ("speed", "1"),
        ("features", "kvm"),
        ("systems", "x86_64-linux"),
        ("host_key", ""),
        ("enabled", "false"),
    ];
    assert_eq!(
        fixture
            .request("POST", "/actions/builders/save", &headers, &fields)
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    let builder = muros_server::builders::get(&fixture.state, "remote")
        .await?
        .unwrap();
    assert_eq!(builder.jobs, 2);
    assert!(builder.systems.contains("x86_64-linux"));
    assert!(!builder.enabled);
    assert_eq!(
        fixture
            .request(
                "POST",
                "/actions/builders/remote/remove",
                &headers,
                &[("csrf", &csrf), ("confirm", "remote")]
            )
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    assert!(
        muros_server::builders::get(&fixture.state, "remote")
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn secrets_and_cache_allowlists_are_managed_from_the_pages() -> Result<()> {
    let fixture = Fixture::new().await?;
    let (cookie, csrf) = fixture.session().await?;
    let headers = [
        ("x-user", "alice"),
        ("x-groups", "admin"),
        ("cookie", cookie.as_str()),
        ("origin", "http://localhost:8090"),
    ];
    let session = (&fixture, &headers[..], csrf.as_str());
    let fields = [
        ("name", "DEPLOY_KEY"),
        ("value", "hunter2-value"),
        ("refs", "main, v*"),
    ];
    assert_eq!(
        post(session, "/actions/repos/team/project/secrets", &fields).await?,
        StatusCode::SEE_OTHER
    );
    let fields = [("name", "SHARED"), ("value", "global-value"), ("refs", "")];
    assert_eq!(
        post(session, "/actions/secrets", &fields).await?,
        StatusCode::SEE_OTHER
    );
    let fields = [("name", "lower"), ("value", "x"), ("refs", "")];
    assert_eq!(
        post(session, "/actions/secrets", &fields).await?,
        StatusCode::BAD_REQUEST
    );
    let fields = [("caches", "main, staging")];
    assert_eq!(
        post(session, "/actions/repos/team/project/caches", &fields).await?,
        StatusCode::SEE_OTHER
    );

    let rules = body(
        fixture
            .request("GET", "/repos/team/project/settings", &headers, &[])
            .await?,
    )
    .await?;
    assert!(
        rules.contains("<code>DEPLOY_KEY</code>") && rules.contains("main, v*"),
        "{rules}"
    );
    assert!(!rules.contains("hunter2-value"));
    assert!(rules.contains("Publishing is limited to: <code>main, staging</code>"));
    let settings = body(fixture.request("GET", "/settings", &headers, &[]).await?).await?;
    assert!(
        settings.contains("<code>SHARED</code>") && settings.contains("none (no ref may use it)")
    );
    assert!(!settings.contains("global-value"));

    let delete = "/actions/repos/team/project/secrets/DEPLOY_KEY/delete";
    assert_eq!(post(session, delete, &[]).await?, StatusCode::SEE_OTHER);
    assert_eq!(
        post(session, "/actions/secrets/SHARED/delete", &[]).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post(session, "/actions/secrets/SHARED/delete", &[]).await?,
        StatusCode::NOT_FOUND
    );
    let clear = "/actions/repos/team/project/caches/clear";
    assert_eq!(post(session, clear, &[]).await?, StatusCode::SEE_OTHER);
    let rules = body(
        fixture
            .request("GET", "/repos/team/project/settings", &headers, &[])
            .await?,
    )
    .await?;
    assert!(rules.contains("No repository secrets.") && rules.contains("may publish to any cache"));

    let anonymous = body(
        fixture
            .request("GET", "/repos/team/project/settings", &[], &[])
            .await?,
    )
    .await?;
    assert!(!anonymous.contains("Job secrets"));
    Ok(())
}

/// Posts a form with the session's CSRF token and returns the status.
async fn post(
    (fixture, headers, csrf): (&Fixture, &[(&str, &str)], &str),
    path: &str,
    fields: &[(&str, &str)],
) -> Result<StatusCode> {
    let mut fields = fields.to_vec();
    fields.push(("csrf", csrf));
    Ok(fixture
        .request("POST", path, headers, &fields)
        .await?
        .status())
}

#[tokio::test]
async fn tokens_are_scoped_not_stored_and_revocable() -> Result<()> {
    let fixture = Fixture::new().await?;
    let (cookie, csrf) = fixture.session().await?;
    let headers = [
        ("x-user", "alice"),
        ("x-groups", "admin"),
        ("cookie", cookie.as_str()),
        ("origin", "http://localhost:8090"),
    ];
    let fields = [
        ("csrf", csrf.as_str()),
        ("name", "test"),
        ("subject", "automation"),
        ("scope", "team/*"),
        ("permission", "control"),
        ("days", "1"),
    ];
    let response = fixture
        .request("POST", "/actions/tokens/issue", &headers, &fields)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let text = body(response).await?;
    let encoded = text
        .split("\n\neyJ")
        .nth(1)
        .unwrap()
        .split('<')
        .next()
        .unwrap();
    let encoded = format!("eyJ{encoded}");
    let claims = fixture.state.token_key.as_ref().unwrap().verify(&encoded)?;
    assert!(claims.allows("team/project", muros_token::Permission::Control));
    assert!(!claims.allows("other/project", muros_token::Permission::Control));
    assert!(!claims.is_server_admin());
    let rows = token::Entity::find().all(&fixture.state.db).await?;
    assert_eq!(rows.len(), 1);
    assert!(!serde_json::to_string(&rows)?.contains(&encoded));
    let bearer = format!("Bearer {encoded}");
    assert_eq!(
        fixture
            .request(
                "POST",
                "/actions/tokens/issue",
                &[("authorization", &bearer)],
                &fields
            )
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        fixture
            .request(
                "POST",
                &format!("/actions/tokens/{}/revoke", claims.jti),
                &headers,
                &[("csrf", &csrf)]
            )
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        fixture
            .request("GET", "/auth/me", &[("authorization", &bearer)], &[])
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    Ok(())
}

#[tokio::test]
async fn latest_run_is_deterministic_and_page_input_is_bounded() -> Result<()> {
    let fixture = Fixture::new().await?;
    let original = run::Entity::find_by_id("run")
        .one(&fixture.state.db)
        .await?
        .unwrap();
    let mut newer: run::ActiveModel = original.into();
    newer.id = Set("z-run".into());
    newer.commit = Set("b".repeat(40));
    newer.status = Set("succeeded".into());
    newer.insert(&fixture.state.db).await?;
    let text = body(fixture.request("GET", "/", &[], &[]).await?).await?;
    assert!(text.contains("succeeded"));
    assert!(!text.contains("failed"));
    assert_eq!(
        fixture
            .request("GET", "/?page=10001", &[], &[])
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert!(
        body(fixture.request("GET", "/?page=1", &[], &[]).await?)
            .await?
            .contains("Previous")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the Nix dev shell and Chromium; run make test-ui"]
async fn browser_ui() -> Result<()> {
    let mut fixture = Fixture::new().await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    Arc::make_mut(&mut fixture.state.config).api_endpoint = format!("http://{address}/").parse()?;
    let finish = fixture.log.clone();
    let app = router(fixture.state.clone())
        .route(
            "/oauth2/sign_out",
            axum::routing::get(|| async { "Signed out of fixture proxy" }),
        )
        .route(
            "/fixture/finish",
            axum::routing::post(move || {
                let live = finish.clone();
                async move {
                    live.append(vec![0xe2, 0x82]).await.unwrap();
                    live.append(vec![0xac]).await.unwrap();
                    live.close().await.unwrap();
                    StatusCode::OK
                }
            }),
        );
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    });
    let live = fixture.log.clone();
    let streamer = tokio::spawn(async move {
        for count in 0..300 {
            live.append(format!("building step {count}\n").into_bytes())
                .await?;
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        live.close().await?;
        anyhow::Ok(())
    });
    let result = tokio::process::Command::new(std::env::var("MUROS_TEST_NODE")?)
        .arg("../tests/ui-browser.cjs")
        .env("MUROS_UI_URL", format!("http://{address}"))
        .kill_on_drop(true)
        .status()
        .await;
    streamer.abort();
    server.abort();
    let _ = streamer.await;
    let _ = server.await;
    assert!(result?.success(), "browser checks failed");
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Nix shell Chromium and Python runtimes"]
async fn hive_parity() -> Result<()> {
    let mut fixture = Fixture::new().await?;
    let source = fixture._root.path().join("trigger-source");
    std::fs::create_dir(&source)?;
    for args in [
        vec!["init", "-b", "main"],
        vec![
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-m",
            "test:trigger source",
        ],
    ] {
        let status = muros::git::Git::default()
            .command()
            .arg("-C")
            .arg(&source)
            .args(args)
            .status()
            .await?;
        anyhow::ensure!(status.success(), "trigger source setup failed");
    }
    use sea_orm::{ColumnTrait, QueryFilter, sea_query::Expr};
    database::entities::repo::Entity::update_many()
        .col_expr(
            database::entities::repo::Column::Url,
            Expr::value(url::Url::from_directory_path(&source).unwrap().to_string()),
        )
        .filter(database::entities::repo::Column::Owner.eq("team"))
        .exec(&fixture.state.db)
        .await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let key = fixture._root.path().join("builder-key");
    std::fs::write(&key, "fixture-key")?;
    let config = Arc::make_mut(&mut fixture.state.config);
    config.api_endpoint = "http://127.0.0.1:18091/".parse()?;
    config.auth.proxy.as_mut().unwrap().header = "X-Forwarded-Preferred-Username".into();
    config.auth.proxy.as_mut().unwrap().groups_header = "X-Forwarded-Groups".into();
    config.build.ssh_key_file = Some(key);
    let app = router(fixture.state.clone());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    });
    let result = tokio::process::Command::new(std::env::var("MUROS_TEST_NODE")?)
        .arg("../tests/hive-parity.cjs")
        .env("CI_API", format!("http://{address}"))
        .env("CI_DATABASE", fixture._root.path().join("ui.db"))
        .env(
            "CI_TRIGGER_HEAD",
            muros::git::Git::default().head(&source).await?,
        )
        .kill_on_drop(true)
        .status()
        .await;
    server.abort();
    let _ = server.await;
    assert!(result?.success(), "original Hive parity checks failed");
    Ok(())
}

#[tokio::test]
async fn declared_inputs_offer_a_run_form_that_rejects_unknown_fields() -> Result<()> {
    let fixture = Fixture::new().await?;
    let repo = database::find_repo(&fixture.state.db, "team", "project")
        .await?
        .unwrap();
    let mut record = muros_server::rules::settings(&fixture.state, &repo).await?;
    let config = muros::repo_config::RepoConfig {
        inputs: Some(vec![
            muros::schedule::Input {
                name: "seconds".into(),
                default: Some("600".into()),
                description: "fuzz <time>".into(),
            },
            muros::schedule::Input {
                name: "target".into(),
                default: None,
                description: String::new(),
            },
        ]),
        ..Default::default()
    };
    record.resolved = Some(config.snapshot()?);
    muros_server::rules::save(&fixture.state, record).await?;
    let (cookie, csrf) = fixture.session().await?;
    let headers = [
        ("x-user", "alice"),
        ("x-groups", "admin"),
        ("cookie", cookie.as_str()),
        ("origin", "http://localhost:8090"),
    ];
    let text = body(
        fixture
            .request("GET", "/repos/team/project", &headers, &[])
            .await?,
    )
    .await?;
    assert!(text.contains("Run with inputs"), "{text}");
    assert!(text.contains("name=\"input.seconds\" value=\"600\""));
    assert!(text.contains("name=\"input.target\" value=\"\" required"));
    assert!(text.contains("fuzz &#60;time&#62;"));
    let public = body(
        fixture
            .request("GET", "/repos/team/project", &[], &[])
            .await?,
    )
    .await?;
    assert!(!public.contains("Run with inputs"));
    let path = "/actions/repos/team/project/dispatch";
    let response = fixture
        .request("POST", path, &headers, &[("csrf", &csrf), ("other", "x")])
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response = fixture
        .request(
            "POST",
            path,
            &headers,
            &[("csrf", "wrong"), ("input.target", "x")],
        )
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
async fn interrupted_jobs_offer_restart_while_their_run_is_open() -> Result<()> {
    let fixture = Fixture::new().await?;
    let mut parent: run::ActiveModel = run::Entity::find_by_id("run")
        .one(&fixture.state.db)
        .await?
        .unwrap()
        .into();
    parent.status = Set("building".into());
    parent.finished_at = Set(None);
    parent.update(&fixture.state.db).await?;
    let (cookie, _) = fixture.session().await?;
    let headers = [
        ("x-user", "alice"),
        ("x-groups", "admin"),
        ("cookie", cookie.as_str()),
    ];
    let form = "/actions/jobs/job/restart";
    let page = body(fixture.request("GET", "/runs/run", &headers, &[]).await?).await?;
    assert!(!page.contains(form), "{page}");
    let mut row: job::ActiveModel = job::Entity::find_by_id("job")
        .one(&fixture.state.db)
        .await?
        .unwrap()
        .into();
    row.attr = Set("@job::deploy".into());
    row.status = Set("interrupted".into());
    row.update(&fixture.state.db).await?;
    let page = body(fixture.request("GET", "/runs/run", &headers, &[]).await?).await?;
    assert!(page.contains(form), "{page}");
    Ok(())
}

#[tokio::test]
async fn ci_jobs_list_link_and_serve_named_artifacts() -> Result<()> {
    let fixture = Fixture::new().await?;
    let mut row: job::ActiveModel = job::Entity::find_by_id("job")
        .one(&fixture.state.db)
        .await?
        .unwrap()
        .into();
    row.attr = Set("@job::deploy".into());
    row.update(&fixture.state.db).await?;
    let missing = fixture
        .request("GET", "/api/v1/jobs/job/artifacts", &[], &[])
        .await?;
    assert_eq!(body(missing).await?, "[]");
    let archive = muros_server::ci::artifact_file(&fixture.state, "run", "deploy", "dist");
    let directory = archive.parent().unwrap();
    std::fs::create_dir_all(directory)?;
    std::fs::write(&archive, vec![7u8; 2048])?;
    std::fs::write(
        directory.join("index.json"),
        r#"[{"name":"dist","size":2048,"files":1,"nix_linked":["./bin/app"]},{"name":"gone","size":1}]"#,
    )?;
    let listed: serde_json::Value = serde_json::from_str(
        &body(
            fixture
                .request("GET", "/api/v1/jobs/job/artifacts", &[], &[])
                .await?,
        )
        .await?,
    )?;
    assert_eq!(
        listed,
        json!([{"name": "dist", "size": 2048, "files": 1, "nix_linked": ["./bin/app"]}])
    );
    let download = fixture
        .request("GET", "/api/v1/jobs/job/artifacts/dist", &[], &[])
        .await?;
    assert_eq!(download.status(), StatusCode::OK);
    assert_eq!(
        download.headers()["content-disposition"],
        "attachment; filename=\"dist.tar\""
    );
    assert_eq!(body(download).await?.len(), 2048);
    for name in ["gone", "index", "..", "deploy"] {
        let path = format!("/api/v1/jobs/job/artifacts/{name}");
        let response = fixture.request("GET", &path, &[], &[]).await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{name}");
    }
    let page = body(fixture.request("GET", "/runs/run", &[], &[]).await?).await?;
    assert!(
        page.contains("href=\"/api/v1/jobs/job/artifacts/dist\" download>dist</a> (2.0 KiB)"),
        "{page}"
    );
    assert!(page.contains("./bin/app\">nix-linked</span>"), "{page}");
    Ok(())
}

#[tokio::test]
async fn pages_and_listings_stay_fast_with_100_000_runs() -> Result<()> {
    use sea_orm::{EntityTrait, TransactionTrait};
    let fixture = Fixture::new().await?;
    let repo = database::find_repo(&fixture.state.db, "team", "project")
        .await?
        .unwrap();
    let now = database::now();
    for batch in 0..100 {
        let transaction = fixture.state.db.begin().await?;
        run::Entity::insert_many((0..1000).map(|index| {
            let number = batch * 1000 + index;
            run::ActiveModel {
                id: Set(format!("bulk-{number:06}")),
                repo_id: Set(repo.id.clone()),
                branch: Set(format!("branch-{}", number % 50)),
                commit: Set(format!("{number:040x}")),
                tree_hash: Set(None),
                status: Set("succeeded".into()),
                created_at: Set(now - i64::from(number)),
                started_at: Set(None),
                finished_at: Set(Some(now)),
                eval_log_id: Set(None),
                config: Set(json!({})),
                error: Set(None),
            }
        }))
        .exec(&transaction)
        .await?;
        transaction.commit().await?;
    }
    for path in [
        "/",
        "/repos/team/project",
        "/api/v1/runs",
        "/api/v1/repos/team/project/runs",
    ] {
        let started = std::time::Instant::now();
        let response = fixture.request("GET", path, &[], &[]).await?;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "{path} took {elapsed:?}"
        );
    }
    Ok(())
}
