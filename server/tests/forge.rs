use std::{
    path::{Path as FsPath, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Result, ensure};
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Path, State},
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use hmac::{Hmac, Mac};
use muros_server::{
    AppState,
    api::router,
    config::Config,
    database::{
        self,
        entities::{hook_delivery, repo, run},
    },
    forge::{Instance, Kind},
    pipeline,
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, Set, sea_query::Expr,
};
use serde_json::{Value, json};
use sha2::Sha256;
use tower::ServiceExt;

const SECRET: &[u8] = b"test-webhook-secret-value";

#[derive(Clone)]
struct Source {
    root: PathBuf,
    failing: Arc<AtomicBool>,
    hits: Arc<AtomicUsize>,
}

async fn file(State(source): State<Source>, Path(path): Path<String>) -> Response {
    source.hits.fetch_add(1, Ordering::SeqCst);
    if source.failing.load(Ordering::SeqCst) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if !FsPath::new(&path)
        .components()
        .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    match tokio::fs::read(source.root.join(path)).await {
        Ok(bytes) => ([("content-type", "text/plain")], bytes).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn git(directory: &FsPath, args: &[&str]) -> Result<String> {
    let output = muros::git::Git::default()
        .command()
        .arg("-C")
        .arg(directory)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
        ])
        .args(args)
        .output()
        .await?;
    ensure!(
        output.status.success(),
        "git: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().into())
}

struct Fixture {
    _root: tempfile::TempDir,
    state: AppState,
    repo: repo::Model,
    kind: Kind,
    source: Source,
    task: tokio::task::JoinHandle<()>,
    head: String,
    html_url: String,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fixture {
    fn payload(&self, branch: &str, commit: &str) -> Value {
        json!({"repository":{"full_name":"team/project", "html_url":self.html_url,
            "clone_url":"http://untrusted.invalid/do-not-fetch.git"},
            "ref":format!("refs/heads/{branch}"), "after":commit})
    }

    async fn send(&self, id: &str, payload: Value) -> Result<Response> {
        Ok(router(self.state.clone())
            .oneshot(signed(
                self.kind,
                id,
                "push",
                &serde_json::to_vec(&payload)?,
                SECRET,
            ))
            .await?)
    }

    async fn advance(&self) -> Result<String> {
        let work = self.source.root.parent().unwrap();
        git(work, &["commit", "--allow-empty", "-m", "next"]).await?;
        git(work, &["update-server-info"]).await?;
        git(work, &["rev-parse", "HEAD"]).await
    }
}

async fn fixture(kind: Kind) -> Result<Fixture> {
    let root = tempfile::tempdir()?;
    let work = root.path().join("work");
    std::fs::create_dir(&work)?;
    git(&work, &["init", "--quiet", "--initial-branch=main"]).await?;
    git(&work, &["commit", "--allow-empty", "-m", "first"]).await?;
    git(&work, &["update-server-info"]).await?;
    let head = git(&work, &["rev-parse", "HEAD"]).await?;
    let source = Source {
        root: work.join(".git"),
        failing: Arc::default(),
        hits: Arc::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}/", listener.local_addr()?);
    let routes = Router::new()
        .route("/team/project.git/{*path}", get(file))
        .with_state(source.clone());
    let task = tokio::spawn(async move {
        axum::serve(listener, routes).await.unwrap();
    });
    let secret = root.path().join("hook-secret");
    std::fs::write(&secret, SECRET)?;
    let mut config = Config::default();
    config.state.path = root.path().join("state");
    config.build.gc_roots = root.path().join("roots");
    config.database.url = format!(
        "sqlite://{}?mode=rwc",
        root.path().join("forge.db").display()
    );
    if let Ok(base) = std::env::var("MUROS_TEST_FORGE_POSTGRES") {
        use sea_orm::{ConnectionTrait, Database, Statement};
        let db = Database::connect(&base).await?;
        let schema = format!("forge_test_{}", uuid::Uuid::new_v4().simple());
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
    config.forges.insert(
        "local".into(),
        Instance {
            kind,
            origin: origin.parse()?,
            api_endpoint: format!("{origin}api/v1/").parse()?,
            webhook_secret_file: Some(secret),
            token_file: None,
            status_context: "muros".into(),
        },
    );
    let state = AppState::connect(config).await?;
    let repo = database::add_repo(&state.db, serde_json::from_value(json!({
        "url":format!("{origin}team/project.git"), "owner":"alias", "name":"local-name", "forge":kind.as_str()
    }))?, "test").await?;
    Ok(Fixture {
        _root: root,
        state,
        repo,
        kind,
        source,
        task,
        head,
        html_url: format!("{origin}team/project"),
    })
}

fn signed(kind: Kind, id: &str, event: &str, body: &[u8], secret: &[u8]) -> Request<Body> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
    mac.update(body);
    let hash = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let (name, value) = match kind {
        Kind::Github => ("x-hub-signature-256", format!("sha256={hash}")),
        Kind::Gitea => ("x-gitea-signature", hash),
    };
    Request::builder()
        .method("POST")
        .uri(format!("/api/v1/hooks/{}", kind.as_str()))
        .header("host", "localhost:8090")
        .header("content-type", "application/json")
        .header(format!("x-{}-event", kind.as_str()), event)
        .header(format!("x-{}-delivery", kind.as_str()), id)
        .header(name, value)
        .body(Body::from(body.to_vec()))
        .unwrap()
}

async fn body(response: Response) -> Result<Value> {
    Ok(serde_json::from_slice(
        &to_bytes(response.into_body(), 65536).await?,
    )?)
}

#[tokio::test]
async fn both_protocols_verify_raw_hmac_before_parsing_and_never_fetch_payload_urls() -> Result<()>
{
    for kind in [Kind::Github, Kind::Gitea] {
        let f = fixture(kind).await?;
        let app = router(f.state.clone());
        let payload = serde_json::to_vec(&f.payload("main", &f.head))?;
        let name = if kind == Kind::Github {
            "x-hub-signature-256"
        } else {
            "x-gitea-signature"
        };
        for case in [
            "wrong",
            "missing",
            "duplicate",
            "unicode",
            "prefix",
            "changed",
            "unsigned-json",
        ] {
            let mut request = signed(kind, case, "push", &payload, SECRET);
            match case {
                "wrong" => request = signed(kind, case, "push", &payload, b"wrong-secret"),
                "missing" => {
                    request.headers_mut().remove(name);
                }
                "duplicate" => {
                    let value = request.headers()[name].clone();
                    request.headers_mut().append(name, value);
                }
                "unicode" => {
                    request
                        .headers_mut()
                        .insert(name, axum::http::HeaderValue::from_bytes(&[0xff; 64])?);
                }
                "prefix" => {
                    request.headers_mut().insert(name, "sha1=abcd".parse()?);
                }
                "changed" => {
                    *request.body_mut() = Body::from([payload.clone(), b" ".to_vec()].concat());
                }
                "unsigned-json" => {
                    request = signed(kind, case, "push", b"not-json", b"wrong-secret");
                }
                _ => unreachable!(),
            }
            assert_eq!(
                app.clone().oneshot(request).await?.status(),
                StatusCode::UNAUTHORIZED,
                "{case}"
            );
        }
        assert_eq!(
            app.clone()
                .oneshot(signed(kind, "malformed", "push", b"not-json", SECRET))
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
        let ping = app
            .clone()
            .oneshot(signed(kind, "ping", "ping", b"{}", SECRET))
            .await?;
        assert_eq!(body(ping).await?["ignored"], true);
        for duplicate in [
            format!("x-{}-event", kind.as_str()),
            format!("x-{}-delivery", kind.as_str()),
            "content-type".into(),
        ] {
            let mut request = signed(kind, "duplicate-header", "push", &payload, SECRET);
            let value = request.headers()[&duplicate].clone();
            request
                .headers_mut()
                .append(duplicate.parse::<axum::http::HeaderName>()?, value);
            assert_eq!(
                app.clone().oneshot(request).await?.status(),
                StatusCode::BAD_REQUEST
            );
        }
        assert_eq!(hook_delivery::Entity::find().count(&f.state.db).await?, 0);
        assert_eq!(f.source.hits.load(Ordering::SeqCst), 0);
        let response = f.send("valid", f.payload("main", &f.head)).await?;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(body(response).await?["queued"], true);
        assert_eq!(run::Entity::find().count(&f.state.db).await?, 0);
        assert_eq!(f.source.hits.load(Ordering::SeqCst), 0);
        assert!(muros_server::triggers::process_one(&f.state).await?);
        assert!(f.source.hits.load(Ordering::SeqCst) > 0);
        let run = run::Entity::find().one(&f.state.db).await?.unwrap();
        assert_eq!(run.repo_id, f.repo.id);
        assert_eq!(run.commit, f.head);
        let secret_path = f.state.config.forges["local"]
            .webhook_secret_file
            .as_ref()
            .unwrap();
        std::fs::write(secret_path, b"rotated-webhook-secret")?;
        assert_eq!(
            f.send("old-secret", f.payload("main", &f.head))
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            app.oneshot(signed(
                kind,
                "rotated",
                "push",
                &payload,
                b"rotated-webhook-secret"
            ))
            .await?
            .status(),
            StatusCode::ACCEPTED
        );
    }
    Ok(())
}

#[tokio::test]
async fn deliveries_and_enqueues_are_concurrent_idempotent_and_survive_reopen() -> Result<()> {
    let f = fixture(Kind::Github).await?;
    let payload = serde_json::to_vec(&f.payload("main", &f.head))?;
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let app = router(f.state.clone());
        let request = signed(f.kind, "same-delivery", "push", &payload, SECRET);
        tasks.spawn(async move { app.oneshot(request).await });
    }
    let mut queued = 0;
    while let Some(result) = tasks.join_next().await {
        let response = result??;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        queued += usize::from(body(response).await?["queued"] == true);
    }
    assert_eq!(queued, 1);
    assert_eq!(hook_delivery::Entity::find().count(&f.state.db).await?, 1);
    let mut altered = f.payload("main", &f.head);
    altered["extra"] = true.into();
    assert_eq!(
        f.send("same-delivery", altered).await?.status(),
        StatusCode::CONFLICT
    );
    let reopened = AppState::connect((*f.state.config).clone()).await?;
    assert!(muros_server::triggers::process_one(&reopened).await?);
    let row = hook_delivery::Entity::find()
        .one(&reopened.db)
        .await?
        .unwrap();
    assert_eq!(row.status, "processed");
    hook_delivery::ActiveModel {
        id: Set(row.id),
        status: Set("pending".into()),
        next_attempt_at: Set(0),
        ..Default::default()
    }
    .update(&reopened.db)
    .await?;
    assert!(muros_server::triggers::process_one(&reopened).await?);
    assert_eq!(run::Entity::find().count(&reopened.db).await?, 1);
    let mut enqueues = tokio::task::JoinSet::new();
    let next = f.advance().await?;
    for _ in 0..12 {
        let state = reopened.clone();
        let repo = f.repo.id.clone();
        let commit = next.clone();
        enqueues.spawn(async move { pipeline::enqueue(&state, &repo, "main", &commit).await });
    }
    let mut inserted = 0;
    while let Some(result) = enqueues.join_next().await {
        inserted += usize::from(result??.is_some());
    }
    assert_eq!(inserted, 1);
    assert_eq!(run::Entity::find().count(&reopened.db).await?, 2);
    assert_eq!(
        run::Entity::find()
            .filter(run::Column::Status.eq("queued"))
            .count(&reopened.db)
            .await?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn delayed_heads_retry_failures_and_changed_registrations_cannot_replace_new_work()
-> Result<()> {
    let f = fixture(Kind::Gitea).await?;
    f.send("old", f.payload("main", &f.head)).await?;
    let next = f.advance().await?;
    pipeline::enqueue(&f.state, &f.repo.id, "main", &next).await?;
    assert!(muros_server::triggers::process_one(&f.state).await?);
    assert_eq!(
        hook_delivery::Entity::find()
            .one(&f.state.db)
            .await?
            .unwrap()
            .status,
        "ignored"
    );
    assert_eq!(run::Entity::find().count(&f.state.db).await?, 1);
    let third = f.advance().await?;
    f.send("third", f.payload("main", &third)).await?;
    f.source.failing.store(true, Ordering::SeqCst);
    assert!(muros_server::triggers::process_one(&f.state).await?);
    let row = hook_delivery::Entity::find()
        .filter(hook_delivery::Column::Status.eq("pending"))
        .one(&f.state.db)
        .await?
        .unwrap();
    assert_eq!(row.attempts, 1);
    assert!(row.next_attempt_at > database::now());
    assert!(
        row.last_error
            .as_ref()
            .unwrap()
            .contains("verifying the triggered ref")
    );
    f.source.failing.store(false, Ordering::SeqCst);
    hook_delivery::ActiveModel {
        id: Set(row.id),
        next_attempt_at: Set(0),
        ..Default::default()
    }
    .update(&f.state.db)
    .await?;
    assert!(
        muros_server::triggers::process_one(&AppState::connect((*f.state.config).clone()).await?)
            .await?
    );
    assert_eq!(run::Entity::find().count(&f.state.db).await?, 2);
    f.send("changed-source", f.payload("main", &third)).await?;
    repo::ActiveModel {
        id: Set(f.repo.id.clone()),
        url: Set(format!("{}.git", f.repo.url)),
        ..Default::default()
    }
    .update(&f.state.db)
    .await?;
    let hits = f.source.hits.load(Ordering::SeqCst);
    assert!(muros_server::triggers::process_one(&f.state).await?);
    assert_eq!(f.source.hits.load(Ordering::SeqCst), hits);
    repo::ActiveModel {
        id: Set(f.repo.id.clone()),
        url: Set(f.repo.url.clone()),
        enabled: Set(false),
        ..Default::default()
    }
    .update(&f.state.db)
    .await?;
    assert!(
        pipeline::enqueue(&f.state, &f.repo.id, "main", &"f".repeat(40))
            .await?
            .is_none()
    );
    repo::ActiveModel {
        id: Set(f.repo.id.clone()),
        enabled: Set(true),
        ..Default::default()
    }
    .update(&f.state.db)
    .await?;
    f.send("deleted-repo", f.payload("main", &third)).await?;
    muros_server::roots::delete_repo(&f.state, &f.repo.id).await?;
    assert!(muros_server::triggers::process_one(&f.state).await?);
    assert_eq!(f.source.hits.load(Ordering::SeqCst), hits);
    assert!(
        pipeline::enqueue(&f.state, &f.repo.id, "main", &third)
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn source_identity_and_loaded_branch_policy_gate_admission_and_dispatch() -> Result<()> {
    let f = fixture(Kind::Github).await?;
    for case in ["foreign", "unknown", "deleted", "zero", "branch"] {
        let mut payload = f.payload("main", &f.head);
        match case {
            "foreign" => {
                payload["repository"]["html_url"] = "https://elsewhere.example/team/project".into();
            }
            "unknown" => {
                payload["repository"]["html_url"] =
                    format!("{}/other", f.html_url.rsplit_once('/').unwrap().0).into();
                payload["repository"]["full_name"] = "team/other".into();
            }
            "deleted" => {
                payload["deleted"] = true.into();
            }
            "zero" => {
                payload["after"] = "0".repeat(40).into();
            }
            "branch" => {
                payload["ref"] = "refs/heads/release/one".into();
            }
            _ => unreachable!(),
        }
        assert_eq!(
            body(f.send(case, payload).await?).await?["ignored"],
            true,
            "{case}"
        );
    }
    let mut bad = f.payload("main", &f.head);
    bad["repository"]["full_name"] = "wrong/project".into();
    assert_eq!(
        f.send("identity", bad).await?.status(),
        StatusCode::BAD_REQUEST
    );
    repo::ActiveModel {
        id: Set(f.repo.id.clone()),
        enabled: Set(false),
        ..Default::default()
    }
    .update(&f.state.db)
    .await?;
    assert_eq!(
        body(f.send("disabled", f.payload("main", &f.head)).await?).await?["ignored"],
        true
    );
    repo::ActiveModel {
        id: Set(f.repo.id.clone()),
        enabled: Set(true),
        ..Default::default()
    }
    .update(&f.state.db)
    .await?;
    let id = pipeline::enqueue(&f.state, &f.repo.id, "main", &f.head)
        .await?
        .unwrap();
    run::ActiveModel {
        id: Set(id.clone()),
        tree_hash: Set(Some("a".repeat(40))),
        config: Set(json!({"branches":["release/*"]})),
        ..Default::default()
    }
    .update(&f.state.db)
    .await?;
    let next = f.advance().await?;
    let mut settings = muros_server::rules::settings(&f.state, &f.repo).await?;
    settings.config = json!({"branches":["release/*"]});
    muros_server::rules::save(&f.state, settings).await?;
    pipeline::enqueue(&f.state, &f.repo.id, "main", &next).await?;
    git(f.source.root.parent().unwrap(), &["branch", "release/one"]).await?;
    git(f.source.root.parent().unwrap(), &["update-server-info"]).await?;
    assert_eq!(
        body(f.send("release", f.payload("release/one", &next)).await?).await?["queued"],
        true
    );
    assert!(muros_server::triggers::process_one(&f.state).await?);
    assert_eq!(
        run::Entity::find()
            .filter(run::Column::Branch.eq("release/one"))
            .count(&f.state.db)
            .await?,
        1
    );
    f.send("policy-changed", f.payload("release/one", &next))
        .await?;
    run::ActiveModel {
        id: Set(id),
        config: Set(json!({"branches":[]})),
        ..Default::default()
    }
    .update(&f.state.db)
    .await?;
    let mut settings = muros_server::rules::settings(&f.state, &f.repo).await?;
    settings.config = json!({"branches":[]});
    settings.resolved = None;
    settings.source_head = None;
    muros_server::rules::save(&f.state, settings).await?;
    let hits = f.source.hits.load(Ordering::SeqCst);
    assert!(muros_server::triggers::process_one(&f.state).await?);
    assert_eq!(f.source.hits.load(Ordering::SeqCst), hits);
    database::add_repo(
        &f.state.db,
        serde_json::from_value(
            json!({"url":f.repo.url,"owner":"duplicate","name":"mapping","forge":"github"}),
        )?,
        "test",
    )
    .await?;
    assert_eq!(
        f.send("ambiguous", f.payload("main", &next))
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(hook_delivery::Entity::find().count(&f.state.db).await?, 2);
    Ok(())
}

#[tokio::test]
async fn tag_webhooks_use_verified_remote_refs_and_the_same_release_policy() -> Result<()> {
    let f = fixture(Kind::Github).await?;
    git(f.source.root.parent().unwrap(), &["tag", "v1"]).await?;
    git(f.source.root.parent().unwrap(), &["update-server-info"]).await?;
    let mut settings = muros_server::rules::settings(&f.state, &f.repo).await?;
    settings.config = json!({"trigger":{"mode":"tag", "branches":["main"], "tags":["v*"]}});
    muros_server::rules::save(&f.state, settings).await?;
    let mut payload = f.payload("main", &f.head);
    payload["ref"] = "refs/tags/v1".into();
    assert_eq!(
        body(f.send("tag-release", payload.clone()).await?).await?["queued"],
        true
    );
    assert!(muros_server::triggers::process_one(&f.state).await?);
    let runs = run::Entity::find().all(&f.state.db).await?;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].commit, f.head);
    assert_eq!(
        muros_server::rules::event(&f.state, &runs[0].id)
            .await?
            .unwrap()
            .tag
            .as_deref(),
        Some("v1")
    );
    f.send("tag-release-again", payload).await?;
    assert!(muros_server::triggers::process_one(&f.state).await?);
    assert_eq!(run::Entity::find().count(&f.state.db).await?, 1);
    Ok(())
}

#[tokio::test]
async fn body_and_inflight_bounds_apply_before_reading_and_release_after_cancellation() -> Result<()>
{
    let f = fixture(Kind::Github).await?;
    let app = router(f.state.clone());
    let large = vec![b'x'; 1024 * 1024 + 1];
    assert_eq!(
        app.clone()
            .oneshot(signed(f.kind, "large", "push", &large, SECRET))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let payload = serde_json::to_vec(&f.payload("main", &f.head))?;
    let (started, mut started_rx) = tokio::sync::mpsc::channel(64);
    let mut tasks = tokio::task::JoinSet::new();
    for (from, to, delivery, expected) in [
        (0, 8, "during-slow", StatusCode::ACCEPTED),
        (8, 64, "overload", StatusCode::TOO_MANY_REQUESTS),
    ] {
        for index in from..to {
            let mut request = signed(f.kind, &format!("slow-{index}"), "push", &payload, SECRET);
            let started = started.clone();
            *request.body_mut() = Body::from_stream(async_stream::stream! {
                started.send(()).await.unwrap();
                std::future::pending::<()>().await;
                yield Ok::<_, std::io::Error>(Vec::<u8>::new());
            });
            let app = app.clone();
            tasks.spawn(async move { app.oneshot(request).await });
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            for _ in from..to {
                started_rx.recv().await.unwrap();
            }
        })
        .await?;
        assert_eq!(
            f.send(delivery, f.payload("main", &f.head)).await?.status(),
            expected
        );
    }
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    assert_eq!(
        f.send("recovered", f.payload("main", &f.head))
            .await?
            .status(),
        StatusCode::ACCEPTED
    );
    assert_eq!(hook_delivery::Entity::find().count(&f.state.db).await?, 2);
    let mut slow = signed(f.kind, "timeout", "push", &payload, SECRET);
    *slow.body_mut() = Body::from_stream(async_stream::stream! {
        std::future::pending::<()>().await;
        yield Ok::<_, std::io::Error>(Vec::<u8>::new());
    });
    let response = tokio::time::timeout(Duration::from_secs(12), app.oneshot(slow)).await??;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body(response).await?["error"], "webhook body timed out");
    Ok(())
}

#[tokio::test]
async fn queue_limits_are_atomic_and_retention_never_discards_pending_work() -> Result<()> {
    let f = fixture(Kind::Github).await?;
    for start in (0..9999).step_by(250) {
        hook_delivery::Entity::insert_many((start..(start + 250).min(9999)).map(|index| {
            hook_delivery::ActiveModel {
                id: Set(format!("seed-{index}")),
                provider: Set("local".into()),
                body_hash: Set("hash".into()),
                repo_id: Set(f.repo.id.clone()),
                repo_url: Set(f.repo.url.clone()),
                branch: Set("main".into()),
                commit: Set(f.head.clone()),
                status: Set("pending".into()),
                attempts: Set(0),
                next_attempt_at: Set(i64::MAX),
                received_at: Set(0),
                last_error: Set(None),
            }
        }))
        .exec(&f.state.db)
        .await?;
    }
    let payload = serde_json::to_vec(&f.payload("main", &f.head))?;
    let second = AppState::connect((*f.state.config).clone()).await?;
    let (left, right) = tokio::join!(
        router(f.state.clone()).oneshot(signed(f.kind, "last-slot-left", "push", &payload, SECRET)),
        router(second).oneshot(signed(f.kind, "last-slot-right", "push", &payload, SECRET)),
    );
    let mut statuses = [left?.status(), right?.status()];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::ACCEPTED, StatusCode::TOO_MANY_REQUESTS]
    );
    assert_eq!(
        hook_delivery::Entity::find().count(&f.state.db).await?,
        10000
    );
    hook_delivery::ActiveModel {
        id: Set("seed-0".into()),
        status: Set("processed".into()),
        ..Default::default()
    }
    .update(&f.state.db)
    .await?;
    assert_eq!(
        f.send("after-prune", f.payload("main", &f.head))
            .await?
            .status(),
        StatusCode::ACCEPTED
    );
    assert!(
        hook_delivery::Entity::find_by_id("seed-0")
            .one(&f.state.db)
            .await?
            .is_none()
    );
    assert_eq!(
        hook_delivery::Entity::find().count(&f.state.db).await?,
        10000
    );
    hook_delivery::Entity::update_many()
        .col_expr(hook_delivery::Column::Status, Expr::value("processed"))
        .col_expr(
            hook_delivery::Column::ReceivedAt,
            Expr::value(database::now()),
        )
        .exec(&f.state.db)
        .await?;
    use sea_orm::{ConnectionTrait, Statement};
    f.state.db.execute(Statement::from_string(f.state.db.get_database_backend(),
        "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 90000) \
         INSERT INTO hook_delivery (id, provider, body_hash, repo_id, repo_url, branch, \"commit\", status, attempts, next_attempt_at, received_at) \
         SELECT 'retained-' || CAST(x AS TEXT), 'local', 'hash', 'missing', 'https://example.org/repo', 'main', 'commit', 'processed', 0, 0, 9223372036854775807 FROM n".to_owned()
    )).await?;
    assert_eq!(
        hook_delivery::Entity::find().count(&f.state.db).await?,
        100000
    );
    assert_eq!(
        f.send("receipt-cap", f.payload("main", &f.head))
            .await?
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        hook_delivery::Entity::find().count(&f.state.db).await?,
        100000
    );
    Ok(())
}

#[tokio::test]
async fn badges_use_latest_branch_state_without_reflecting_untrusted_text() -> Result<()> {
    let f = fixture(Kind::Github).await?;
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
    let f = fixture(Kind::Gitea).await?;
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
