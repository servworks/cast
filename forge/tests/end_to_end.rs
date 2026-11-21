use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::{Path as FsPath, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Result, ensure};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Path, State},
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use hmac::{Hmac, Mac};
use muros_forge::{
    config::{Config, Instance, Kind},
    hooks::{Hooks, router},
    murosd::Murosd,
    status::Follower,
};
use muros_server::{
    AppState,
    database::{
        self,
        entities::{job, run, token},
    },
};
use muros_token::{Access, Permissions};
use sea_orm::{ActiveModelTrait, EntityTrait, PaginatorTrait, Set};
use serde_json::{Map, Value, json};
use sha2::Sha256;
use tower::ServiceExt;

const SECRET: &[u8] = b"test-webhook-secret-value";

#[derive(Clone, Default)]
struct Recorded {
    root: PathBuf,
    statuses: Arc<Mutex<Vec<(String, Value)>>>,
    releases: Arc<Mutex<Vec<Value>>>,
    assets: Arc<Mutex<Vec<(String, usize)>>>,
    comments: Arc<Mutex<Vec<(String, Value)>>>,
    failures: Arc<AtomicUsize>,
    failure: Arc<AtomicU16>,
}

async fn file(State(forge): State<Recorded>, Path(path): Path<String>) -> Response {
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
    Json(body): Json<Value>,
) -> Response {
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
    StatusCode::CREATED.into_response()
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
    let output = muros::git::Git::default()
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
    murosd: Murosd,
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
        router(Hooks::new(self.config.clone(), self.murosd.clone()))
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
        let response = self
            .hooks()
            .oneshot(signed(
                kind,
                id,
                event,
                &serde_json::to_vec(payload)?,
                SECRET,
            ))
            .await?;
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 65536).await?;
        Ok((status, serde_json::from_slice(&body).unwrap_or(Value::Null)))
    }

    fn follower(&self) -> Result<Follower> {
        Ok(Follower::new(self.config.clone(), self.murosd.clone())?
            .with_retry_cap(Duration::from_millis(20)))
    }

    async fn run(&self) -> Result<run::Model> {
        let id = muros_server::pipeline::enqueue(
            &self.state,
            &self.repository().await?,
            "main",
            &self.head,
        )
        .await?
        .unwrap();
        Ok(run::Entity::find_by_id(&id)
            .one(&self.state.db)
            .await?
            .unwrap())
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
        .with_state(forge.clone());
    let (forge_address, forge_task) = serve(routes).await?;
    let origin = format!("http://{forge_address}/");
    let token_secret = root.path().join("token-secret");
    std::fs::write(&token_secret, [42; 32])?;
    let mut config = muros_server::config::Config::default();
    config.state.path = root.path().join("state");
    config.build.gc_roots = root.path().join("roots");
    config.database.url = format!(
        "sqlite://{}?mode=rwc",
        root.path().join("murosd.db").display()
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
    let (encoded, claims) = state.token_key.as_ref().unwrap().issue(
        "integration:forge".into(),
        Duration::from_secs(3600),
        Access {
            repos: BTreeMap::from([(
                "alias/*".to_owned(),
                Permissions {
                    read: true,
                    trigger: true,
                    ..Default::default()
                },
            )]),
        },
    )?;
    token::ActiveModel {
        id: Set(claims.jti.clone()),
        name: Set("forge".into()),
        subject: Set(claims.sub),
        scopes: Set(serde_json::to_value(&claims.access)?),
        expiry: Set(claims.exp as i64),
        issued_by: Set("test".into()),
        revoked: Set(false),
    }
    .insert(&state.db)
    .await?;
    let token_file = root.path().join("integration-token");
    std::fs::write(&token_file, encoded)?;
    let forge_token = root.path().join("forge-token");
    std::fs::write(&forge_token, "forge-token-value-123")?;
    let hook_secret = root.path().join("hook-secret");
    std::fs::write(&hook_secret, SECRET)?;
    let (murosd_address, murosd_task) = serve(muros_server::api::router(state.clone())).await?;
    let murosd_url: url::Url = format!("http://{murosd_address}/").parse()?;
    let config = Arc::new(Config {
        listen: "127.0.0.1:0".parse()?,
        murosd: murosd_url.clone(),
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
                status_context: "muros".into(),
                job_statuses: true,
            },
        )]),
    });
    Ok(Fixture {
        murosd: Murosd::new(murosd_url, token_file)?,
        _root: root,
        state,
        forge,
        config,
        head,
        feature,
        fork,
        origin,
        tasks: vec![forge_task, murosd_task],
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
        .uri(format!("/hooks/{}", kind.as_str()))
        .header("content-type", "application/json")
        .header(format!("x-{}-event", kind.as_str()), event)
        .header(format!("x-{}-delivery", kind.as_str()), id)
        .header(name, value)
        .body(Body::from(body.to_vec()))
        .unwrap()
}

#[tokio::test]
async fn signed_pushes_become_triggers_that_murosd_verifies() -> Result<()> {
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
        while muros_server::triggers::process_one(&f.state).await? {}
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
        [("muros".into(), "pending".into(), "Build is queued".into())]
    );
    let append = |parent: &run::Model, kind: &str, fields: Value| {
        let state = f.state.clone();
        let parent = parent.clone();
        let kind = kind.to_owned();
        async move { muros_server::feed::append(&state, &parent, &kind, data(fields)).await }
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
    let second = muros_server::database::entities::run::ActiveModel {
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
            ("muros".into(), "pending".into(), "Build is running".into()),
            ("muros/test".into(), "pending".into(), "Waiting".into()),
            ("muros/lint".into(), "pending".into(), "Waiting".into()),
            ("muros/checks".into(), "pending".into(), "Waiting".into()),
            ("muros/checks".into(), "pending".into(), "Running".into()),
            ("muros/checks".into(), "success".into(), "Succeeded".into()),
            (
                "muros/test".into(),
                "pending".into(),
                "Running on remote".into()
            ),
            ("muros/test".into(), "success".into(), "Succeeded".into()),
            (
                "muros/lint".into(),
                "failure".into(),
                "job exited with code 3".into()
            ),
            (
                "muros/deploy".into(),
                "error".into(),
                "run cancelled".into()
            ),
            ("muros".into(), "pending".into(), "Build is queued".into()),
            (
                "muros".into(),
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
        muros_server::feed::append(&f.state, &first, "job.started", Map::new()).await?;
    }
    let mut finished = sea_orm::IntoActiveModel::into_active_model(first.clone());
    finished.status = Set("succeeded".into());
    finished.update(&f.state.db).await?;
    tokio::time::sleep(Duration::from_millis(5)).await;
    muros_server::feed::expire(&f.state, Duration::ZERO).await?;
    assert_eq!(follower.step(Duration::ZERO).await?, 0);
    let statuses = f.statuses();
    assert_eq!(
        statuses[before..],
        [(
            "muros".into(),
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
    muros_server::feed::append(
        &f.state,
        &parent,
        "run.finished",
        data(json!({"status": "cancelled"})),
    )
    .await?;
    muros_server::feed::append(
        &f.state,
        &parent,
        "run.finished",
        data(json!({"status": "failed"})),
    )
    .await?;
    follower.step(Duration::ZERO).await?;
    assert_eq!(
        f.statuses()[1..],
        [("muros".into(), "failure".into(), "Build failed".into())]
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
        let archive = muros_server::ci::artifact_file(&f.state, &parent.id, "publish", name);
        std::fs::create_dir_all(archive.parent().unwrap())?;
        std::fs::write(&archive, vec![7u8; 4096])?;
        stored.push(json!({"name": name, "size": 4096}));
    }
    stored[2]["nix_linked"] = json!(["./bin/app"]);
    let index = muros_server::ci::job_artifacts(&f.state, &parent.id, "publish").join("index.json");
    std::fs::write(index, serde_json::to_vec(&stored)?)?;
    let with_linked = stored.clone();
    stored.pop();
    let mut later = sea_orm::IntoActiveModel::into_active_model(parent.clone());
    later.id = Set("later-run-on-the-same-commit".into());
    let later = later.insert(&f.state.db).await?;
    muros_server::feed::append(&f.state, &later, "run.created", Map::new()).await?;
    let emit = |fields: Value| muros_server::feed::append(&f.state, &parent, "emit", data(fields));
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
    muros_server::feed::append(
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
async fn pull_requests_become_changes_whose_trust_murosd_decides() -> Result<()> {
    for kind in [Kind::Gitea, Kind::Github] {
        let f = fixture(kind).await?;
        let fork = f.fork.clone();
        let opened = pull_request(&f, "opened", 5, ("patch", &fork, "someone"));
        let (status, body) = f.push(kind, "pr-one", "pull_request", &opened).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        let untrusted = body["run_id"].as_str().unwrap().to_owned();
        assert!(!muros_server::rules::trusted(&f.state, &untrusted).await?);
        let event = muros_server::rules::event(&f.state, &untrusted)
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
        assert!(muros_server::rules::trusted(&f.state, &trusted).await?);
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
        muros_server::feed::append(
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
