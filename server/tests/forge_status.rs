use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::Result;
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Path, State},
    http::{HeaderMap, Request, StatusCode},
    response::Response,
    routing::post,
};
use muros_server::{
    AppState,
    api::router,
    config::Config,
    database::{
        self,
        entities::{forge_cooldown, forge_status, job, repo, run, token},
    },
    forge::{Instance, Kind, status},
    pipeline, scheduler,
};
use muros_token::{Access, Permissions};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, Set, sea_query::Expr,
};
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "fixture-forge-token-secret";
const COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

#[derive(Clone, Debug)]
struct Posted {
    owner: String,
    name: String,
    commit: String,
    headers: HeaderMap,
    payload: Value,
}

#[derive(Clone)]
struct Behavior {
    code: u16,
    retry: Option<String>,
    stall: bool,
    large: bool,
    disconnect: bool,
}
impl Default for Behavior {
    fn default() -> Self {
        Self {
            code: 201,
            retry: None,
            stall: false,
            large: false,
            disconnect: false,
        }
    }
}

#[derive(Clone, Default)]
struct Provider {
    posted: Arc<Mutex<Vec<Posted>>>,
    behavior: Arc<Mutex<Behavior>>,
    release: Arc<tokio::sync::Notify>,
    redirected: Arc<AtomicUsize>,
}

async fn receive(
    State(provider): State<Provider>,
    Path((owner, name, commit)): Path<(String, String, String)>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    let released = provider.release.notified();
    tokio::pin!(released);
    released.as_mut().enable();
    provider.posted.lock().unwrap().push(Posted {
        owner,
        name,
        commit,
        headers,
        payload,
    });
    let behavior = provider.behavior.lock().unwrap().clone();
    if behavior.stall {
        released.await;
    }
    let mut response = Response::builder()
        .status(behavior.code)
        .header("content-type", "application/json");
    if let Some(retry) = behavior.retry {
        response = response.header("retry-after", retry);
    }
    if behavior.code == 307 {
        response = response.header("location", "/stolen");
    }
    let body = if behavior.disconnect {
        Body::from_stream(async_stream::stream! {
            yield Ok::<_, std::io::Error>(b"{".to_vec());
            tokio::time::sleep(Duration::from_millis(20)).await;
            yield Err(std::io::Error::other("fixture lost acknowledgement"));
        })
    } else if behavior.large {
        Body::from(vec![b'x'; 65537])
    } else {
        Body::from(json!({"message": TOKEN}).to_string())
    };
    response.body(body).unwrap()
}

async fn stolen(State(provider): State<Provider>) -> StatusCode {
    provider.redirected.fetch_add(1, Ordering::SeqCst);
    StatusCode::CREATED
}

struct Fixture {
    _root: tempfile::TempDir,
    state: AppState,
    repo: repo::Model,
    provider: Provider,
    admin: String,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fixture {
    async fn row(&self) -> Result<forge_status::Model> {
        Ok(forge_status::Entity::find()
            .one(&self.state.db)
            .await?
            .unwrap())
    }
    async fn enqueue(&self, branch: &str, commit: &str) -> Result<String> {
        Ok(
            pipeline::enqueue(&self.state, &self.repo.id, branch, commit)
                .await?
                .unwrap(),
        )
    }
    async fn due(&self) -> Result<()> {
        forge_status::Entity::update_many()
            .col_expr(forge_status::Column::NextAttemptAt, Expr::value(0))
            .exec(&self.state.db)
            .await?;
        Ok(())
    }
    async fn finish(&self, id: &str, fail: bool) -> Result<()> {
        job::Entity::delete_many()
            .filter(job::Column::RunId.eq(id))
            .exec(&self.state.db)
            .await?;
        job::ActiveModel {
            id: Set(uuid::Uuid::new_v4().to_string()),
            run_id: Set(id.into()),
            attr: Set("checks.failure".into()),
            system: Set("x86_64-linux".into()),
            drv_path: Set("/nix/store/00000000000000000000000000000000-test.drv".into()),
            outputs: Set(json!({})),
            cache_status: Set("notBuilt".into()),
            status: Set(if fail { "failed" } else { "succeeded" }.into()),
            builder: Set(None),
            started_at: Set(None),
            finished_at: Set(Some(database::now())),
            log_id: Set(None),
            error: Set(fail.then(|| "fixture".into())),
            attempts: Set(1),
        }
        .insert(&self.state.db)
        .await?;
        run::ActiveModel {
            id: Set(id.into()),
            status: Set("building".into()),
            ..Default::default()
        }
        .update(&self.state.db)
        .await?;
        scheduler::finish_run(&self.state, id).await
    }
    async fn control(&self, path: &str) -> Result<Response> {
        Ok(router(self.state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("host", "localhost:8090")
                    .header("authorization", format!("Bearer {}", self.admin))
                    .body(Body::empty())?,
            )
            .await?)
    }
}

async fn fixture(kind: Kind) -> Result<Fixture> {
    let root = tempfile::tempdir()?;
    let provider = Provider::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/api/v1/", listener.local_addr()?);
    let routes = Router::new()
        .route(
            "/api/v1/repos/{owner}/{name}/statuses/{commit}",
            post(receive),
        )
        .route("/stolen", post(stolen))
        .with_state(provider.clone());
    let task = tokio::spawn(async move {
        axum::serve(listener, routes).await.unwrap();
    });
    let key = root.path().join("api-key");
    std::fs::write(&key, [42; 32])?;
    let credential = root.path().join("forge-token");
    std::fs::write(&credential, TOKEN)?;
    let mut config = Config::default();
    config.token.hs256_secret_file = Some(key);
    config.state.path = root.path().join("state");
    config.build.gc_roots = root.path().join("roots");
    config.database.url = format!(
        "sqlite://{}?mode=rwc",
        root.path().join("status.db").display()
    );
    if let Ok(base) = std::env::var("MUROS_TEST_FORGE_POSTGRES") {
        use sea_orm::{ConnectionTrait, Database, Statement};
        let db = Database::connect(&base).await?;
        let schema = format!("status_test_{}", uuid::Uuid::new_v4().simple());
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
        "forge".into(),
        Instance {
            kind,
            origin: "https://forge.example/".parse()?,
            api_endpoint: endpoint.parse()?,
            webhook_secret_file: None,
            token_file: Some(credential),
            status_context: "muros/test".into(),
        },
    );
    let state = AppState::connect(config).await?;
    let repo = database::add_repo(&state.db, serde_json::from_value(json!({"url":"https://forge.example/team/project.git", "owner":"alias", "name":"local", "forge":kind.as_str()}))?, "test").await?;
    let (admin, claims) = state.token_key.as_ref().unwrap().issue(
        "fixture".into(),
        Duration::from_secs(120),
        Access {
            repos: BTreeMap::from([(
                "*/*".into(),
                Permissions {
                    admin: true,
                    ..Default::default()
                },
            )]),
        },
    )?;
    token::ActiveModel {
        id: Set(claims.jti),
        name: Set("fixture".into()),
        subject: Set(claims.sub),
        scopes: Set(serde_json::to_value(claims.access)?),
        expiry: Set(claims.exp as i64),
        issued_by: Set("test".into()),
        revoked: Set(false),
    }
    .insert(&state.db)
    .await?;
    Ok(Fixture {
        _root: root,
        state,
        repo,
        provider,
        admin,
        task,
    })
}

async fn posted(provider: &Provider, count: usize) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while provider.posted.lock().unwrap().len() < count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn github_and_gitea_post_pending_and_terminal_statuses_to_the_configured_api() -> Result<()> {
    for kind in [Kind::Github, Kind::Gitea] {
        let f = fixture(kind).await?;
        let id = f.enqueue("main", COMMIT).await?;
        let row = f.row().await?;
        assert_eq!(
            (row.generation, row.acknowledged, row.status.as_str()),
            (1, 0, "pending")
        );
        assert_eq!(row.payload["state"], "pending");
        assert!(f.provider.posted.lock().unwrap().is_empty());
        assert!(status::process_one(&f.state).await?);
        assert_eq!(
            (f.row().await?.status, f.row().await?.acknowledged),
            ("delivered".into(), 1)
        );
        let first = f.provider.posted.lock().unwrap()[0].clone();
        assert_eq!(
            (
                first.owner.as_str(),
                first.name.as_str(),
                first.commit.as_str()
            ),
            ("team", "project", COMMIT)
        );
        assert_eq!(first.payload, row.payload);
        assert_eq!(
            first.payload["target_url"],
            format!("http://localhost:8090/runs/{id}")
        );
        assert!(first.headers["user-agent"].to_str()?.starts_with("muros/"));
        assert_eq!(
            first.headers["authorization"],
            format!(
                "{} {TOKEN}",
                if kind == Kind::Github {
                    "Bearer"
                } else {
                    "token"
                }
            )
        );
        assert_eq!(
            first.headers.contains_key("x-github-api-version"),
            kind == Kind::Github
        );
        f.finish(&id, false).await?;
        assert_eq!(
            (
                f.row().await?.generation,
                f.row().await?.payload["state"].clone()
            ),
            (2, json!("success"))
        );
        let reopened = AppState::connect((*f.state.config).clone()).await?;
        status::recover(&reopened).await?;
        assert!(status::process_one(&reopened).await?);
        assert!(!status::process_one(&reopened).await?);
        assert_eq!(
            f.provider.posted.lock().unwrap()[1].payload["state"],
            "success"
        );
        assert_eq!(f.row().await?.acknowledged, 2);
        let response = router(reopened.clone())
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/runs/{id}/forge-status"))
                    .header("host", "localhost:8090")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(body.contains("delivered"));
        assert!(!body.contains(TOKEN));
        let response = router(reopened)
            .oneshot(
                Request::builder()
                    .uri(format!("/runs/{id}"))
                    .header("host", "localhost:8090")
                    .body(Body::empty())?,
            )
            .await?;
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(
            html.contains("Forge status")
                && html.contains("muros/test")
                && html.contains("delivered")
        );
    }
    Ok(())
}

#[tokio::test]
async fn newer_runs_and_manual_restarts_own_the_commit_context_across_recovery() -> Result<()> {
    let f = fixture(Kind::Gitea).await?;
    let older = f.enqueue("main", COMMIT).await?;
    f.finish(&older, false).await?;
    status::process_one(&f.state).await?;
    let newer = f.enqueue("release", COMMIT).await?;
    let generation = f.row().await?.generation;
    f.finish(&older, false).await?;
    assert_eq!(
        (f.row().await?.run_id, f.row().await?.generation),
        (newer.clone(), generation)
    );
    assert_eq!(
        f.control(&format!("/api/v1/runs/{newer}/cancel"))
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(f.row().await?.payload["state"], "failure");
    assert_eq!(f.row().await?.payload["description"], "Build cancelled");
    assert_eq!(
        f.control(&format!("/api/v1/runs/{older}/restart"))
            .await?
            .status(),
        StatusCode::OK
    );
    assert_eq!(f.row().await?.run_id, older);
    assert_eq!(f.row().await?.payload["state"], "pending");
    let generation = f.row().await?.generation;
    status::recover(&AppState::connect((*f.state.config).clone()).await?).await?;
    assert_eq!(
        (f.row().await?.run_id, f.row().await?.generation),
        (older.clone(), generation)
    );
    f.finish(&older, true).await?;
    assert_eq!(f.row().await?.payload["state"], "failure");
    let job = job::Entity::find()
        .filter(job::Column::RunId.eq(&older))
        .one(&f.state.db)
        .await?
        .unwrap();
    assert_eq!(
        f.control(&format!("/api/v1/jobs/{}/restart", job.id))
            .await?
            .status(),
        StatusCode::OK
    );
    assert_eq!(f.row().await?.payload["state"], "pending");
    assert_eq!(f.row().await?.generation, generation + 2);
    assert_eq!(forge_status::Entity::find().count(&f.state.db).await?, 1);
    Ok(())
}

#[tokio::test]
async fn late_success_or_failure_cannot_acknowledge_or_reschedule_a_new_generation() -> Result<()> {
    for code in [201, 503] {
        let f = fixture(Kind::Github).await?;
        let id = f.enqueue("main", COMMIT).await?;
        *f.provider.behavior.lock().unwrap() = Behavior {
            code,
            stall: true,
            ..Default::default()
        };
        let state = f.state.clone();
        let first = tokio::spawn(async move { status::process_one(&state).await });
        posted(&f.provider, 1).await?;
        f.finish(&id, false).await?;
        *f.provider.behavior.lock().unwrap() = Behavior::default();
        f.provider.release.notify_waiters();
        assert!(first.await??);
        let row = f.row().await?;
        assert_eq!(
            (
                row.generation,
                row.acknowledged,
                row.attempts,
                row.status.as_str()
            ),
            (2, 0, 0, "pending")
        );
        assert!(row.last_error.is_none());
        assert!(status::process_one(&f.state).await?);
        let posts = f.provider.posted.lock().unwrap();
        assert_eq!(posts.len(), 2);
        assert_eq!(posts[0].payload["state"], "pending");
        assert_eq!(posts[1].payload["state"], "success");
    }
    Ok(())
}

#[tokio::test]
async fn transport_is_bounded_redirect_free_rotates_tokens_and_retries_lost_acknowledgements()
-> Result<()> {
    for case in [
        "redirect",
        "large",
        "disconnect",
        "forbidden",
        "missing-token",
    ] {
        let f = fixture(Kind::Github).await?;
        f.enqueue("main", COMMIT).await?;
        let path = f.state.config.forges["forge"].token_file.as_ref().unwrap();
        match case {
            "redirect" => f.provider.behavior.lock().unwrap().code = 307,
            "large" => f.provider.behavior.lock().unwrap().large = true,
            "disconnect" => f.provider.behavior.lock().unwrap().disconnect = true,
            "forbidden" => f.provider.behavior.lock().unwrap().code = 403,
            "missing-token" => {
                std::fs::remove_file(path)?;
            }
            _ => unreachable!(),
        }
        assert!(status::process_one(&f.state).await?);
        let row = f.row().await?;
        assert_eq!(
            (row.status.as_str(), row.acknowledged, row.attempts),
            ("pending", 0, 1),
            "{case}"
        );
        assert!(row.next_attempt_at > database::now());
        assert!(!row.last_error.as_ref().unwrap().contains(TOKEN));
        assert_eq!(f.provider.redirected.load(Ordering::SeqCst), 0);
        std::fs::write(path, "rotated-forge-token\n")?;
        *f.provider.behavior.lock().unwrap() = Behavior::default();
        f.due().await?;
        assert!(status::process_one(&AppState::connect((*f.state.config).clone()).await?).await?);
        assert_eq!(
            (f.row().await?.status, f.row().await?.acknowledged),
            ("delivered".into(), 1)
        );
        assert_eq!(
            f.provider.posted.lock().unwrap().last().unwrap().headers["authorization"],
            "Bearer rotated-forge-token"
        );
        assert_eq!(
            f.provider.posted.lock().unwrap().len(),
            if case == "missing-token" { 1 } else { 2 }
        );
    }
    Ok(())
}

#[tokio::test]
async fn rate_limits_pause_all_provider_work_including_new_generations_across_restart() -> Result<()>
{
    let f = fixture(Kind::Gitea).await?;
    f.enqueue("main", COMMIT).await?;
    *f.provider.behavior.lock().unwrap() = Behavior {
        code: 429,
        retry: Some("3600".into()),
        ..Default::default()
    };
    assert!(status::process_one(&f.state).await?);
    let cooldown = forge_cooldown::Entity::find()
        .one(&f.state.db)
        .await?
        .unwrap();
    assert!(cooldown.until - database::now() > 3500000);
    f.enqueue("main", &"b".repeat(40)).await?;
    assert!(!status::process_one(&f.state).await?);
    let reopened = AppState::connect((*f.state.config).clone()).await?;
    status::recover(&reopened).await?;
    assert!(!status::process_one(&reopened).await?);
    assert_eq!(f.provider.posted.lock().unwrap().len(), 1);
    forge_cooldown::Entity::update_many()
        .col_expr(forge_cooldown::Column::Until, Expr::value(0))
        .exec(&f.state.db)
        .await?;
    *f.provider.behavior.lock().unwrap() = Behavior::default();
    f.due().await?;
    assert!(status::process_one(&reopened).await?);
    assert!(status::process_one(&reopened).await?);
    assert!(!status::process_one(&reopened).await?);
    assert_eq!(f.provider.posted.lock().unwrap().len(), 3);
    Ok(())
}

#[tokio::test]
async fn failed_outbox_writes_roll_back_run_creation_and_supersession() -> Result<()> {
    let mut f = fixture(Kind::Github).await?;
    let first = f.enqueue("main", COMMIT).await?;
    let duplicate = f.state.config.forges["forge"].clone();
    Arc::make_mut(&mut f.state.config)
        .forges
        .insert("duplicate".into(), duplicate);
    assert!(
        pipeline::enqueue(&f.state, &f.repo.id, "main", &"b".repeat(40))
            .await
            .is_err()
    );
    assert_eq!(run::Entity::find().count(&f.state.db).await?, 1);
    assert_eq!(
        run::Entity::find_by_id(&first)
            .one(&f.state.db)
            .await?
            .unwrap()
            .status,
        "queued"
    );
    assert_eq!(
        (f.row().await?.run_id, f.row().await?.generation),
        (first.clone(), 1)
    );
    assert_eq!(
        f.control(&format!("/api/v1/runs/{first}/cancel"))
            .await?
            .status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(
        run::Entity::find_by_id(&first)
            .one(&f.state.db)
            .await?
            .unwrap()
            .status,
        "queued"
    );
    assert_eq!(f.row().await?.generation, 1);
    Ok(())
}

#[tokio::test]
async fn request_deadlines_and_shutdown_leave_work_recoverable() -> Result<()> {
    let f = fixture(Kind::Github).await?;
    f.enqueue("main", COMMIT).await?;
    f.provider.behavior.lock().unwrap().stall = true;
    assert!(tokio::time::timeout(Duration::from_secs(23), status::process_one(&f.state)).await??);
    let row = f.row().await?;
    assert_eq!(row.status, "pending");
    assert!(row.last_error.unwrap().contains("timed out"));
    f.provider.release.notify_waiters();
    f.due().await?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(status::run_loop(f.state.clone(), stopped));
    posted(&f.provider, 2).await?;
    stop.send(true)?;
    tokio::time::timeout(Duration::from_secs(2), worker).await??;
    assert_eq!(f.row().await?.status, "pending");
    f.provider.release.notify_waiters();
    f.provider.behavior.lock().unwrap().stall = false;
    f.due().await?;
    assert!(status::process_one(&AppState::connect((*f.state.config).clone()).await?).await?);
    assert_eq!(f.row().await?.status, "delivered");
    Ok(())
}

#[tokio::test]
async fn enabling_statuses_backfills_the_latest_historical_run_without_reposting_on_restart()
-> Result<()> {
    let mut f = fixture(Kind::Gitea).await?;
    let configured = Arc::make_mut(&mut f.state.config)
        .forges
        .remove("forge")
        .unwrap();
    let older = f.enqueue("main", COMMIT).await?;
    let newer = f.enqueue("release", COMMIT).await?;
    for (id, created, status) in [(&older, 100, "failed"), (&newer, 200, "succeeded")] {
        run::ActiveModel {
            id: Set(id.clone()),
            created_at: Set(created),
            status: Set(status.into()),
            ..Default::default()
        }
        .update(&f.state.db)
        .await?;
    }
    assert_eq!(forge_status::Entity::find().count(&f.state.db).await?, 0);
    Arc::make_mut(&mut f.state.config)
        .forges
        .insert("forge".into(), configured);
    status::recover(&f.state).await?;
    assert_eq!(f.row().await?.run_id, newer);
    assert_eq!(f.row().await?.payload["state"], "success");
    assert!(status::process_one(&f.state).await?);
    status::recover(&AppState::connect((*f.state.config).clone()).await?).await?;
    assert!(!status::process_one(&f.state).await?);
    assert_eq!(f.provider.posted.lock().unwrap().len(), 1);
    Ok(())
}

#[tokio::test]
async fn configuration_and_source_changes_discard_work_and_deletion_cascades_it() -> Result<()> {
    for case in ["provider", "endpoint", "source", "delete", "disabled"] {
        let mut f = fixture(Kind::Gitea).await?;
        f.enqueue("main", COMMIT).await?;
        match case {
            "provider" => {
                Arc::make_mut(&mut f.state.config).forges.clear();
            }
            "endpoint" => {
                Arc::make_mut(&mut f.state.config)
                    .forges
                    .get_mut("forge")
                    .unwrap()
                    .api_endpoint = "https://do-not-contact.invalid/".parse()?;
            }
            "source" => {
                repo::ActiveModel {
                    id: Set(f.repo.id.clone()),
                    url: Set("https://forge.example/other/project.git".into()),
                    ..Default::default()
                }
                .update(&f.state.db)
                .await?;
            }
            "delete" => {
                muros_server::roots::delete_repo(&f.state, &f.repo.id).await?;
            }
            "disabled" => {
                repo::ActiveModel {
                    id: Set(f.repo.id.clone()),
                    enabled: Set(false),
                    ..Default::default()
                }
                .update(&f.state.db)
                .await?;
            }
            _ => unreachable!(),
        }
        let processed = status::process_one(&f.state).await?;
        if case == "delete" {
            assert!(!processed);
            assert_eq!(forge_status::Entity::find().count(&f.state.db).await?, 0);
        } else {
            assert!(processed);
            assert_eq!(
                f.row().await?.status,
                if case == "disabled" {
                    "delivered"
                } else {
                    "discarded"
                }
            );
        }
        assert_eq!(
            f.provider.posted.lock().unwrap().len(),
            usize::from(case == "disabled")
        );
    }
    Ok(())
}

#[tokio::test]
async fn concurrent_promotions_share_one_outbox_and_dispatch_is_serial() -> Result<()> {
    let f = fixture(Kind::Github).await?;
    let mut tasks = tokio::task::JoinSet::new();
    for index in 0..12 {
        let state = f.state.clone();
        let id = f.repo.id.clone();
        tasks.spawn(async move {
            pipeline::enqueue(&state, &id, &format!("branch-{index}"), COMMIT).await
        });
    }
    while let Some(result) = tasks.join_next().await {
        assert!(result??.is_some());
    }
    assert_eq!(forge_status::Entity::find().count(&f.state.db).await?, 1);
    assert_eq!(f.row().await?.generation, 12);
    for _ in 0..8 {
        let state = f.state.clone();
        tasks.spawn(async move { Ok(status::process_one(&state).await?.then(String::new)) });
    }
    let mut posted = 0;
    while let Some(result) = tasks.join_next().await {
        posted += usize::from(result??.is_some());
    }
    assert_eq!(posted, 1);
    assert_eq!(f.provider.posted.lock().unwrap().len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Chromium in the Nix dev shell; run make test-forge-status-browser"]
async fn browser_status_delivery() -> Result<()> {
    let f = fixture(Kind::Github).await?;
    let id = f.enqueue("main", COMMIT).await?;
    f.finish(&id, true).await?;
    f.provider.behavior.lock().unwrap().code = 503;
    status::process_one(&f.state).await?;
    let state = f.state.clone();
    let provider = f.provider.clone();
    let app = router(f.state.clone()).route(
        "/fixture/deliver",
        post(move || {
            let state = state.clone();
            let provider = provider.clone();
            async move {
                *provider.behavior.lock().unwrap() = Behavior::default();
                forge_status::Entity::update_many()
                    .col_expr(forge_status::Column::NextAttemptAt, Expr::value(0))
                    .exec(&state.db)
                    .await
                    .unwrap();
                assert!(status::process_one(&state).await.unwrap());
                StatusCode::NO_CONTENT
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let result = tokio::process::Command::new(std::env::var("MUROS_TEST_NODE")?)
        .arg("../tests/forge-status-browser.cjs")
        .env(
            "MUROS_FORGE_STATUS_URL",
            format!("http://{address}/runs/{id}"),
        )
        .kill_on_drop(true)
        .status()
        .await;
    server.abort();
    let _ = server.await;
    assert!(result?.success(), "status browser checks failed");
    Ok(())
}
