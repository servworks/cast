use std::{
    collections::{BTreeMap, HashMap},
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Result;
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, Request, StatusCode, header},
    response::IntoResponse,
    routing::{get, post, put},
};
use cast::server::{
    AppState, api, cas,
    config::{Config, S3Storage},
    database::{
        self,
        entities::{job, log, run},
    },
    forge::{
        cast::Cast,
        config::{Config as ForgeConfig, Instance, Kind},
        status::Follower,
    },
    logs,
    s3::S3Client,
    token::{Access, Permissions, TokenAlg},
};
use oath::token::{REVOCATION_SIGNATURE_HEADER, RevocationWebhookPayload, sign_revocation_webhook};
use sea_orm::{ActiveModelTrait, Set};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

fn test_config(root: &std::path::Path) -> Config {
    let mut cfg = Config::default();
    cfg.database.url = "sqlite::memory:".into();
    cfg.state.path = root.join("state");
    cfg.build.gc_roots = root.join("gcroots");
    cfg.build.ssh_key_runtime_dir = root.join("run");
    cfg
}

async fn json_body(response: axum::response::Response) -> Result<Value> {
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[tokio::test]
async fn signed_revocation_webhook_revokes_jwt_and_rejects_unsigned() -> Result<()> {
    let root = tempfile::tempdir()?;
    let hs512_path = root.path().join("token-hs512");
    let webhook_secret_path = root.path().join("revocation-secret");
    std::fs::write(&hs512_path, oath::token::generate_hs512_key_b64())?;
    std::fs::write(
        &webhook_secret_path,
        "super-secret-webhook-hmac-key-123456\n",
    )?;

    let mut cfg = test_config(root.path());
    cfg.auth.token = Some(cast::server::config::Token {
        hs512_secret_file: Some(hs512_path),
        revocation_webhook_secret_file: Some(webhook_secret_path),
        issuer: Some("https://auth.example.test/".into()),
        audience: Some("cast".into()),
        ..Default::default()
    });
    let state = AppState::connect(cfg).await?;
    let app = api::router(state.clone());

    let key = state.token_key.as_ref().unwrap();
    let (user_jwt, user_claims, _) = key.issue_with_options(
        "alice".into(),
        Duration::from_secs(600),
        false,
        Access::default(),
        Some(TokenAlg::Hs512),
        None,
    )?;
    let (admin_jwt, _, _) = key.issue_with_options(
        "admin".into(),
        Duration::from_secs(600),
        true,
        Access::default(),
        Some(TokenAlg::Hs512),
        None,
    )?;

    // Valid JWT works before revocation.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/whoami")
                .header("host", "localhost")
                .header(header::AUTHORIZATION, format!("Bearer {user_jwt}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);

    let payload = RevocationWebhookPayload {
        jti: user_claims.jti.clone(),
        subject: Some("alice".into()),
        expires_at: Some(user_claims.exp as i64),
        revoked: true,
    };
    let body_bytes = serde_json::to_vec(&payload)?;

    // Unsigned request -> 401.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/internal/revocations")
                .header("host", "localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body_bytes.clone()))?,
        )
        .await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Wrong signature -> 401.
    let bad_sig = sign_revocation_webhook(b"wrong-secret", &body_bytes)?;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/internal/revocations")
                .header("host", "localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .header(REVOCATION_SIGNATURE_HEADER, bad_sig)
                .body(Body::from(body_bytes.clone()))?,
        )
        .await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Non-admin Bearer JWT -> 403.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/internal/revocations")
                .header("host", "localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {user_jwt}"))
                .body(Body::from(body_bytes.clone()))?,
        )
        .await?;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Valid HMAC-signed revocation webhook -> 200 and revokes JWT immediately.
    let good_sig = sign_revocation_webhook(b"super-secret-webhook-hmac-key-123456", &body_bytes)?;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/internal/revocations")
                .header("host", "localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .header(REVOCATION_SIGNATURE_HEADER, good_sig)
                .body(Body::from(body_bytes))?,
        )
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_body(resp).await?;
    assert_eq!(body["revoked"], true);
    assert_eq!(body["jti"], user_claims.jti);

    // Revoked JWT is now rejected with 401.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/whoami")
                .header("host", "localhost")
                .header(header::AUTHORIZATION, format!("Bearer {user_jwt}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Admin Bearer JWT can also revoke another token.
    let (second_jwt, second_claims, _) = key.issue_with_options(
        "bob".into(),
        Duration::from_secs(600),
        false,
        Access::default(),
        Some(TokenAlg::Hs512),
        None,
    )?;
    let second_body = serde_json::to_vec(&RevocationWebhookPayload {
        jti: second_claims.jti.clone(),
        subject: Some("bob".into()),
        expires_at: Some(second_claims.exp as i64),
        revoked: true,
    })?;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/internal/revocations")
                .header("host", "localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {admin_jwt}"))
                .body(Body::from(second_body))?,
        )
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/whoami")
                .header("host", "localhost")
                .header(header::AUTHORIZATION, format!("Bearer {second_jwt}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
async fn dynamic_pq_jwks_verifies_mldsa65_tokens_without_static_key() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (seed_b64, _pk_b64) = oath::token::generate_mldsa65_keypair_b64();
    let sk = oath::token::parse_mldsa65_secret_bytes(seed_b64.as_bytes())?;
    let issuer = oath::token::TokenVerifier::from_materials(
        None,
        Some(sk),
        None,
        None,
        Some("https://idp.example.test/".into()),
        Some("cast".into()),
    )?;
    let jwks_doc = issuer.pq_jwks();
    let jwks_app = Router::new().route(
        "/.well-known/servworks-pq-jwks.json",
        get({
            let doc = jwks_doc.clone();
            move || async move { Json(doc.clone()) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, jwks_app).await;
    });
    let jwks_url = format!("http://{addr}/.well-known/servworks-pq-jwks.json");

    let mut cfg = test_config(root.path());
    cfg.auth.token = Some(cast::server::config::Token {
        jwks_url: Some(jwks_url.clone()),
        issuer: Some("https://idp.example.test/".into()),
        audience: Some("cast".into()),
        ..Default::default()
    });
    let state = AppState::connect(cfg).await?;
    let token_key = state.token_key.as_ref().expect("jwks-only token key");
    let refresh_client = oath::client::build_http_client(Duration::from_secs(5))?;
    let loaded = token_key
        .verifier()
        .refresh_jwks(&refresh_client, &jwks_url)
        .await?;
    assert_eq!(loaded, 1);

    let (minted, _, _) = issuer.issue(
        "carol".into(),
        Duration::from_secs(300),
        vec!["cast".into()],
        oath::claims::ServworksClaims {
            admin: false,
            cast: Some(Access::default()),
            ..Default::default()
        },
        Some(TokenAlg::MlDsa65),
    )?;

    let app = api::router(state);
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/whoami")
                .header("host", "localhost")
                .header(header::AUTHORIZATION, format!("Bearer {minted}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let who = json_body(resp).await?;
    assert_eq!(who["sub"], "carol");
    assert_eq!(who["service"], "cast");

    server.abort();
    Ok(())
}

#[tokio::test]
async fn healthz_readyz_and_metrics_observability_endpoints() -> Result<()> {
    let root = tempfile::tempdir()?;
    let hs512_path = root.path().join("token-hs512");
    std::fs::write(&hs512_path, oath::token::generate_hs512_key_b64())?;

    let mut cfg = test_config(root.path());
    cfg.auth.token = Some(cast::server::config::Token {
        hs512_secret_file: Some(hs512_path),
        ..Default::default()
    });
    let state = AppState::connect(cfg).await?;
    let app = api::router(state.clone());

    // GET /healthz
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .header("host", "localhost")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let healthz = json_body(resp).await?;
    assert_eq!(healthz["status"], "ok");
    assert_eq!(healthz["service"], "cast");
    assert_eq!(healthz["version"], env!("CARGO_PKG_VERSION"));

    // GET /readyz
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/readyz")
                .header("host", "localhost")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let readyz = json_body(resp).await?;
    assert_eq!(readyz["status"], "ready");
    assert_eq!(readyz["checks"]["database"], "ok");

    // GET /metrics without loopback peer or admin token -> 401
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header("host", "localhost")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Non-admin JWT -> 403
    let key = state.token_key.as_ref().unwrap();
    let (reader_jwt, _, _) = key.issue_with_options(
        "reader".into(),
        Duration::from_secs(300),
        false,
        Access::default(),
        Some(TokenAlg::Hs512),
        None,
    )?;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header("host", "localhost")
                .header(header::AUTHORIZATION, format!("Bearer {reader_jwt}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Admin JWT -> 200 Prometheus text v0.0.4
    let (admin_jwt, _, _) = key.issue_with_options(
        "admin".into(),
        Duration::from_secs(300),
        true,
        Access::default(),
        Some(TokenAlg::Hs512),
        None,
    )?;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header("host", "localhost")
                .header(header::AUTHORIZATION, format!("Bearer {admin_jwt}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/plain; version=0.0.4; charset=utf-8")
    );
    let metrics_text = String::from_utf8(
        axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await?
            .to_vec(),
    )?;
    assert!(metrics_text.contains("cast_build_info{version="));
    assert!(metrics_text.contains("cast_repos_total 0"));
    assert!(metrics_text.contains("cast_s3_storage_configured 0"));
    assert!(metrics_text.contains("cast_runs_total{status=\"queued\"} 0"));

    // Loopback TCP client can scrape /metrics without auth token
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let srv = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    let client = reqwest::Client::new();
    let resp = client.get(format!("http://{addr}/metrics")).send().await?;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert!(resp.text().await?.contains("cast_build_info"));
    srv.abort();
    Ok(())
}

type RecordedAuth = (String, String, Option<String>);

#[derive(Clone, Default)]
struct MockS3 {
    objects: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    auth_headers: Arc<Mutex<Vec<RecordedAuth>>>,
}

#[tokio::test]
async fn s3_config_parsing_sigv4_signing_and_mock_roundtrip() -> Result<()> {
    let root = tempfile::tempdir()?;
    let ak_path = root.path().join("s3-access-key");
    let sk_path = root.path().join("s3-secret-key");
    let tok_path = root.path().join("s3-bearer-token");
    std::fs::write(&ak_path, "CASTTESTKEY12345\n")?;
    std::fs::write(&sk_path, "cast-test-secret-key-abcdef0123456789\n")?;
    std::fs::write(&tok_path, "ephemeral-bearer-token\n")?;

    // Config parsing & validation (static keys)
    let toml_static = format!(
        r#"
[storage.s3]
endpoint = "http://127.0.0.1:9000"
bucket = "cast-artifacts"
prefix = "ci/prod"
region = "us-east-1"
force_path_style = true
access_key_file = "{}"
secret_key_file = "{}"
"#,
        ak_path.display(),
        sk_path.display()
    );
    let parsed: Config = toml::from_str(&toml_static)?;
    parsed.validate()?;
    let s3_cfg = parsed.storage.s3.as_ref().unwrap();
    assert_eq!(s3_cfg.bucket, "cast-artifacts");
    assert_eq!(s3_cfg.prefix, "ci/prod");
    assert!(s3_cfg.force_path_style);

    // Partial static credentials must fail validation
    let toml_bad = format!(
        "[storage.s3]\nendpoint = 'http://127.0.0.1:9000'\nbucket = 'b'\naccess_key_file = '{}'\n",
        ak_path.display()
    );
    assert!(toml::from_str::<Config>(&toml_bad)?.validate().is_err());

    // Start mock S3 + ephemeral credentials server
    let mock = MockS3::default();
    let s3_router = Router::new()
        .route(
            "/api/v1/auth/s3-credentials",
            post(|headers: HeaderMap| async move {
                assert_eq!(
                    headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok()),
                    Some("Bearer ephemeral-bearer-token")
                );
                Json(json!({
                    "access_key_id": "SILT_EPHEMERAL_KEY",
                    "secret_access_key": "ephemeral-secret-key-xyz987654321",
                    "session_token": "ephemeral-session-tok",
                    "expires_in": 900,
                }))
            }),
        )
        .route(
            "/{bucket}/{*key}",
            put(
                |State(store): State<MockS3>,
                 Path((bucket, key)): Path<(String, String)>,
                 headers: HeaderMap,
                 body: Bytes| async move {
                    let auth = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    let sha = headers
                        .get("x-amz-content-sha256")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    let expected_sha = hex::encode(Sha256::digest(&body));
                    assert_eq!(sha, expected_sha);
                    assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential="));
                    let st = headers
                        .get("x-amz-security-token")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    store.auth_headers.lock().unwrap().push((auth, sha, st));
                    store
                        .objects
                        .lock()
                        .unwrap()
                        .insert(format!("{bucket}/{key}"), body.to_vec());
                    StatusCode::OK
                },
            )
            .get(
                |State(store): State<MockS3>, Path((bucket, key)): Path<(String, String)>| async move {
                    match store
                        .objects
                        .lock()
                        .unwrap()
                        .get(&format!("{bucket}/{key}"))
                        .cloned()
                    {
                        Some(data) => (StatusCode::OK, data).into_response(),
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                },
            )
            .head(
                |State(store): State<MockS3>, Path((bucket, key)): Path<(String, String)>| async move {
                    if store
                        .objects
                        .lock()
                        .unwrap()
                        .contains_key(&format!("{bucket}/{key}"))
                    {
                        StatusCode::OK
                    } else {
                        StatusCode::NOT_FOUND
                    }
                },
            )
            .delete(
                |State(store): State<MockS3>, Path((bucket, key)): Path<(String, String)>| async move {
                    store
                        .objects
                        .lock()
                        .unwrap()
                        .remove(&format!("{bucket}/{key}"));
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .with_state(mock.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, s3_router).await;
    });

    // 1. Static credentials roundtrip (PUT / HEAD / GET / DELETE)
    let client = S3Client::new(S3Storage {
        endpoint: format!("http://{addr}").parse()?,
        bucket: "cast-artifacts".into(),
        prefix: "ci/prod".into(),
        region: "us-east-1".into(),
        force_path_style: true,
        access_key_file: Some(ak_path),
        secret_key_file: Some(sk_path),
        credentials_url: None,
        token_file: None,
    })?;
    client
        .put_object(
            "logs/run-1.log",
            b"hello from s3 log\n".to_vec(),
            "text/plain",
        )
        .await?;
    assert!(client.head_object("logs/run-1.log").await?);
    assert!(!client.head_object("logs/missing.log").await?);
    assert_eq!(
        client.get_object("logs/run-1.log").await?,
        Some(b"hello from s3 log\n".to_vec())
    );
    assert_eq!(client.get_object("logs/missing.log").await?, None);
    client.delete_object("logs/run-1.log").await?;
    assert!(!client.head_object("logs/run-1.log").await?);

    // 2. Ephemeral credentials exchange roundtrip (verifies x-amz-security-token)
    let eph_client = S3Client::new(S3Storage {
        endpoint: format!("http://{addr}").parse()?,
        bucket: "cast-artifacts".into(),
        prefix: String::new(),
        region: "us-east-1".into(),
        force_path_style: true,
        access_key_file: None,
        secret_key_file: None,
        credentials_url: Some(format!("http://{addr}/api/v1/auth/s3-credentials").parse()?),
        token_file: Some(tok_path),
    })?;
    eph_client
        .put_object(
            "cas/aa/blob1",
            b"blob-bytes".to_vec(),
            "application/octet-stream",
        )
        .await?;
    assert_eq!(
        eph_client.get_object("cas/aa/blob1").await?,
        Some(b"blob-bytes".to_vec())
    );
    let recorded_auth = mock.auth_headers.lock().unwrap();
    assert_eq!(recorded_auth.len(), 2);
    assert!(recorded_auth[0].0.contains("CASTTESTKEY12345"));
    assert_eq!(recorded_auth[0].2, None);
    assert!(recorded_auth[1].0.contains("SILT_EPHEMERAL_KEY"));
    assert_eq!(recorded_auth[1].2.as_deref(), Some("ephemeral-session-tok"));

    srv.abort();
    Ok(())
}

#[derive(Clone, Default)]
struct MockForgeReleases {
    releases: Arc<Mutex<Vec<Value>>>,
    external_assets: Arc<Mutex<Vec<HashMap<String, String>>>>,
    binary_uploads: Arc<Mutex<usize>>,
}

#[tokio::test]
async fn forge_external_release_links_publish_without_uploading_tarballs() -> Result<()> {
    let root = tempfile::tempdir()?;
    let cast_secret = root.path().join("cast-token-secret");
    std::fs::write(&cast_secret, oath::token::generate_hs512_key_b64())?;

    // Start mock Gitea API server
    let recorded = MockForgeReleases::default();
    let forge_router = Router::new()
        .route(
            "/api/v1/repos/{owner}/{name}/releases",
            post(
                |State(rec): State<MockForgeReleases>, Json(body): Json<Value>| async move {
                    rec.releases.lock().unwrap().push(body);
                    (StatusCode::CREATED, Json(json!({ "id": 42 })))
                },
            ),
        )
        .route(
            "/api/v1/repos/{owner}/{name}/releases/{id}/assets",
            post(
                |State(rec): State<MockForgeReleases>,
                 Query(params): Query<HashMap<String, String>>,
                 headers: HeaderMap| async move {
                    let ct = headers
                        .get(header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default();
                    if ct.starts_with("multipart/form-data") {
                        *rec.binary_uploads.lock().unwrap() += 1;
                    } else {
                        rec.external_assets.lock().unwrap().push(params);
                    }
                    (StatusCode::CREATED, Json(json!({ "id": 1 })))
                },
            ),
        )
        .with_state(recorded.clone());
    let forge_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let forge_addr = forge_listener.local_addr()?;
    let forge_srv = tokio::spawn(async move {
        let _ = axum::serve(forge_listener, forge_router).await;
    });

    // Start cast server with one repo & a release emit with link_only = true
    let mut cfg = test_config(root.path());
    cfg.auth.token = Some(cast::server::config::Token {
        hs512_secret_file: Some(cast_secret),
        ..Default::default()
    });
    let state = AppState::connect(cfg).await?;
    let (forge_jwt, _, _) = state.token_key.as_ref().unwrap().issue_with_options(
        "forge".into(),
        Duration::from_secs(3600),
        false,
        Access {
            repos: BTreeMap::from([(
                "*/*".into(),
                Permissions {
                    read: true,
                    trigger: true,
                    ..Default::default()
                },
            )]),
            exec: false,
        },
        Some(TokenAlg::Hs512),
        None,
    )?;
    let cast_token_file = root.path().join("forge-cast-token");
    std::fs::write(&cast_token_file, format!("{forge_jwt}\n"))?;
    let forge_token_file = root.path().join("gitea-token");
    std::fs::write(&forge_token_file, "gitea-api-token-value-123456\n")?;

    let cast_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let cast_addr = cast_listener.local_addr()?;
    let cast_app = api::router(state.clone());
    let cast_srv = tokio::spawn(async move {
        let _ = axum::serve(cast_listener, cast_app).await;
    });

    let repo_row = database::add_repo(
        &state.db,
        serde_json::from_value(json!({
            "url": format!("http://{forge_addr}/team/project.git"),
            "owner": "team",
            "name": "project",
        }))?,
        "test",
    )
    .await?;
    let run_id = uuid::Uuid::new_v4().to_string();
    let head = "a".repeat(40);
    let run_row = run::ActiveModel {
        id: Set(run_id.clone()),
        repo_id: Set(repo_row.id.clone()),
        branch: Set("refs/tags/v1.0.0".into()),
        commit: Set(head),
        tree_hash: Set(None),
        status: Set("building".into()),
        priority: Set(0),
        created_at: Set(database::now()),
        started_at: Set(None),
        finished_at: Set(None),
        eval_log_id: Set(None),
        config: Set(json!({})),
        error: Set(None),
        ..Default::default()
    }
    .insert(&state.db)
    .await?;

    let mut emit_data = Map::new();
    emit_data.insert("event".into(), json!("release"));
    emit_data.insert("job".into(), json!("package"));
    emit_data.insert("job_id".into(), json!("job-123"));
    emit_data.insert("trusted".into(), json!(true));
    emit_data.insert(
        "artifacts".into(),
        json!([{ "name": "dist", "size": 1024, "files": 1 }]),
    );
    emit_data.insert(
        "data".into(),
        json!({
            "tag": "v1.0.0",
            "name": "Release v1.0.0",
            "body": "Initial release",
            "artifacts": true,
            "link_only": true,
            "external_assets": [
                {
                    "name": "app-linux-x86_64.tar.zst",
                    "url": "https://artifacts.example.org/team/project/v1.0.0/app-linux-x86_64.tar.zst",
                    "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                }
            ]
        }),
    );
    cast::server::feed::append(&state, &run_row, "emit", emit_data).await?;

    let forge_cfg = Arc::new(ForgeConfig {
        listen: "127.0.0.1:0".parse()?,
        cast: format!("http://{cast_addr}/").parse()?,
        public_url: Some("https://ci.example.org/".parse()?),
        token_file: cast_token_file.clone(),
        state_directory: root.path().join("forge-state"),
        forges: BTreeMap::from([(
            "gitea".into(),
            Instance {
                kind: Kind::Gitea,
                origin: format!("http://{forge_addr}/").parse()?,
                api_endpoint: format!("http://{forge_addr}/api/v1/").parse()?,
                webhook_secret_file: None,
                token_file: Some(forge_token_file),
                status_context: "cast".into(),
                job_statuses: true,
                release_link_only: false,
            },
        )]),
    });
    let cast_client = Cast::new(forge_cfg.cast.clone(), cast_token_file)?;
    let mut follower = Follower::new(forge_cfg, cast_client)?;
    follower.step(Duration::ZERO).await?;

    let releases = recorded.releases.lock().unwrap();
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0]["tag_name"], "v1.0.0");
    let body = releases[0]["body"].as_str().unwrap();
    assert!(body.contains("Initial release"));
    assert!(body.contains("app-linux-x86_64.tar.zst"));
    assert!(
        body.contains("https://artifacts.example.org/team/project/v1.0.0/app-linux-x86_64.tar.zst")
    );

    let assets = recorded.external_assets.lock().unwrap();
    assert_eq!(assets.len(), 1);
    assert_eq!(
        assets[0].get("name").map(String::as_str),
        Some("app-linux-x86_64.tar.zst")
    );
    assert_eq!(
        assets[0].get("external_url").map(String::as_str),
        Some("https://artifacts.example.org/team/project/v1.0.0/app-linux-x86_64.tar.zst")
    );
    assert_eq!(
        assets[0].get("sha256").map(String::as_str),
        Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
    );
    assert_eq!(*recorded.binary_uploads.lock().unwrap(), 0);

    cast_srv.abort();
    forge_srv.abort();
    Ok(())
}

#[tokio::test]
async fn nested_and_urlencoded_repo_paths_lookup_and_trigger() -> Result<()> {
    let root = tempfile::tempdir()?;
    let hs512_path = root.path().join("token-hs512");
    std::fs::write(&hs512_path, oath::token::generate_hs512_key_b64())?;

    let mut cfg = test_config(root.path());
    cfg.auth.token = Some(cast::server::config::Token {
        hs512_secret_file: Some(hs512_path),
        ..Default::default()
    });
    let state = AppState::connect(cfg).await?;
    let (admin_jwt, _, _) = state.token_key.as_ref().unwrap().issue_with_options(
        "admin".into(),
        Duration::from_secs(600),
        true,
        Access::default(),
        Some(TokenAlg::Hs512),
        None,
    )?;

    let added = database::add_repo(
        &state.db,
        serde_json::from_value(json!({
            "url": "https://forge.example.org/alice/team/app.git",
            "owner": "alice/team",
            "name": "app",
        }))?,
        "admin",
    )
    .await?;
    assert_eq!(added.owner, "alice/team");
    assert_eq!(added.name, "app");

    let app = api::router(state);

    // 1. Lookup via URL-encoded 2-segment path AND unencoded nested path
    for uri in [
        "/api/v1/repos/alice%2Fteam/app",
        "/api/v1/repos/alice/team/app",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("host", "localhost")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        let val = json_body(resp).await?;
        assert_eq!(val["id"], added.id);
    }

    // 2. Runs listing via both forms
    for uri in [
        "/api/v1/repos/alice%2Fteam/app/runs",
        "/api/v1/repos/alice/team/app/runs",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("host", "localhost")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
    }

    // 3. Triggers via both forms
    let trigger_body = json!({
        "kind": "push",
        "ref": "refs/heads/main",
        "commit": "b".repeat(40),
    })
    .to_string();
    for uri in [
        "/api/v1/repos/alice%2Fteam/app/triggers",
        "/api/v1/repos/alice/team/app/triggers",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("host", "localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_jwt}"))
                    .body(Body::from(trigger_body.clone()))?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::ACCEPTED, "{uri}");
    }

    // 4. Token-exchange config validates cleanly in [publish]
    let pub_toml = r#"
[publish]
bank-endpoint = "https://bank.example.org"
token-exchange-url = "https://auth.example.org/api/v1/auth/token-exchange"
subject-token-file = "/run/credentials/cast.service/subject-token"
bank-audience = "bank"
token-exchange-ttl-secs = 300
"#;
    let pub_cfg: Config = toml::from_str(pub_toml)?;
    pub_cfg.validate()?;

    // 5. Nested badges work via both %2F and unencoded multi-segment paths
    for uri in ["/badge/alice%2Fteam/app.svg", "/badge/alice/team/app.svg"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("host", "localhost")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "image/svg+xml");
    }

    // 6. Uniform ErrorEnvelope shape and normalized GET /api/v1/auth/ssh-keys
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/ssh-keys")
                .header("host", "localhost")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    let err_body = json_body(unauth).await?;
    assert_eq!(err_body["error"], "unauthorized");
    assert!(err_body["message"].as_str().is_some_and(|m| !m.is_empty()));

    let keys_resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/ssh-keys")
                .header("host", "localhost")
                .header(header::AUTHORIZATION, format!("Bearer {admin_jwt}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(keys_resp.status(), StatusCode::OK);
    assert_eq!(json_body(keys_resp).await?, json!({ "ssh_keys": [] }));
    Ok(())
}

#[tokio::test]
async fn s3_artifact_log_and_cas_eviction_fallback_and_hydration() -> Result<()> {
    let root = tempfile::tempdir()?;
    let ak_path = root.path().join("s3-ak");
    let sk_path = root.path().join("s3-sk");
    let hs512_path = root.path().join("token-hs512");
    std::fs::write(&ak_path, "EVICTTESTKEY1234\n")?;
    std::fs::write(&sk_path, "evict-test-secret-key-0123456789abcdef\n")?;
    std::fs::write(&hs512_path, oath::token::generate_hs512_key_b64())?;

    let mock = MockS3::default();
    let s3_router = Router::new()
        .route(
            "/{bucket}/{*key}",
            put(
                |State(store): State<MockS3>,
                 Path((bucket, key)): Path<(String, String)>,
                 body: Bytes| async move {
                    store
                        .objects
                        .lock()
                        .unwrap()
                        .insert(format!("{bucket}/{key}"), body.to_vec());
                    StatusCode::OK
                },
            )
            .get(
                |State(store): State<MockS3>, Path((bucket, key)): Path<(String, String)>| async move {
                    match store
                        .objects
                        .lock()
                        .unwrap()
                        .get(&format!("{bucket}/{key}"))
                        .cloned()
                    {
                        Some(data) => (StatusCode::OK, data).into_response(),
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                },
            ),
        )
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, s3_router).await;
    });

    let mut cfg = test_config(root.path());
    cfg.auth.token = Some(cast::server::config::Token {
        hs512_secret_file: Some(hs512_path),
        ..Default::default()
    });
    cfg.storage.s3 = Some(S3Storage {
        endpoint: format!("http://{addr}").parse()?,
        bucket: "cast-store".into(),
        prefix: "env".into(),
        region: "us-east-1".into(),
        force_path_style: true,
        access_key_file: Some(ak_path),
        secret_key_file: Some(sk_path),
        credentials_url: None,
        token_file: None,
    });
    let state = AppState::connect(cfg).await?;
    let (admin_jwt, _, _) = state.token_key.as_ref().unwrap().issue_with_options(
        "admin".into(),
        Duration::from_secs(600),
        true,
        Access::default(),
        Some(TokenAlg::Hs512),
        None,
    )?;

    // Seed repo, run, job, and log
    let repo_row = database::add_repo(
        &state.db,
        serde_json::from_value(json!({
            "url": "https://forge.example/team/app.git",
            "owner": "team",
            "name": "app",
        }))?,
        "admin",
    )
    .await?;
    let run_id = uuid::Uuid::new_v4().to_string();
    let job_id = uuid::Uuid::new_v4().to_string();
    let log_id = uuid::Uuid::new_v4().to_string();
    let log_path = state.config.state.path.join("logs").join(&log_id);
    let capture = state
        .logs
        .create(&log_id, log_path.clone(), 64 * 1024)
        .await?;
    log::ActiveModel {
        id: Set(log_id.clone()),
        path: Set(log_path.to_string_lossy().into_owned()),
        size: Set(0),
        truncated: Set(false),
    }
    .insert(&state.db)
    .await?;
    run::ActiveModel {
        id: Set(run_id.clone()),
        repo_id: Set(repo_row.id.clone()),
        branch: Set("main".into()),
        commit: Set("c".repeat(40)),
        tree_hash: Set(None),
        status: Set("succeeded".into()),
        priority: Set(0),
        created_at: Set(database::now()),
        started_at: Set(None),
        finished_at: Set(None),
        eval_log_id: Set(None),
        config: Set(json!({})),
        error: Set(None),
        ..Default::default()
    }
    .insert(&state.db)
    .await?;
    job::ActiveModel {
        id: Set(job_id.clone()),
        run_id: Set(run_id.clone()),
        attr: Set("@job::package".into()),
        system: Set("x86_64-linux".into()),
        drv_path: Set(String::new()),
        outputs: Set(json!([])),
        cache_status: Set("local".into()),
        status: Set("succeeded".into()),
        builder: Set(None),
        started_at: Set(None),
        finished_at: Set(None),
        log_id: Set(Some(log_id.clone())),
        error: Set(None),
        attempts: Set(1),
    }
    .insert(&state.db)
    .await?;

    // 1. Log mirror on finish -> delete local log dir -> verify GET /log and SSE /log/stream from S3
    capture
        .append(b"line one from s3\nline two\n".to_vec())
        .await?;
    logs::finish(&state, &log_id, &capture).await?;
    drop(capture);
    std::fs::remove_dir_all(&log_path)?;
    assert!(!log_path.exists());

    let app = api::router(state.clone());
    let log_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/jobs/{job_id}/log"))
                .header("host", "localhost")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(log_resp.status(), StatusCode::OK);
    let log_bytes = axum::body::to_bytes(log_resp.into_body(), 1024 * 1024).await?;
    assert_eq!(log_bytes.as_ref(), b"line one from s3\nline two\n");

    let sse_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/jobs/{job_id}/log/stream"))
                .header("host", "localhost")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let sse_text = String::from_utf8(
        axum::body::to_bytes(sse_resp.into_body(), 1024 * 1024)
            .await?
            .to_vec(),
    )?;
    assert!(sse_text.contains("event: reset"));
    assert!(sse_text.contains("event: data"));
    assert!(sse_text.contains("event: done"));

    // 2. Artifact mirror -> delete local artifacts dir -> verify list + download from S3
    let s3 = state.s3.as_ref().unwrap();
    let archive_bytes = b"mock-tar-payload-from-s3".to_vec();
    let index_json = serde_json::to_vec(&json!([
        { "name": "dist", "size": archive_bytes.len(), "files": 1 }
    ]))?;
    s3.put_object(
        &format!("artifacts/{run_id}/package/dist.tar"),
        archive_bytes.clone(),
        "application/x-tar",
    )
    .await?;
    s3.put_object(
        &format!("artifacts/{run_id}/package/index.json"),
        index_json,
        "application/json",
    )
    .await?;
    let local_art_dir = state.config.state.path.join("artifacts");
    if local_art_dir.exists() {
        std::fs::remove_dir_all(&local_art_dir)?;
    }

    let list_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/jobs/{job_id}/artifacts"))
                .header("host", "localhost")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(list_resp.status(), StatusCode::OK);
    let listed = json_body(list_resp).await?;
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["name"], "dist");

    let dl_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/jobs/{job_id}/artifacts/dist"))
                .header("host", "localhost")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(dl_resp.status(), StatusCode::OK);
    let dl_bytes = axum::body::to_bytes(dl_resp.into_body(), 1024 * 1024).await?;
    assert_eq!(dl_bytes.as_ref(), archive_bytes.as_slice());

    // 3. CAS store_batch mirrors to S3 -> delete local CAS -> verify /cas/missing, verify_manifest_blobs, and materialize_worktree hydrate from S3
    let blob_data = b"hello content-addressed s3 blob\n".to_vec();
    let blob_hash = blake3::hash(&blob_data).to_hex().to_string();
    let encoded = cas::encode_blob_batch(std::slice::from_ref(&blob_data))?;
    let (stored_count, _) = cas::store_batch(&state, Bytes::from(encoded)).await?;
    assert_eq!(stored_count, 1);

    // Delete local CAS directory completely
    std::fs::remove_dir_all(cas::cas_root(&state.config.state.path))?;
    assert!(!cas::blob_path(&state.config.state.path, &blob_hash).exists());

    // /api/v1/cas/missing hydrates from S3 and reports zero missing
    let missing_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/cas/missing")
                .header("host", "localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {admin_jwt}"))
                .body(Body::from(json!({ "hashes": [&blob_hash] }).to_string()))?,
        )
        .await?;
    assert_eq!(missing_resp.status(), StatusCode::OK);
    let missing_json = json_body(missing_resp).await?;
    assert_eq!(missing_json["missing"], json!([]));
    assert!(cas::blob_path(&state.config.state.path, &blob_hash).is_file());

    // Delete local CAS again -> verify_manifest_blobs_with_s3 hydrates from S3
    std::fs::remove_dir_all(cas::cas_root(&state.config.state.path))?;
    let manifest = cas::TreeManifest {
        files: vec![cas::ManifestFile {
            path: "hello.txt".into(),
            blake3: blob_hash.clone(),
            size: blob_data.len() as u64,
            mode: 0o644,
        }],
        symlinks: vec![],
    };
    cas::verify_manifest_blobs_with_s3(
        &state.db,
        &state.config.state.path,
        state.s3.as_deref(),
        &manifest,
    )
    .await?;
    assert!(cas::blob_path(&state.config.state.path, &blob_hash).is_file());

    // Delete local CAS again -> hydrate_manifest_from_s3 + materialize_worktree restores file
    std::fs::remove_dir_all(cas::cas_root(&state.config.state.path))?;
    cas::hydrate_manifest_from_s3(&state, &manifest).await?;
    let worktree = root.path().join("wt");
    cas::materialize_worktree(state.config.state.path.clone(), manifest, worktree.clone()).await?;
    assert_eq!(std::fs::read(worktree.join("hello.txt"))?, blob_data);

    srv.abort();
    Ok(())
}
