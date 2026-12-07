use anyhow::{Result, ensure};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use muros::server::{
    AppState,
    api::router,
    config::Config,
    database::{
        self,
        entities::{repo, run},
    },
    pipeline,
};
use sea_orm::{ActiveModelTrait, Set};
use serde_json::json;
use tower::ServiceExt;

struct Fixture {
    _root: tempfile::TempDir,
    state: AppState,
    repo: repo::Model,
    head: String,
}

async fn fixture() -> Result<Fixture> {
    let root = tempfile::tempdir()?;
    let mut config = Config::default();
    config.state.path = root.path().join("state");
    config.build.gc_roots = root.path().join("roots");
    config.database.url = "sqlite::memory:".into();
    let state = AppState::connect(config).await?;
    let repo = database::add_repo(
        &state.db,
        serde_json::from_value(json!({
            "url": "https://forge.example/team/project.git", "owner": "alias", "name": "local-name"
        }))?,
        "test",
    )
    .await?;
    Ok(Fixture {
        _root: root,
        state,
        repo,
        head: "a".repeat(40),
    })
}

#[tokio::test]
async fn badges_use_latest_branch_state_without_reflecting_untrusted_text() -> Result<()> {
    let f = fixture().await?;
    let app = router(f.state.clone());
    let badge = |path: &str| {
        Request::builder()
            .uri(path)
            .header("host", "localhost:8090")
            .body(Body::empty())
            .unwrap()
    };
    for path in ["/badge/alias/local-name", "/badge/missing/repo.svg"] {
        assert_eq!(
            app.clone().oneshot(badge(path)).await?.status(),
            StatusCode::NOT_FOUND
        );
    }
    let response = app
        .clone()
        .oneshot(badge("/badge/alias/local-name.svg"))
        .await?;
    assert_eq!(response.headers()["content-type"], "image/svg+xml");
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    assert!(
        response.headers()["content-security-policy"]
            .to_str()?
            .contains("sandbox")
    );
    assert!(
        String::from_utf8(to_bytes(response.into_body(), 4096).await?.to_vec())?
            .contains("muros: unknown")
    );
    let first = pipeline::enqueue(&f.state, &f.repo.id, "main", &f.head)
        .await?
        .unwrap();
    for (status, text) in [
        ("queued", "queued"),
        ("evaluating", "evaluating"),
        ("building", "building"),
        ("succeeded", "passing"),
        ("failed", "failing"),
        ("cancelled", "cancelled"),
        ("<script>alert(1)</script>", "unknown"),
    ] {
        run::ActiveModel {
            id: Set(first.clone()),
            status: Set(status.into()),
            ..Default::default()
        }
        .update(&f.state.db)
        .await?;
        let response = app
            .clone()
            .oneshot(badge("/badge/alias/local-name.svg"))
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let svg = String::from_utf8(to_bytes(response.into_body(), 4096).await?.to_vec())?;
        assert!(svg.contains(&format!("muros: {text}")));
        assert!(!svg.contains("script"));
    }
    let branch = "<script>alert(1)</script>";
    let other = pipeline::enqueue(&f.state, &f.repo.id, branch, &f.head)
        .await?
        .unwrap();
    run::ActiveModel {
        id: Set(other),
        status: Set("succeeded".into()),
        ..Default::default()
    }
    .update(&f.state.db)
    .await?;
    let mut url = url::Url::parse("http://localhost:8090/badge/alias/local-name.svg")?;
    url.query_pairs_mut().append_pair("branch", branch);
    let response = app
        .clone()
        .oneshot(badge(&format!("{}?{}", url.path(), url.query().unwrap())))
        .await?;
    let svg = String::from_utf8(to_bytes(response.into_body(), 4096).await?.to_vec())?;
    assert!(svg.contains("muros: passing"));
    assert!(!svg.contains("script"));
    repo::ActiveModel {
        id: Set(f.repo.id.clone()),
        enabled: Set(false),
        ..Default::default()
    }
    .update(&f.state.db)
    .await?;
    let response = app.oneshot(badge("/badge/alias/local-name.svg")).await?;
    assert!(
        String::from_utf8(to_bytes(response.into_body(), 4096).await?.to_vec())?
            .contains("muros: disabled")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Chromium in the Nix dev shell; run make test-forge-browser"]
async fn browser_badges() -> Result<()> {
    let f = fixture().await?;
    for status in [
        "queued",
        "evaluating",
        "building",
        "succeeded",
        "failed",
        "cancelled",
    ] {
        let id = pipeline::enqueue(&f.state, &f.repo.id, status, &f.head)
            .await?
            .unwrap();
        run::ActiveModel {
            id: Set(id),
            status: Set(status.into()),
            ..Default::default()
        }
        .update(&f.state.db)
        .await?;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let app = router(f.state.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let result = tokio::process::Command::new(std::env::var("MUROS_TEST_NODE")?)
        .arg("../tests/forge-browser.cjs")
        .env("MUROS_FORGE_URL", format!("http://{address}"))
        .kill_on_drop(true)
        .status()
        .await;
    server.abort();
    let _ = server.await;
    ensure!(result?.success(), "badge browser checks failed");
    Ok(())
}
