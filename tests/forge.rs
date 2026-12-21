use std::{
    collections::{BTreeMap, VecDeque},
    net::SocketAddr,
    path::{Path as FsPath, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Path, State},
    http::{HeaderMap, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use cast::server::forge::{
    cast::Cast,
    config::{Config, Instance, Kind},
    hooks::{Hooks, router},
    status::Follower,
};
use cast::server::token::{Access, Permissions};
use cast::server::{
    AppState,
    database::{
        self,
        entities::{job, repo, run, token, trigger_delivery},
    },
};
use hmac::{Hmac, Mac};
use sea_orm::{ActiveModelTrait, EntityTrait, PaginatorTrait, Set};
use serde_json::{Map, Value, json};
use sha2::Sha256;
use tower::ServiceExt;

const SECRET: &[u8] = b"test-webhook-secret-value";

/// A scripted answer the forge gives to the next commit status request.
#[derive(Clone)]
enum Answer {
    Code(u16, Vec<(&'static str, String)>),
    Large,
    Disconnect,
    Stall,
}

#[derive(Clone, Default)]
struct Recorded {
    root: PathBuf,
    statuses: Arc<Mutex<Vec<(String, Value)>>>,
    headers: Arc<Mutex<Vec<HeaderMap>>>,
    arrivals: Arc<Mutex<Vec<Instant>>>,
    answers: Arc<Mutex<VecDeque<Answer>>>,
    hits: Arc<AtomicUsize>,
    stolen: Arc<AtomicUsize>,
    releases: Arc<Mutex<Vec<Value>>>,
    assets: Arc<Mutex<Vec<(String, usize)>>>,
    comments: Arc<Mutex<Vec<(String, Value)>>>,
    failures: Arc<AtomicUsize>,
    failure: Arc<AtomicU16>,
}

async fn file(State(forge): State<Recorded>, Path(path): Path<String>) -> Response {
    forge.hits.fetch_add(1, Ordering::SeqCst);
    if !FsPath::new(&path)
        .components()
        .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    match tokio::fs::read(forge.root.join(path)).await {
        Ok(bytes) => ([("content-type", "text/plain")], bytes).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn status(
    State(forge): State<Recorded>,
    Path((owner, name, commit)): Path<(String, String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    forge.arrivals.lock().unwrap().push(Instant::now());
    let answer = forge.answers.lock().unwrap().pop_front();
    match answer {
        Some(Answer::Code(code, extra)) => {
            let mut response = StatusCode::from_u16(code).unwrap().into_response();
            for (name, value) in extra {
                response.headers_mut().insert(name, value.parse().unwrap());
            }
            return response;
        }
        Some(Answer::Large) => {
            return (StatusCode::CREATED, vec![b'x'; 1024 * 1024 + 1]).into_response();
        }
        Some(Answer::Disconnect) => {
            let chunks: Vec<Result<Bytes, std::io::Error>> = vec![
                Ok(Bytes::from_static(b"{")),
                Err(std::io::Error::other("lost acknowledgement")),
            ];
            let body = Body::from_stream(futures_util::stream::iter(chunks));
            return (StatusCode::CREATED, body).into_response();
        }
        Some(Answer::Stall) => std::future::pending::<()>().await,
        None => {}
    }
    if forge
        .failures
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
            left.checked_sub(1)
        })
        .is_ok()
    {
        return StatusCode::from_u16(forge.failure.load(Ordering::SeqCst))
            .unwrap()
            .into_response();
    }
    forge
        .statuses
        .lock()
        .unwrap()
        .push((format!("{owner}/{name}@{commit}"), body));
    forge.headers.lock().unwrap().push(headers);
    StatusCode::CREATED.into_response()
}

async fn stolen(State(forge): State<Recorded>) -> StatusCode {
    forge.stolen.fetch_add(1, Ordering::SeqCst);
    StatusCode::CREATED
}

async fn comment(
    State(forge): State<Recorded>,
    Path((_, _, id)): Path<(String, String, String)>,
    Json(body): Json<Value>,
) -> Response {
    forge.comments.lock().unwrap().push((id, body));
    (StatusCode::CREATED, Json(json!({}))).into_response()
}

async fn release(State(forge): State<Recorded>, Json(body): Json<Value>) -> Response {
    forge.releases.lock().unwrap().push(body);
    (StatusCode::CREATED, Json(json!({"id": 7}))).into_response()
}

async fn asset(
    State(forge): State<Recorded>,
    Path((_, _, id)): Path<(String, String, String)>,
    body: Bytes,
) -> Response {
    let text = String::from_utf8_lossy(&body);
    let file = text
        .split("filename=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or_default()
        .to_owned();
    forge
        .assets
        .lock()
        .unwrap()
        .push((format!("{id}:{file}"), body.len()));
    (StatusCode::CREATED, Json(json!({}))).into_response()
}

async fn git(directory: &FsPath, args: &[&str]) -> Result<String> {
    let output = cast::server::core::git::Git::default()
        .command()
        .arg("-C")
        .arg(directory)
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
    ensure!(
        output.status.success(),
        "git: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().into())
}

async fn serve(router: Router) -> Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    Ok((address, task))
}

struct Fixture {
    _root: tempfile::TempDir,
    state: AppState,
    forge: Recorded,
    config: Arc<Config>,
    cast: Cast,
    head: String,
    feature: String,
    fork: String,
    origin: String,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl Fixture {
    fn hooks(&self) -> Router {
        router(Hooks::new(self.config.clone(), self.cast.clone()))
    }

    fn payload(&self, reference: &str, commit: &str) -> Value {
        json!({"repository": {"full_name": "team/project", "html_url": format!("{}team/project", self.origin)},
            "ref": reference, "after": commit})
    }

    async fn push(
        &self,
        kind: Kind,
        id: &str,
        event: &str,
        payload: &Value,
    ) -> Result<(StatusCode, Value)> {
        let body = serde_json::to_vec(payload)?;
        reply(&self.hooks(), signed(kind, id, event, &body, SECRET)).await
    }

    fn follower(&self) -> Result<Follower> {
        Ok(Follower::new(self.config.clone(), self.cast.clone())?
            .with_retry_cap(Duration::from_millis(20)))
    }

    async fn run(&self) -> Result<run::Model> {
        self.enqueue("main").await
    }

    async fn enqueue(&self, branch: &str) -> Result<run::Model> {
        let repository = self.repository().await?;
        let id = cast::server::pipeline::enqueue(&self.state, &repository, branch, &self.head)
            .await?
            .unwrap();
        Ok(run::Entity::find_by_id(&id)
            .one(&self.state.db)
            .await?
            .unwrap())
    }

    async fn control(&self, token: &str, path: &str) -> Result<StatusCode> {
        let request = Request::builder()
            .method("POST")
            .uri(path)
            .header("host", "localhost")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())?;
        let app = cast::server::api::router(self.state.clone());
        Ok(app.oneshot(request).await?.status())
    }

    fn token_file(&self) -> PathBuf {
        self.config.forges["local"].token_file.clone().unwrap()
    }

    fn arrivals(&self) -> Vec<Instant> {
        self.forge.arrivals.lock().unwrap().clone()
    }

    async fn repository(&self) -> Result<String> {
        Ok(database::find_repo(&self.state.db, "alias", "local-name")
            .await?
            .unwrap()
            .id)
    }

    fn statuses(&self) -> Vec<(String, String, String)> {
        self.forge
            .statuses
            .lock()
            .unwrap()
            .iter()
            .map(|(_, body)| {
                (
                    body["context"].as_str().unwrap().to_owned(),
                    body["state"].as_str().unwrap().to_owned(),
                    body["description"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }
}

async fn fixture(kind: Kind) -> Result<Fixture> {
    let root = tempfile::tempdir()?;
    let work = root.path().join("work");
    std::fs::create_dir(&work)?;
    git(&work, &["init", "--quiet", "--initial-branch=main"]).await?;
    git(&work, &["commit", "--allow-empty", "-m", "first"]).await?;
    git(&work, &["tag", "v1"]).await?;
    git(&work, &["update-server-info"]).await?;
    let head = git(&work, &["rev-parse", "HEAD"]).await?;
    git(&work, &["checkout", "-q", "-b", "feature"]).await?;
    git(&work, &["commit", "--allow-empty", "-m", "feature"]).await?;
    let feature = git(&work, &["rev-parse", "HEAD"]).await?;
    git(&work, &["checkout", "-q", "-b", "fork", "main"]).await?;
    git(&work, &["commit", "--allow-empty", "-m", "fork"]).await?;
    let fork = git(&work, &["rev-parse", "HEAD"]).await?;
    git(&work, &["update-ref", "refs/pull/5/head", &fork]).await?;
    git(&work, &["update-ref", "refs/pull/6/head", &feature]).await?;
    git(&work, &["checkout", "-q", "main"]).await?;
    git(&work, &["branch", "-q", "-D", "fork"]).await?;
    git(&work, &["update-server-info"]).await?;
    let forge = Recorded {
        root: work.join(".git"),
        ..Default::default()
    };
    let routes = Router::new()
        .route("/team/project.git/{*path}", get(file))
        .route(
            "/api/v1/repos/{owner}/{name}/statuses/{commit}",
            post(status),
        )
        .route("/api/v1/repos/{owner}/{name}/releases", post(release))
        .route(
            "/api/v1/repos/{owner}/{name}/issues/{id}/comments",
            post(comment),
        )
        .route(
            "/api/v1/repos/{owner}/{name}/releases/{id}/assets",
            post(asset),
        )
        .route("/stolen", any(stolen))
        .with_state(forge.clone());
    let (forge_address, forge_task) = serve(routes).await?;
    let origin = format!("http://{forge_address}/");
    let token_secret = root.path().join("token-secret");
    std::fs::write(&token_secret, [42; 32])?;
    let mut config = cast::server::config::Config::default();
    config.state.path = root.path().join("state");
    config.build.gc_roots = root.path().join("roots");
    config.database.url = format!(
        "sqlite://{}?mode=rwc",
        root.path().join("cast.db").display()
    );
    config.token.hs256_secret_file = Some(token_secret);
    let state = AppState::connect(config).await?;
    database::add_repo(
        &state.db,
        serde_json::from_value(json!({
            "url": format!("{origin}team/project.git"), "owner": "alias", "name": "local-name"
        }))?,
        "test",
    )
    .await?;
    let integration = Permissions {
        read: true,
        trigger: true,
        ..Default::default()
    };
    let encoded = issue(&state, "integration:forge", integration).await?;
    let token_file = root.path().join("integration-token");
    std::fs::write(&token_file, encoded)?;
    let forge_token = root.path().join("forge-token");
    std::fs::write(&forge_token, "forge-token-value-123")?;
    let hook_secret = root.path().join("hook-secret");
    std::fs::write(&hook_secret, SECRET)?;
    let (cast_address, cast_task) = serve(cast::server::api::router(state.clone())).await?;
    let cast_url: url::Url = format!("http://{cast_address}/").parse()?;
    let config = Arc::new(Config {
        listen: "127.0.0.1:0".parse()?,
        cast: cast_url.clone(),
        public_url: Some("https://ci.example/".parse()?),
        token_file: token_file.clone(),
        state_directory: root.path().join("forge-state"),
        forges: BTreeMap::from([(
            "local".to_owned(),
            Instance {
                kind,
                origin: origin.parse()?,
                api_endpoint: format!("{origin}api/v1/").parse()?,
                webhook_secret_file: Some(hook_secret),
                token_file: Some(forge_token),
                status_context: "cast".into(),
                job_statuses: true,
                release_link_only: false,
            },
        )]),
    });
    Ok(Fixture {
        cast: Cast::new(cast_url, token_file)?,
        _root: root,
        state,
        forge,
        config,
        head,
        feature,
        fork,
        origin,
        tasks: vec![forge_task, cast_task],
    })
}

async fn reply(app: &Router, request: Request<Body>) -> Result<(StatusCode, Value)> {
    let response = app.clone().oneshot(request).await?;
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 65536).await?;
    Ok((status, serde_json::from_slice(&body).unwrap_or(Value::Null)))
}

async fn issue(state: &AppState, subject: &str, permissions: Permissions) -> Result<String> {
    let (encoded, claims) = state.token_key.as_ref().unwrap().issue(
        subject.into(),
        Duration::from_secs(3600),
        Access {
            repos: BTreeMap::from([("alias/*".to_owned(), permissions)]),
            exec: false,
        },
    )?;
    token::ActiveModel {
        id: Set(claims.jti.clone()),
        name: Set(subject.into()),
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

fn signed(kind: Kind, id: &str, event: &str, body: &[u8], secret: &[u8]) -> Request<Body> {
    use hmac::KeyInit;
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
        .uri(format!("/hooks/{}", kind.as_str()))
        .header("content-type", "application/json")
        .header(format!("x-{}-event", kind.as_str()), event)
        .header(format!("x-{}-delivery", kind.as_str()), id)
        .header(name, value)
        .body(Body::from(body.to_vec()))
        .unwrap()
}

#[tokio::test]
async fn signed_pushes_become_triggers_that_cast_verifies() -> Result<()> {
    for kind in [Kind::Github, Kind::Gitea] {
        let f = fixture(kind).await?;
        let payload = f.payload("refs/heads/main", &f.head);
        let body = serde_json::to_vec(&payload)?;
        let forged = f
            .hooks()
            .oneshot(signed(kind, "one", "push", &body, b"another-secret-value"))
            .await?;
        assert_eq!(forged.status(), StatusCode::UNAUTHORIZED);
        let mut unsigned = signed(kind, "one", "push", &body, SECRET);
        unsigned.headers_mut().remove(match kind {
            Kind::Github => "x-hub-signature-256",
            Kind::Gitea => "x-gitea-signature",
        });
        assert_eq!(
            f.hooks().oneshot(unsigned).await?.status(),
            StatusCode::UNAUTHORIZED
        );
        let mut text = signed(kind, "one", "push", &body, SECRET);
        text.headers_mut()
            .insert("content-type", "text/plain".parse()?);
        assert_eq!(
            f.hooks().oneshot(text).await?.status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            f.push(kind, "two", "issues", &payload).await?.1["ignored"],
            true
        );
        let mut lying = payload.clone();
        lying["repository"]["full_name"] = json!("other/project");
        assert_eq!(
            f.push(kind, "three", "push", &lying).await?.0,
            StatusCode::BAD_REQUEST
        );
        let mut elsewhere = payload.clone();
        elsewhere["repository"]["html_url"] = json!("https://elsewhere.example/team/project");
        assert_eq!(
            f.push(kind, "four", "push", &elsewhere).await?.1["ignored"],
            true
        );
        let (status, body) = f.push(kind, "five", "push", &payload).await?;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["queued"], true);
        assert_eq!(
            f.push(kind, "six", "push", &payload).await?.1["duplicate"],
            true
        );
        let stale = f.payload("refs/heads/main", &"b".repeat(40));
        assert_eq!(
            f.push(kind, "seven", "push", &stale).await?.1["queued"],
            true
        );
        let tag = f.payload("refs/tags/v1", &f.head);
        assert_eq!(f.push(kind, "eight", "push", &tag).await?.1["queued"], true);
        let mut deleted = payload.clone();
        deleted["after"] = json!("0".repeat(40));
        assert_eq!(
            f.push(kind, "nine", "push", &deleted).await?.1["ignored"],
            true
        );
        while cast::server::triggers::process_one(&f.state).await? {}
        assert!(run::Entity::find().count(&f.state.db).await? >= 1);
        let runs = run::Entity::find().all(&f.state.db).await?;
        assert!(runs.iter().all(|run| run.commit == f.head), "{runs:?}");
    }
    Ok(())
}

fn data(fields: Value) -> Map<String, Value> {
    fields.as_object().cloned().unwrap_or_default()
}

#[tokio::test]
async fn feed_events_become_aggregate_and_per_job_statuses() -> Result<()> {
    let f = fixture(Kind::Gitea).await?;
    let first = f.run().await?;
    let mut follower = f.follower()?;
    follower.step(Duration::ZERO).await?;
    assert_eq!(
        f.statuses(),
        [("cast".into(), "pending".into(), "Build is queued".into())]
    );
    let append = |parent: &run::Model, kind: &str, fields: Value| {
        let state = f.state.clone();
        let parent = parent.clone();
        let kind = kind.to_owned();
        async move { cast::server::feed::append(&state, &parent, &kind, data(fields)).await }
    };
    append(
        &first,
        "run.planned",
        json!({"status": "building", "jobs": [{"name": "test"}, {"name": "lint"}], "recipes": ["checks"]}),
    )
    .await?;
    append(
        &first,
        "job.started",
        json!({"job": "checks", "type": "recipe", "status": "building", "result": "pending"}),
    )
    .await?;
    append(
        &first,
        "job.finished",
        json!({"job": "checks", "type": "recipe", "status": "succeeded", "result": "success"}),
    )
    .await?;
    append(
        &first,
        "job.started",
        json!({"job": "test", "worker": "remote"}),
    )
    .await?;
    append(
        &first,
        "job.finished",
        json!({"job": "test", "status": "succeeded"}),
    )
    .await?;
    append(
        &first,
        "job.finished",
        json!({"job": "lint", "status": "failed", "error": "job exited with code 3"}),
    )
    .await?;
    append(
        &first,
        "job.finished",
        json!({"job": "deploy", "status": "cancelled", "result": "cancelled", "error": "run cancelled"}),
    )
    .await?;
    let second = cast::server::database::entities::run::ActiveModel {
        id: Set("second".into()),
        ..first.clone().into()
    }
    .insert(&f.state.db)
    .await?;
    append(&second, "run.created", json!({"status": "queued"})).await?;
    append(&first, "run.finished", json!({"status": "failed"})).await?;
    append(&second, "run.finished", json!({"status": "succeeded"})).await?;
    while follower.step(Duration::ZERO).await? > 0 {}
    let statuses = f.statuses();
    assert_eq!(
        statuses[1..],
        [
            ("cast".into(), "pending".into(), "Build is running".into()),
            ("cast/test".into(), "pending".into(), "Waiting".into()),
            ("cast/lint".into(), "pending".into(), "Waiting".into()),
            ("cast/checks".into(), "pending".into(), "Waiting".into()),
            ("cast/checks".into(), "pending".into(), "Running".into()),
            ("cast/checks".into(), "success".into(), "Succeeded".into()),
            (
                "cast/test".into(),
                "pending".into(),
                "Running on remote".into()
            ),
            ("cast/test".into(), "success".into(), "Succeeded".into()),
            (
                "cast/lint".into(),
                "failure".into(),
                "job exited with code 3".into()
            ),
            ("cast/deploy".into(), "error".into(), "run cancelled".into()),
            ("cast".into(), "pending".into(), "Build is queued".into()),
            (
                "cast".into(),
                "success".into(),
                "All jobs succeeded or were cached".into()
            ),
        ]
    );
    let recorded = f.forge.statuses.lock().unwrap().clone();
    assert!(
        recorded
            .iter()
            .all(|(path, _)| path == &format!("team/project@{}", f.head))
    );
    assert_eq!(
        recorded[0].1["target_url"],
        format!("https://ci.example/runs/{}", first.id)
    );
    let cursor = follower.cursor();
    drop(follower);
    assert_eq!(f.follower()?.cursor(), cursor);
    Ok(())
}

#[tokio::test]
async fn an_expired_cursor_resyncs_from_the_runs_and_resumes_at_the_newest_event() -> Result<()> {
    let f = fixture(Kind::Gitea).await?;
    let first = f.run().await?;
    let mut follower = f.follower()?;
    while follower.step(Duration::ZERO).await? > 0 {}
    let before = f.statuses().len();
    for _ in 0..3 {
        cast::server::feed::append(&f.state, &first, "job.started", Map::new()).await?;
    }
    let mut finished = sea_orm::IntoActiveModel::into_active_model(first.clone());
    finished.status = Set("succeeded".into());
    finished.update(&f.state.db).await?;
    tokio::time::sleep(Duration::from_millis(5)).await;
    cast::server::feed::expire(&f.state, Duration::ZERO).await?;
    assert_eq!(follower.step(Duration::ZERO).await?, 0);
    let statuses = f.statuses();
    assert_eq!(
        statuses[before..],
        [(
            "cast".into(),
            "success".into(),
            "All jobs succeeded or were cached".into()
        )],
        "the resync posts the run's current state once"
    );
    let newest = follower.cursor();
    assert!(newest >= 4, "{newest}");
    assert_eq!(follower.step(Duration::ZERO).await?, 0);
    assert_eq!(f.statuses().len(), before + 1);
    Ok(())
}

#[tokio::test]
async fn deliveries_retry_server_errors_and_skip_rejected_statuses() -> Result<()> {
    let f = fixture(Kind::Github).await?;
    f.forge.failure.store(503, Ordering::SeqCst);
    f.forge.failures.store(2, Ordering::SeqCst);
    let parent = f.run().await?;
    let mut follower = f.follower()?;
    follower.step(Duration::ZERO).await?;
    assert_eq!(f.statuses().len(), 1);
    f.forge.failure.store(422, Ordering::SeqCst);
    f.forge.failures.store(1, Ordering::SeqCst);
    cast::server::feed::append(
        &f.state,
        &parent,
        "run.finished",
        data(json!({"status": "cancelled"})),
    )
    .await?;
    cast::server::feed::append(
        &f.state,
        &parent,
        "run.finished",
        data(json!({"status": "failed"})),
    )
    .await?;
    follower.step(Duration::ZERO).await?;
    assert_eq!(
        f.statuses()[1..],
        [("cast".into(), "failure".into(), "Build failed".into())]
    );
    Ok(())
}

#[tokio::test]
async fn release_emits_create_releases_and_upload_job_artifacts() -> Result<()> {
    let f = fixture(Kind::Gitea).await?;
    let parent = f.run().await?;
    let row = job::ActiveModel {
        id: Set("publish-job".into()),
        run_id: Set(parent.id.clone()),
        attr: Set("@job::publish".into()),
        system: Set("x86_64-linux".into()),
        drv_path: Set(String::new()),
        outputs: Set(json!({})),
        cache_status: Set("unknown".into()),
        status: Set("succeeded".into()),
        builder: Set(None),
        started_at: Set(None),
        finished_at: Set(None),
        log_id: Set(None),
        error: Set(None),
        attempts: Set(1),
    }
    .insert(&f.state.db)
    .await?;
    let mut stored = Vec::new();
    for name in ["publish", "dist", "linked"] {
        let archive = cast::server::ci::artifact_file(&f.state, &parent.id, "publish", name);
        std::fs::create_dir_all(archive.parent().unwrap())?;
        std::fs::write(&archive, vec![7u8; 4096])?;
        stored.push(json!({"name": name, "size": 4096}));
    }
    stored[2]["nix_linked"] = json!(["./bin/app"]);
    let index = cast::server::ci::job_artifacts(&f.state, &parent.id, "publish").join("index.json");
    std::fs::write(index, serde_json::to_vec(&stored)?)?;
    let with_linked = stored.clone();
    stored.pop();
    let mut later = sea_orm::IntoActiveModel::into_active_model(parent.clone());
    later.id = Set("later-run-on-the-same-commit".into());
    let later = later.insert(&f.state.db).await?;
    cast::server::feed::append(&f.state, &later, "run.created", Map::new()).await?;
    let emit = |fields: Value| cast::server::feed::append(&f.state, &parent, "emit", data(fields));
    emit(
        json!({"job": "publish", "job_id": row.id, "event": "release", "artifacts": stored,
        "data": {"tag": "v1", "body": "notes", "artifacts": true}}),
    )
    .await?;
    emit(
        json!({"job": "publish", "job_id": row.id, "event": "release", "artifacts": stored,
        "data": {"tag": "v3", "artifacts": ["dist"]}}),
    )
    .await?;
    emit(
        json!({"job": "publish", "job_id": row.id, "event": "release", "artifacts": stored,
        "data": {"tag": "v4", "artifacts": ["missing"]}}),
    )
    .await?;
    emit(
        json!({"job": "publish", "job_id": row.id, "event": "release", "artifacts": with_linked,
        "data": {"tag": "v5", "artifacts": true}}),
    )
    .await?;
    emit(
        json!({"job": "publish", "job_id": row.id, "event": "release", "artifacts": with_linked,
        "data": {"tag": "v6", "artifacts": ["linked"], "nix_linked": true}}),
    )
    .await?;
    let fork = f.fork.clone();
    let opened = pull_request(&f, "opened", 5, ("patch", &fork, "someone"));
    let (_, body) = f.push(Kind::Gitea, "pr", "pull_request", &opened).await?;
    let untrusted = run::Entity::find_by_id(body["run_id"].as_str().unwrap())
        .one(&f.state.db)
        .await?
        .unwrap();
    cast::server::feed::append(
        &f.state,
        &untrusted,
        "emit",
        data(
            json!({"job": "publish", "job_id": row.id, "event": "release", "data": {"tag": "v2"}}),
        ),
    )
    .await?;
    emit(json!({"job": "publish", "job_id": row.id, "event": "unknown", "data": {}})).await?;
    let mut follower = f.follower()?;
    while follower.step(Duration::ZERO).await? > 0 {}
    let releases = f.forge.releases.lock().unwrap().clone();
    let tags: Vec<_> = releases
        .iter()
        .map(|release| &release["tag_name"])
        .collect();
    assert_eq!(tags, ["v1", "v3", "v6"], "{releases:?}");
    assert_eq!(releases[0]["body"], "notes");
    assert_eq!(releases[0]["target_commitish"], f.head);
    let assets = f.forge.assets.lock().unwrap().clone();
    let names: Vec<_> = assets.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        ["7:publish.tar", "7:dist.tar", "7:dist.tar", "7:linked.tar"]
    );
    assert!(assets.iter().all(|(_, size)| *size > 4096));
    Ok(())
}

fn pull_request(f: &Fixture, action: &str, number: u64, head: (&str, &str, &str)) -> Value {
    let (reference, sha, owner) = head;
    json!({
        "action": action,
        "number": number,
        "pull_request": {
            "title": "A change\nwith a newline",
            "html_url": format!("{}team/project/pulls/{number}", f.origin),
            "head": {"ref": reference, "sha": sha, "repo": {"full_name": format!("{owner}/project")}},
            "base": {"ref": "main", "sha": f.head},
        },
        "repository": {"full_name": "team/project", "html_url": format!("{}team/project", f.origin)},
    })
}

#[tokio::test]
async fn pull_requests_become_changes_whose_trust_cast_decides() -> Result<()> {
    for kind in [Kind::Gitea, Kind::Github] {
        let f = fixture(kind).await?;
        let fork = f.fork.clone();
        let opened = pull_request(&f, "opened", 5, ("patch", &fork, "someone"));
        let (status, body) = f.push(kind, "pr-one", "pull_request", &opened).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        let untrusted = body["run_id"].as_str().unwrap().to_owned();
        assert!(!cast::server::rules::trusted(&f.state, &untrusted).await?);
        let event = cast::server::rules::event(&f.state, &untrusted)
            .await?
            .unwrap();
        let change = event.change.unwrap();
        assert_eq!(change.id, "5");
        assert_eq!(change.meta["title"], "A changewith a newline");
        assert_eq!(event.base_commit.as_deref(), Some(f.head.as_str()));
        let feature = f.feature.clone();
        let same = pull_request(&f, "synchronize", 6, ("feature", &feature, "team"));
        let (_, body) = f.push(kind, "pr-two", "pull_request", &same).await?;
        let trusted = body["run_id"].as_str().unwrap().to_owned();
        assert!(cast::server::rules::trusted(&f.state, &trusted).await?);
        let labelled = pull_request(&f, "labeled", 5, ("patch", &fork, "someone"));
        assert_eq!(
            f.push(kind, "pr-three", "pull_request", &labelled).await?.1["ignored"],
            true
        );
        let closed = pull_request(&f, "closed", 5, ("patch", &fork, "someone"));
        let (_, body) = f.push(kind, "pr-four", "pull_request", &closed).await?;
        assert_eq!(body["cancelled"], 1);
        let cancelled = run::Entity::find_by_id(&untrusted)
            .one(&f.state.db)
            .await?
            .unwrap();
        assert_eq!(cancelled.status, "cancelled");
        let parent = run::Entity::find_by_id(&trusted)
            .one(&f.state.db)
            .await?
            .unwrap();
        cast::server::feed::append(
            &f.state,
            &parent,
            "emit",
            data(json!({"job": "review", "event": "comment",
            "data": {"body": "looks fine"}})),
        )
        .await?;
        let mut follower = f.follower()?;
        while follower.step(Duration::ZERO).await? > 0 {}
        let comments = f.forge.comments.lock().unwrap().clone();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].0, "6");
        assert_eq!(comments[0].1["body"], "looks fine");
    }
    Ok(())
}

fn signature_header(kind: Kind) -> &'static str {
    match kind {
        Kind::Github => "x-hub-signature-256",
        Kind::Gitea => "x-gitea-signature",
    }
}

async fn deliveries(state: &AppState) -> Result<u64> {
    Ok(trigger_delivery::Entity::find().count(&state.db).await?)
}

#[tokio::test]
async fn hmac_is_checked_on_the_raw_body_before_parsing_and_payload_urls_are_never_fetched()
-> Result<()> {
    for kind in [Kind::Github, Kind::Gitea] {
        let f = fixture(kind).await?;
        let mut payload = f.payload("refs/heads/main", &f.head);
        payload["repository"]["clone_url"] = json!("http://untrusted.invalid/do-not-fetch.git");
        let body = serde_json::to_vec(&payload)?;
        let name = signature_header(kind);
        for case in [
            "wrong",
            "missing",
            "duplicate",
            "unicode",
            "prefix",
            "changed",
            "unsigned-json",
        ] {
            let mut request = signed(kind, case, "push", &body, SECRET);
            match case {
                "wrong" => request = signed(kind, case, "push", &body, b"wrong-secret"),
                "missing" => {
                    request.headers_mut().remove(name);
                }
                "duplicate" => {
                    let value = request.headers()[name].clone();
                    request.headers_mut().append(name, value);
                }
                "unicode" => {
                    let value = axum::http::HeaderValue::from_bytes(&[0xff; 64])?;
                    request.headers_mut().insert(name, value);
                }
                "prefix" => {
                    request.headers_mut().insert(name, "sha1=abcd".parse()?);
                }
                "changed" => {
                    *request.body_mut() = Body::from([body.clone(), b" ".to_vec()].concat());
                }
                "unsigned-json" => {
                    request = signed(kind, case, "push", b"not-json", b"wrong-secret");
                }
                _ => unreachable!(),
            }
            let status = f.hooks().oneshot(request).await?.status();
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{case}");
        }
        let malformed = signed(kind, "malformed", "push", b"not-json", SECRET);
        assert_eq!(
            f.hooks().oneshot(malformed).await?.status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            f.push(kind, "ping", "ping", &json!({})).await?.1["ignored"],
            true
        );
        for duplicate in [
            format!("x-{}-event", kind.as_str()),
            format!("x-{}-delivery", kind.as_str()),
            "content-type".into(),
        ] {
            let mut request = signed(kind, "duplicate-header", "push", &body, SECRET);
            let value = request.headers()[&duplicate].clone();
            let header = duplicate.parse::<axum::http::HeaderName>()?;
            request.headers_mut().append(header, value);
            let status = f.hooks().oneshot(request).await?.status();
            assert_eq!(status, StatusCode::BAD_REQUEST, "{duplicate}");
        }
        assert_eq!(deliveries(&f.state).await?, 0);
        assert_eq!(f.forge.hits.load(Ordering::SeqCst), 0);
        let (status, response) = f.push(kind, "valid", "push", &payload).await?;
        assert_eq!(status, StatusCode::ACCEPTED, "{response}");
        assert_eq!(response["queued"], true);
        let queued = trigger_delivery::Entity::find()
            .one(&f.state.db)
            .await?
            .unwrap();
        assert_eq!(queued.repo_url, format!("{}team/project.git", f.origin));
        assert_eq!(run::Entity::find().count(&f.state.db).await?, 0);
        assert_eq!(f.forge.hits.load(Ordering::SeqCst), 0);
        assert!(cast::server::triggers::process_one(&f.state).await?);
        assert!(f.forge.hits.load(Ordering::SeqCst) > 0);
        let runs = run::Entity::find().all(&f.state.db).await?;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].commit, f.head);
        let secret = f.config.forges["local"]
            .webhook_secret_file
            .clone()
            .unwrap();
        std::fs::write(&secret, "rotated-webhook-secret")?;
        assert_eq!(
            f.push(kind, "old-secret", "push", &payload).await?.0,
            StatusCode::UNAUTHORIZED
        );
        let rotated = signed(kind, "rotated", "push", &body, b"rotated-webhook-secret");
        assert_eq!(
            f.hooks().oneshot(rotated).await?.status(),
            StatusCode::ACCEPTED
        );
    }
    Ok(())
}

#[tokio::test]
async fn concurrent_and_repeated_deliveries_of_one_push_queue_one_trigger() -> Result<()> {
    let f = fixture(Kind::Github).await?;
    let payload = f.payload("refs/heads/main", &f.head);
    let body = serde_json::to_vec(&payload)?;
    let app = f.hooks();
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let app = app.clone();
        let request = signed(Kind::Github, "same-delivery", "push", &body, SECRET);
        tasks.spawn(async move { reply(&app, request).await });
    }
    let mut queued = 0;
    while let Some(result) = tasks.join_next().await {
        let (status, response) = result??;
        assert_eq!(status, StatusCode::ACCEPTED, "{response}");
        queued += usize::from(response["queued"] == true);
    }
    assert_eq!(queued, 1);
    let (_, redelivered) = f.push(Kind::Github, "redelivery", "push", &payload).await?;
    assert_eq!(redelivered["duplicate"], true);
    assert_eq!(deliveries(&f.state).await?, 1);
    assert!(cast::server::triggers::process_one(&f.state).await?);
    assert!(!cast::server::triggers::process_one(&f.state).await?);
    assert_eq!(run::Entity::find().count(&f.state.db).await?, 1);
    Ok(())
}

fn stalled(started: Option<tokio::sync::mpsc::Sender<()>>) -> Body {
    Body::from_stream(futures_util::stream::once(async move {
        if let Some(started) = started {
            let _ = started.send(()).await;
        }
        std::future::pending::<()>().await;
        Ok::<_, std::io::Error>(Bytes::new())
    }))
}

#[tokio::test]
async fn body_and_receiver_bounds_apply_before_reading_and_release_after_cancellation() -> Result<()>
{
    let kind = Kind::Github;
    let f = fixture(kind).await?;
    let app = f.hooks();
    let push = |id: &str, commit: &str| {
        let body = serde_json::to_vec(&f.payload("refs/heads/main", commit)).unwrap();
        signed(kind, id, "push", &body, SECRET)
    };
    let large = vec![b'x'; 1024 * 1024 + 1];
    let (status, response) = reply(&app, signed(kind, "large", "push", &large, SECRET)).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(response["error"], "bad_request");
    assert_eq!(
        response["message"],
        "webhook body exceeds 1 MiB or could not be read"
    );
    let (started, mut started_rx) = tokio::sync::mpsc::channel(64);
    let mut tasks = tokio::task::JoinSet::new();
    for (from, to, commit, expected) in [
        (0, 8, "c", StatusCode::ACCEPTED),
        (8, 64, "d", StatusCode::TOO_MANY_REQUESTS),
    ] {
        for index in from..to {
            let mut request = push(&format!("slow-{index}"), &f.head);
            *request.body_mut() = stalled(Some(started.clone()));
            let app = app.clone();
            tasks.spawn(async move { app.oneshot(request).await });
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            for _ in from..to {
                started_rx.recv().await.unwrap();
            }
        })
        .await?;
        let request = push(&format!("during-{commit}"), &commit.repeat(40));
        assert_eq!(reply(&app, request).await?.0, expected, "{from}..{to}");
    }
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    let (status, response) = reply(&app, push("recovered", &"e".repeat(40))).await?;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(response["queued"], true);
    let mut slow = push("timeout", &f.head);
    *slow.body_mut() = stalled(None);
    let started = Instant::now();
    let (status, response) =
        tokio::time::timeout(Duration::from_secs(12), reply(&app, slow)).await??;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(response["error"], "bad_request");
    assert_eq!(response["message"], "webhook body timed out");
    assert!(started.elapsed() < Duration::from_secs(6));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let silent: url::Url = format!("http://{}/", listener.local_addr()?).parse()?;
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = accepted.clone();
    let holder = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            held.push(socket);
        }
    });
    let cast = Cast::new(silent, f.config.token_file.clone())?;
    let app = router(Hooks::new(f.config.clone(), cast));
    for index in 0..8 {
        let app = app.clone();
        let request = push(&format!("held-{index}"), &f.head);
        tasks.spawn(async move { app.oneshot(request).await });
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while accepted.load(Ordering::SeqCst) < 8 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    assert_eq!(
        reply(&app, push("ninth", &f.head)).await?.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    let admitted = tokio::time::timeout(
        Duration::from_millis(300),
        app.clone().oneshot(push("after", &f.head)),
    )
    .await;
    assert!(admitted.is_err(), "the released permit admits the delivery");
    holder.abort();
    Ok(())
}

#[tokio::test]
async fn tag_pushes_are_verified_against_remote_tags_under_the_tag_policy() -> Result<()> {
    let kind = Kind::Github;
    let f = fixture(kind).await?;
    let repository = database::find_repo(&f.state.db, "alias", "local-name")
        .await?
        .unwrap();
    let mut settings = cast::server::rules::settings(&f.state, &repository).await?;
    settings.config = json!({"trigger": {"mode": "tag", "branches": ["main"], "tags": ["v*"]}});
    cast::server::rules::save(&f.state, settings).await?;
    let tag = f.payload("refs/tags/v1", &f.head);
    assert_eq!(f.push(kind, "tag", "push", &tag).await?.1["queued"], true);
    let missing = f.payload("refs/tags/v2", &f.head);
    assert_eq!(
        f.push(kind, "missing", "push", &missing).await?.1["queued"],
        true
    );
    while cast::server::triggers::process_one(&f.state).await? {}
    let rows = trigger_delivery::Entity::find().all(&f.state.db).await?;
    let mut statuses: Vec<_> = rows
        .iter()
        .map(|row| (row.branch.as_str(), row.status.as_str()))
        .collect();
    statuses.sort();
    assert_eq!(
        statuses,
        [("refs/tags/v1", "processed"), ("refs/tags/v2", "ignored")]
    );
    let runs = run::Entity::find().all(&f.state.db).await?;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].commit, f.head);
    let event = cast::server::rules::event(&f.state, &runs[0].id)
        .await?
        .unwrap();
    assert_eq!(event.tag.as_deref(), Some("v1"));
    assert_eq!(
        f.push(kind, "tag-again", "push", &tag).await?.1["queued"],
        true,
        "a processed trigger is queued again when it repeats"
    );
    assert_eq!(
        f.push(kind, "tag-retry", "push", &tag).await?.1["duplicate"],
        true,
        "while it is pending, a repeat is a duplicate"
    );
    while cast::server::triggers::process_one(&f.state).await? {}
    assert_eq!(
        run::Entity::find().count(&f.state.db).await?,
        1,
        "polling again makes no second run"
    );
    Ok(())
}

#[tokio::test]
async fn pushes_reach_cast_only_for_one_enabled_registration_and_a_wanted_ref() -> Result<()> {
    let kind = Kind::Github;
    let f = fixture(kind).await?;
    for case in ["unknown", "deleted", "zero", "branch", "notes"] {
        let mut payload = f.payload("refs/heads/main", &f.head);
        match case {
            "unknown" => {
                payload["repository"]["html_url"] = json!(format!("{}team/other", f.origin));
                payload["repository"]["full_name"] = json!("team/other");
            }
            "deleted" => payload["deleted"] = json!(true),
            "zero" => payload["after"] = json!("0".repeat(40)),
            "branch" => payload["ref"] = json!("refs/heads/release/one"),
            "notes" => payload["ref"] = json!("refs/notes/commits"),
            _ => unreachable!(),
        }
        let (status, response) = f.push(kind, case, "push", &payload).await?;
        assert_eq!(status, StatusCode::ACCEPTED, "{case}");
        assert_eq!(response["ignored"], true, "{case}");
    }
    let registered = database::find_repo(&f.state.db, "alias", "local-name")
        .await?
        .unwrap();
    let enable = |enabled: bool| {
        let mut row = sea_orm::IntoActiveModel::into_active_model(registered.clone());
        row.enabled = Set(enabled);
        row.update(&f.state.db)
    };
    enable(false).await?;
    let payload = f.payload("refs/heads/main", &f.head);
    assert_eq!(
        f.push(kind, "disabled", "push", &payload).await?.1["ignored"],
        true
    );
    enable(true).await?;
    database::add_repo(
        &f.state.db,
        serde_json::from_value(json!({
            "url": format!("{}team/project", f.origin), "owner": "alias", "name": "mirror"
        }))?,
        "test",
    )
    .await?;
    assert_eq!(
        f.push(kind, "ambiguous", "push", &payload).await?.0,
        StatusCode::CONFLICT
    );
    assert_eq!(deliveries(&f.state).await?, 0);
    Ok(())
}

fn aggregate(state: &str, description: &str) -> (String, String, String) {
    ("cast".into(), state.into(), description.into())
}

async fn finish(f: &Fixture, parent: &run::Model, status: &str) -> Result<()> {
    let fields = data(json!({ "status": status }));
    cast::server::feed::append(&f.state, parent, "run.finished", fields).await?;
    Ok(())
}

async fn drain(follower: &mut Follower) -> Result<()> {
    while follower.step(Duration::ZERO).await? > 0 {}
    Ok(())
}

#[tokio::test]
async fn statuses_reach_the_configured_api_with_each_forge_credential_scheme() -> Result<()> {
    for kind in [Kind::Github, Kind::Gitea] {
        let f = fixture(kind).await?;
        let parent = f.run().await?;
        let mut follower = f.follower()?;
        drain(&mut follower).await?;
        finish(&f, &parent, "succeeded").await?;
        drain(&mut follower).await?;
        assert_eq!(
            f.statuses(),
            [
                aggregate("pending", "Build is queued"),
                aggregate("success", "All jobs succeeded or were cached"),
            ]
        );
        for (path, body) in f.forge.statuses.lock().unwrap().iter() {
            assert_eq!(path, &format!("team/project@{}", f.head));
            assert_eq!(
                body["target_url"],
                format!("https://ci.example/runs/{}", parent.id)
            );
        }
        let scheme = if kind == Kind::Github {
            "Bearer"
        } else {
            "token"
        };
        for headers in f.forge.headers.lock().unwrap().iter() {
            assert!(headers["user-agent"].to_str()?.starts_with("cast-forge/"));
            assert_eq!(
                headers["authorization"],
                format!("{scheme} forge-token-value-123")
            );
            assert_eq!(
                headers.contains_key("x-github-api-version"),
                kind == Kind::Github
            );
        }
        drop(follower);
        assert_eq!(f.follower()?.step(Duration::ZERO).await?, 0);
        assert_eq!(f.statuses().len(), 2, "a restart does not repost");
    }
    Ok(())
}

#[tokio::test]
async fn the_newest_created_or_restarted_run_owns_a_commit_across_follower_restarts() -> Result<()>
{
    let f = fixture(Kind::Gitea).await?;
    let control = Permissions {
        control: true,
        ..Default::default()
    };
    let token = issue(&f.state, "operator", control).await?;
    let older = f.run().await?;
    let newer = f.enqueue("release").await?;
    finish(&f, &older, "succeeded").await?;
    let mut follower = f.follower()?;
    drain(&mut follower).await?;
    let queued = aggregate("pending", "Build is queued");
    assert_eq!(f.statuses(), [queued.clone(), queued.clone()]);
    let cancel = format!("/api/v1/runs/{}/cancel", newer.id);
    assert_eq!(f.control(&token, &cancel).await?, StatusCode::NO_CONTENT);
    drain(&mut follower).await?;
    assert_eq!(f.statuses()[2..], [aggregate("failure", "Build cancelled")]);
    let mut finished = sea_orm::IntoActiveModel::into_active_model(older.clone());
    finished.status = Set("succeeded".into());
    finished.update(&f.state.db).await?;
    let restart = format!("/api/v1/runs/{}/restart", older.id);
    assert_eq!(f.control(&token, &restart).await?, StatusCode::OK);
    use sea_orm::{ColumnTrait as _, QueryFilter as _};
    let restarted = run::Entity::find()
        .filter(run::Column::ParentRunId.eq(&older.id))
        .one(&f.state.db)
        .await?
        .expect("restarted child run");
    drop(follower);
    let mut follower = f.follower()?;
    drain(&mut follower).await?;
    assert_eq!(f.statuses()[3..], [queued]);
    finish(&f, &newer, "cancelled").await?;
    finish(&f, &restarted, "failed").await?;
    drop(follower);
    drain(&mut f.follower()?).await?;
    assert_eq!(f.statuses()[4..], [aggregate("failure", "Build failed")]);
    let recorded = f.forge.statuses.lock().unwrap().clone();
    let url = |parent: &run::Model| format!("https://ci.example/runs/{}", parent.id);
    assert_eq!(recorded[2].1["target_url"], url(&newer));
    assert_eq!(recorded[4].1["target_url"], url(&restarted));
    Ok(())
}

#[tokio::test]
async fn status_requests_are_redirect_free_bounded_and_reread_a_rotated_token() -> Result<()> {
    let f = fixture(Kind::Github).await?;
    std::fs::remove_file(f.token_file())?;
    let parent = f.run().await?;
    let mut follower = f.follower()?;
    let stepping = tokio::spawn(async move {
        let stepped = follower.step(Duration::ZERO).await;
        (follower, stepped)
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(f.arrivals().is_empty(), "nothing is sent without a token");
    std::fs::write(f.token_file(), "rotated-forge-token\n")?;
    let (mut follower, stepped) = tokio::time::timeout(Duration::from_secs(5), stepping).await??;
    stepped?;
    assert_eq!(
        f.forge.headers.lock().unwrap()[0]["authorization"],
        "Bearer rotated-forge-token"
    );
    f.forge.answers.lock().unwrap().extend([
        Answer::Code(307, vec![("location", "/stolen".into())]),
        Answer::Large,
        Answer::Disconnect,
    ]);
    finish(&f, &parent, "cancelled").await?;
    finish(&f, &parent, "failed").await?;
    drain(&mut follower).await?;
    assert_eq!(f.forge.stolen.load(Ordering::SeqCst), 0);
    assert_eq!(f.arrivals().len(), 5);
    assert_eq!(
        f.statuses(),
        [
            aggregate("pending", "Build is queued"),
            aggregate("failure", "Build failed"),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn rate_limits_pause_delivery_until_the_forge_allows_it() -> Result<()> {
    for kind in [Kind::Gitea, Kind::Github] {
        let f = fixture(kind).await?;
        let parent = f.run().await?;
        finish(&f, &parent, "succeeded").await?;
        let mut follower = Follower::new(f.config.clone(), f.cast.clone())?
            .with_retry_cap(Duration::from_secs(10));
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
        let answer = match kind {
            Kind::Gitea => Answer::Code(429, vec![("retry-after", "3".into())]),
            Kind::Github => Answer::Code(
                403,
                vec![
                    ("x-ratelimit-remaining", "0".into()),
                    ("x-ratelimit-reset", (now.as_secs() + 4).to_string()),
                ],
            ),
        };
        f.forge.answers.lock().unwrap().push_back(answer);
        drain(&mut follower).await?;
        let arrivals = f.arrivals();
        assert_eq!(arrivals.len(), 3);
        let paused = arrivals[1] - arrivals[0];
        assert!(paused >= Duration::from_millis(2900), "{paused:?}");
        assert_eq!(
            f.statuses(),
            [
                aggregate("pending", "Build is queued"),
                aggregate("success", "All jobs succeeded or were cached"),
            ]
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_rate_limit_pause_survives_a_follower_restart() -> Result<()> {
    let f = fixture(Kind::Gitea).await?;
    f.run().await?;
    f.forge
        .answers
        .lock()
        .unwrap()
        .push_back(Answer::Code(429, vec![("retry-after", "3".into())]));
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let first =
        Follower::new(f.config.clone(), f.cast.clone())?.with_retry_cap(Duration::from_secs(10));
    let running = tokio::spawn(first.run(stopped));
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.arrivals().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    stop.send(true)?;
    tokio::time::timeout(Duration::from_secs(2), running).await??;
    let mut second =
        Follower::new(f.config.clone(), f.cast.clone())?.with_retry_cap(Duration::from_secs(10));
    drain(&mut second).await?;
    let arrivals = f.arrivals();
    assert_eq!(arrivals.len(), 2, "one refused and one accepted request");
    let paused = arrivals[1] - arrivals[0];
    assert!(
        paused >= Duration::from_millis(2800),
        "the restarted follower kept the pause: {paused:?}"
    );
    assert_eq!(f.statuses(), [aggregate("pending", "Build is queued")]);
    Ok(())
}

#[tokio::test]
async fn a_newly_configured_forge_gets_the_current_statuses_once() -> Result<()> {
    let f = fixture(Kind::Gitea).await?;
    let parent = f.run().await?;
    finish(&f, &parent, "succeeded").await?;
    let mut row = sea_orm::IntoActiveModel::into_active_model(parent.clone());
    row.status = Set("succeeded".into());
    row.update(&f.state.db).await?;
    let mut unconfigured = (*f.config).clone();
    unconfigured.forges.clear();
    let mut before = Follower::new(Arc::new(unconfigured), f.cast.clone())?;
    drain(&mut before).await?;
    assert!(before.cursor() > 0 && f.statuses().is_empty());
    drop(before);
    let mut added = f.follower()?;
    drain(&mut added).await?;
    assert_eq!(
        f.statuses(),
        [aggregate("success", "All jobs succeeded or were cached")],
        "the new forge instance receives the newest run's state"
    );
    drain(&mut f.follower()?).await?;
    assert_eq!(
        f.statuses().len(),
        1,
        "a known instance is not backfilled again"
    );
    Ok(())
}

#[tokio::test]
async fn stopping_mid_request_leaves_the_status_for_the_next_follower() -> Result<()> {
    let f = fixture(Kind::Github).await?;
    f.run().await?;
    f.forge.answers.lock().unwrap().push_back(Answer::Stall);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let running = tokio::spawn(f.follower()?.run(stopped));
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.arrivals().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    stop.send(true)?;
    tokio::time::timeout(Duration::from_secs(2), running).await??;
    assert!(f.statuses().is_empty());
    drain(&mut f.follower()?).await?;
    assert_eq!(f.arrivals().len(), 2);
    assert_eq!(f.statuses(), [aggregate("pending", "Build is queued")]);
    Ok(())
}

#[tokio::test]
async fn an_expired_cursor_backfills_only_the_newest_run_of_each_commit_once() -> Result<()> {
    let f = fixture(Kind::Gitea).await?;
    let older = f.run().await?;
    let mut follower = f.follower()?;
    drain(&mut follower).await?;
    let newer = f.enqueue("release").await?;
    cast::server::feed::append(&f.state, &newer, "job.started", Map::new()).await?;
    for (parent, created, status) in [(&older, 100, "failed"), (&newer, 200, "succeeded")] {
        let mut row = sea_orm::IntoActiveModel::into_active_model(parent.clone());
        row.created_at = Set(created);
        row.status = Set(status.into());
        row.update(&f.state.db).await?;
    }
    tokio::time::sleep(Duration::from_millis(5)).await;
    cast::server::feed::expire(&f.state, Duration::ZERO).await?;
    assert_eq!(follower.step(Duration::ZERO).await?, 0);
    assert_eq!(
        f.statuses()[1..],
        [aggregate("success", "All jobs succeeded or were cached")]
    );
    assert_eq!(
        f.forge.statuses.lock().unwrap()[1].1["target_url"],
        format!("https://ci.example/runs/{}", newer.id)
    );
    drop(follower);
    assert_eq!(f.follower()?.step(Duration::ZERO).await?, 0);
    assert_eq!(f.statuses().len(), 2);
    Ok(())
}

#[tokio::test]
async fn statuses_follow_the_current_registration_of_a_repository() -> Result<()> {
    let f = fixture(Kind::Gitea).await?;
    let register = |name: &str, remote: &str| {
        let input = json!({
            "url": format!("{}team/{remote}.git", f.origin), "owner": "alias", "name": name
        });
        let state = f.state.clone();
        async move { database::add_repo(&state.db, serde_json::from_value(input)?, "test").await }
    };
    let neighbour = register("neighbour", "neighbour").await?;
    cast::server::pipeline::enqueue(&f.state, &neighbour.id, "main", &f.head).await?;
    let first = f.run().await?;
    let mut follower = f.follower()?;
    drain(&mut follower).await?;
    let paths = || -> Vec<String> {
        let recorded = f.forge.statuses.lock().unwrap();
        recorded.iter().map(|(path, _)| path.clone()).collect()
    };
    let at = |remote: &str| format!("team/{remote}@{}", f.head);
    assert_eq!(paths(), [at("neighbour"), at("project")]);
    let registered = repo::Entity::find_by_id(f.repository().await?)
        .one(&f.state.db)
        .await?
        .unwrap();
    let enable = |enabled: bool| {
        let mut row = sea_orm::IntoActiveModel::into_active_model(registered.clone());
        row.enabled = Set(enabled);
        row.update(&f.state.db)
    };
    enable(false).await?;
    finish(&f, &first, "succeeded").await?;
    drain(&mut follower).await?;
    assert_eq!(paths().len(), 3, "disabled repositories still report");
    enable(true).await?;
    f.enqueue("release").await?;
    assert!(cast::server::roots::delete_repo(&f.state, &registered.id).await?);
    drain(&mut follower).await?;
    assert_eq!(paths().len(), 3, "deleted repositories do not report");
    register("local-name", "other").await?;
    let moved = f.run().await?;
    drain(&mut follower).await?;
    assert_eq!(
        paths(),
        [at("neighbour"), at("project"), at("project"), at("other")]
    );
    assert_eq!(
        f.forge.statuses.lock().unwrap()[3].1["target_url"],
        format!("https://ci.example/runs/{}", moved.id)
    );
    let mut unrelated = (*f.config).clone();
    unrelated.state_directory = f.config.state_directory.with_file_name("unrelated-state");
    unrelated.forges.get_mut("local").unwrap().origin = "https://elsewhere.example/".parse()?;
    let mut unrelated = Follower::new(Arc::new(unrelated), f.cast.clone())?;
    drain(&mut unrelated).await?;
    assert!(unrelated.cursor() > 0);
    assert_eq!(paths().len(), 4, "unmatched remotes are not reported");
    Ok(())
}
