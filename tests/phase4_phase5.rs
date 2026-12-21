use std::{
    collections::BTreeMap,
    net::SocketAddr,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Result;
use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode, header},
    routing::{post, put},
};
use cast::server::{
    AppState, api, builders,
    config::Config,
    core::logstore,
    database::{
        self,
        entities::{builder, job, job_reuse, log, pin_owner, publish_queue, run, token},
    },
    provenance::{self, DsseEnvelope, OciDescriptor},
    token::{Access, Permissions},
    webhooks,
};
use sea_orm::{ActiveModelTrait, EntityTrait, Set};
use serde_json::{Value, json};
use tokio::process::Command;
use tower::ServiceExt;

async fn setup_app(
    with_mldsa65: bool,
    allow_private_webhooks: bool,
) -> Result<(tempfile::TempDir, AppState, Option<String>)> {
    let root = tempfile::tempdir()?;
    let token_secret = root.path().join("token-secret");
    std::fs::write(&token_secret, "test-hs256-token-secret-value-0123456789")?;
    let mut cfg = Config::default();
    cfg.database.url = "sqlite::memory:".into();
    cfg.state.path = root.path().join("state");
    cfg.build.gc_roots = root.path().join("gcroots");
    cfg.build.ssh_key_runtime_dir = root.path().join("runtime");
    cfg.token.hs256_secret_file = Some(token_secret);
    cfg.webhooks.allow_private_urls = allow_private_webhooks;
    cfg.webhooks.max_attempts = 2;

    let mut pubkey_b64 = None;
    if with_mldsa65 {
        let (seed_b64, pk_b64) = oath::token::generate_mldsa65_keypair_b64();
        let sk_path = root.path().join("mldsa65.key");
        let pk_path = root.path().join("mldsa65.pub");
        std::fs::write(&sk_path, &seed_b64)?;
        std::fs::write(&pk_path, &pk_b64)?;
        cfg.token.mldsa65_secret_file = Some(sk_path);
        cfg.token.mldsa65_pubkey_file = Some(pk_path);
        pubkey_b64 = Some(pk_b64);
    }

    let state = AppState::new(cfg).await?;
    Ok((root, state, pubkey_b64))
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
        id: Set(claims.jti),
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
    let mut b = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(uri)
        .header("host", "localhost");
    if let Some(t) = token {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    if body.is_null() {
        b.body(Body::empty()).unwrap()
    } else {
        b.header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap()
    }
}

async fn json_of(resp: axum::response::Response) -> Result<Value> {
    let bytes = to_bytes(resp.into_body(), 4 * 1024 * 1024).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn admin_perms() -> Permissions {
    Permissions {
        admin: true,
        control: true,
        trigger: true,
        read: true,
        register: true,
        exec: true,
    }
}

#[tokio::test]
async fn phase4_provenance_generation_verification_privacy_and_oci_referrer() -> Result<()> {
    let (root, state, pubkey_b64) = setup_app(true, true).await?;
    let app = api::router(state.clone());
    let admin = issue_token(&state, "*/*", admin_perms()).await?;
    let reader = issue_token(
        &state,
        "acme/secret-svc",
        Permissions {
            read: true,
            ..Default::default()
        },
    )
    .await?;

    let repo = database::add_repo(
        &state.db,
        serde_json::from_value(json!({
            "url": "https://git.example/acme/secret-svc.git",
            "owner": "acme",
            "name": "secret-svc",
            "private": true
        }))?,
        "admin",
    )
    .await?;

    let now = database::now();
    let run_row = run::ActiveModel {
        id: Set("run-prov-1".into()),
        repo_id: Set(repo.id.clone()),
        branch: Set("main".into()),
        commit: Set("a".repeat(40)),
        tree_hash: Set(None),
        status: Set("succeeded".into()),
        priority: Set(0),
        created_at: Set(now),
        started_at: Set(Some(now)),
        finished_at: Set(Some(now + 1000)),
        eval_log_id: Set(None),
        config: Set(json!({})),
        error: Set(None),
        parent_run_id: Set(None),
        run_number: Set(Some(1)),
        attempt: Set(1),
        pr_number: Set(None),
    }
    .insert(&state.db)
    .await?;

    let out_file = root.path().join("artifact-bin");
    std::fs::write(&out_file, b"signed-binary-payload")?;
    let out_path = out_file.to_string_lossy().into_owned();
    let job_row = job::ActiveModel {
        id: Set("job-prov-1".into()),
        run_id: Set(run_row.id.clone()),
        attr: Set("packages.x86_64-linux.app".into()),
        system: Set("x86_64-linux".into()),
        drv_path: Set(format!("/nix/store/{}-app.drv", "0".repeat(32))),
        outputs: Set(json!({"out": out_path})),
        cache_status: Set("notBuilt".into()),
        status: Set("succeeded".into()),
        builder: Set(Some("worker-1".into())),
        started_at: Set(Some(now)),
        finished_at: Set(Some(now + 500)),
        log_id: Set(None),
        error: Set(None),
        attempts: Set(1),
    }
    .insert(&state.db)
    .await?;

    let outputs = BTreeMap::from([("out".into(), out_path.clone())]);
    let created =
        provenance::record_job_provenance(&state, &run_row, &job_row, &outputs, None).await?;
    assert_eq!(created.len(), 1);
    let prov_id = created[0].id.clone();

    // Push OCI referrer attestation against a mock Bank registry.
    let pushed_manifests: Arc<Mutex<Vec<String>>> = Arc::default();
    let pushed_clone = pushed_manifests.clone();
    let oci_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let oci_base = format!("http://{}", oci_listener.local_addr()?);
    let oci_app = Router::new()
        .route(
            "/v2/packages/acme/secret-svc/blobs/uploads/",
            post(|| async {
                (
                    StatusCode::ACCEPTED,
                    [(
                        header::LOCATION,
                        "/v2/packages/acme/secret-svc/blobs/uploads/u1",
                    )],
                )
            }),
        )
        .route(
            "/v2/packages/acme/secret-svc/blobs/uploads/u1",
            put(|| async { StatusCode::CREATED }),
        )
        .route(
            "/v2/packages/acme/secret-svc/manifests/{digest}",
            put(
                move |axum::extract::Path(digest): axum::extract::Path<String>| {
                    let store = pushed_clone.clone();
                    async move {
                        store.lock().unwrap().push(digest);
                        StatusCode::CREATED
                    }
                },
            ),
        );
    let oci_task = tokio::spawn(async move {
        axum::serve(oci_listener, oci_app).await.unwrap();
    });
    let digests = provenance::push_job_oci_referrers(
        &state,
        &job_row.id,
        &oci_base,
        "packages/acme/secret-svc",
        Some("bank-tok"),
        &OciDescriptor {
            media_type: provenance::OCI_MANIFEST_MEDIA_TYPE.into(),
            digest: "sha256:1234567890abcdef".into(),
            size: 123,
        },
    )
    .await?;
    oci_task.abort();
    assert_eq!(digests.len(), 1);
    assert_eq!(pushed_manifests.lock().unwrap().len(), 1);

    // Anonymous caller cannot read private repo provenance.
    let resp = app
        .clone()
        .oneshot(req(
            "GET",
            "/api/v1/jobs/job-prov-1/provenance",
            None,
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Authorized reader sees job provenance and Bank referrer digest.
    let resp = app
        .clone()
        .oneshot(req(
            "GET",
            "/api/v1/jobs/job-prov-1/provenance",
            Some(&reader),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let job_prov = json_of(resp).await?;
    assert_eq!(job_prov["count"], 1);
    assert_eq!(job_prov["records"][0]["bank_referrer_digest"], digests[0]);
    let env_val = job_prov["records"][0]["envelope"].clone();

    // Run provenance endpoint returns the same record.
    let resp = app
        .clone()
        .oneshot(req(
            "GET",
            "/api/v1/runs/run-prov-1/provenance",
            Some(&reader),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let run_prov = json_of(resp).await?;
    assert_eq!(run_prov["count"], 1);

    // GET /api/v1/jobs/{id} surfaces provenance_count and signed summary.
    let resp = app
        .clone()
        .oneshot(req(
            "GET",
            "/api/v1/jobs/job-prov-1",
            Some(&reader),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let job_detail = json_of(resp).await?;
    assert_eq!(job_detail["provenance_count"], 1);
    assert_eq!(job_detail["provenance"]["signed"], true);

    // Verify by job_id using server's configured ML-DSA-65 pubkey.
    let resp = app
        .clone()
        .oneshot(req(
            "POST",
            "/api/v1/provenance/verify",
            Some(&reader),
            json!({"job_id": "job-prov-1"}),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let verified = json_of(resp).await?;
    assert_eq!(verified["valid"], true);
    assert_eq!(
        verified["predicate_type"],
        provenance::SLSA_PROVENANCE_V1_TYPE
    );
    assert!(verified["key_id"].as_str().is_some());

    // Verify by provenance_id with explicit pubkey.
    let resp = app
        .clone()
        .oneshot(req(
            "POST",
            "/api/v1/provenance/verify",
            Some(&admin),
            json!({"provenance_id": prov_id, "pubkey": pubkey_b64.as_deref().unwrap()}),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(json_of(resp).await?["valid"], true);

    // Tampered DSSE envelope must fail verification.
    let mut tampered: DsseEnvelope = serde_json::from_value(env_val)?;
    tampered.payload.replace_range(0..4, "AAAA");
    let resp = app
        .clone()
        .oneshot(req(
            "POST",
            "/api/v1/provenance/verify",
            Some(&admin),
            json!({"envelope": tampered}),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let bad = json_of(resp).await?;
    assert_eq!(bad["valid"], false);
    Ok(())
}

#[tokio::test]
async fn phase4_queues_analytics_metrics_tokens_gc_and_webhooks() -> Result<()> {
    let (_root, state, _) = setup_app(false, true).await?;
    let app = api::router(state.clone());
    let admin = issue_token(&state, "*/*", admin_perms()).await?;
    let reader = issue_token(
        &state,
        "acme/app",
        Permissions {
            read: true,
            ..Default::default()
        },
    )
    .await?;

    let repo = database::add_repo(
        &state.db,
        serde_json::from_value(json!({
            "url": "https://git.example/acme/app.git",
            "owner": "acme",
            "name": "app"
        }))?,
        "admin",
    )
    .await?;

    // Register builders: one healthy enabled, one draining.
    let now = database::now();
    for (id, name, jobs_cap, draining, last_check, last_error) in [
        ("b-1", "worker-alpha", 4, false, Some(now), None),
        ("b-2", "worker-beta", 2, true, Some(now), Some("offline")),
    ] {
        builder::ActiveModel {
            id: Set(id.into()),
            name: Set(name.into()),
            address: Set("127.0.0.1:22".into()),
            user: Set("nix-ssh".into()),
            jobs: Set(jobs_cap),
            speed: Set(1),
            features: Set(json!([])),
            host_key: Set("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIMockKey".into()),
            enabled: Set(true),
            last_check: Set(last_check),
            last_error: Set(last_error.map(str::to_owned)),
            draining: Set(draining),
        }
        .insert(&state.db)
        .await?;
    }

    // Seed active eval run, active building run, and historical runs with flaky job.
    let same_commit = "b".repeat(40);
    for (rid, status, ts) in [
        ("run-eval", "queued", now),
        ("run-build", "building", now - 1000),
        ("run-ok-1", "succeeded", now - 5000),
        ("run-fail-1", "failed", now - 4000),
        ("run-old", "succeeded", now - 120 * 86_400_000),
    ] {
        run::ActiveModel {
            id: Set(rid.into()),
            repo_id: Set(repo.id.clone()),
            branch: Set("main".into()),
            commit: Set(same_commit.clone()),
            tree_hash: Set(None),
            status: Set(status.into()),
            priority: Set(0),
            created_at: Set(ts),
            started_at: Set(Some(ts)),
            finished_at: Set(matches!(status, "succeeded" | "failed").then_some(ts + 1000)),
            eval_log_id: Set(None),
            config: Set(json!({})),
            error: Set(None),
            parent_run_id: Set(None),
            run_number: Set(Some(1)),
            attempt: Set(1),
            pr_number: Set(None),
        }
        .insert(&state.db)
        .await?;
    }

    for (jid, rid, attr, status, cache_status, bname, dur_ms) in [
        (
            "j-running",
            "run-build",
            "app",
            "building",
            "notBuilt",
            Some("worker-alpha"),
            None,
        ),
        (
            "j-queued",
            "run-build",
            "lint",
            "queued",
            "notBuilt",
            None,
            None,
        ),
        (
            "j-flake-pass",
            "run-ok-1",
            "flaky-test",
            "succeeded",
            "notBuilt",
            Some("worker-alpha"),
            Some(200),
        ),
        (
            "j-flake-fail",
            "run-fail-1",
            "flaky-test",
            "failed",
            "notBuilt",
            Some("worker-alpha"),
            Some(800),
        ),
        (
            "j-cached",
            "run-ok-1",
            "cached-pkg",
            "cached",
            "cached",
            Some("worker-alpha"),
            Some(100),
        ),
    ] {
        job::ActiveModel {
            id: Set(jid.into()),
            run_id: Set(rid.into()),
            attr: Set(attr.into()),
            system: Set("x86_64-linux".into()),
            drv_path: Set(format!("/nix/store/{}-{attr}.drv", "0".repeat(32))),
            outputs: Set(json!({})),
            cache_status: Set(cache_status.into()),
            status: Set(status.into()),
            builder: Set(bname.map(str::to_owned)),
            started_at: Set(Some(now - 2000)),
            finished_at: Set(dur_ms.map(|d| now - 2000 + d)),
            log_id: Set(None),
            error: Set((status == "failed").then_some("boom".into())),
            attempts: Set(1),
        }
        .insert(&state.db)
        .await?;
    }
    job_reuse::ActiveModel {
        id: Set("j-cached".into()),
        source_run_id: Set("run-ok-1".into()),
        source_job_id: Set("j-flake-pass".into()),
        source_log_id: Set(None),
        source_finished_at: Set(now - 1000),
        source_error: Set(None),
    }
    .insert(&state.db)
    .await?;

    publish_queue::ActiveModel {
        id: Set("pub-1".into()),
        job_id: Set("j-flake-pass".into()),
        target_cache: Set("packages".into()),
        pin_name: Set(None),
        attempts: Set(1),
        last_error: Set(Some("timeout".into())),
        next_attempt_at: Set(now),
        status: Set("failed".into()),
    }
    .insert(&state.db)
    .await?;

    // 1. Live queues check.
    let resp = app
        .clone()
        .oneshot(req("GET", "/api/v1/queues", Some(&admin), Value::Null))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let q = json_of(resp).await?;
    assert_eq!(q["eval_queue"]["count"], 1);
    assert_eq!(q["build_queue"]["queued"], 1);
    assert_eq!(q["build_queue"]["building"], 1);
    assert_eq!(q["publish_queue"]["failed"], 1);
    let b_alpha = q["builders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "worker-alpha")
        .unwrap();
    assert_eq!(b_alpha["max_jobs"], 4);
    assert_eq!(b_alpha["active_jobs"], 1);
    assert_eq!(b_alpha["free_slots"], 3);
    assert_eq!(b_alpha["reachable"], true);

    // 2. Analytics overview + repo scope.
    let resp = app
        .clone()
        .oneshot(req(
            "GET",
            "/api/v1/analytics/repos/acme/app?days=30",
            Some(&reader),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let an = json_of(resp).await?;
    assert_eq!(an["totals"]["jobs_reused"], 1);
    assert_eq!(an["cache_hit_rates"]["cached_jobs"], 1);
    assert_eq!(an["duration_ms"]["count"], 3);
    assert_eq!(an["duration_ms"]["p50_ms"], 200);
    assert_eq!(an["duration_ms"]["p95_ms"], 800);
    assert_eq!(an["flaky_jobs"].as_array().unwrap().len(), 1);
    assert_eq!(an["flaky_jobs"][0]["attr"], "flaky-test");
    assert_eq!(an["flaky_jobs"][0]["same_commit_flips"], 1);

    let resp = app
        .clone()
        .oneshot(req(
            "GET",
            "/api/v1/analytics/overview?days=30",
            Some(&admin),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        !json_of(resp).await?["daily_trends"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // 3. Prometheus /metrics extended gauges & counters.
    let resp = app
        .clone()
        .oneshot(req("GET", "/metrics", Some(&admin), Value::Null))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let metrics_text = String::from_utf8(to_bytes(resp.into_body(), 1024 * 1024).await?.to_vec())?;
    for expected in [
        "cast_jobs_cached_total",
        "cast_jobs_reused_total 1",
        "cast_job_duration_seconds{quantile=\"0.5\"}",
        "cast_queue_depth{stage=\"eval\"} 1",
        "cast_queue_depth{stage=\"build\"} 2",
        "cast_builder_reachable{builder=\"worker-alpha\"} 1",
        "cast_builder_active_jobs{builder=\"worker-alpha\"} 1",
    ] {
        assert!(
            metrics_text.contains(expected),
            "missing {expected} in:\n{metrics_text}"
        );
    }

    // 4. Remote HTTP Token CRUD (non-admin denied; admin create -> whoami -> list -> revoke -> rejected).
    let resp = app
        .clone()
        .oneshot(req("GET", "/api/v1/tokens", Some(&reader), Value::Null))
        .await?;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let resp = app
        .clone()
        .oneshot(req(
            "POST",
            "/api/v1/tokens",
            Some(&admin),
            json!({
                "subject": "ci-bot",
                "name": "ci-bot-key",
                "validity_secs": 3600,
                "read": ["acme/*"]
            }),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let minted = json_of(resp).await?;
    let minted_jwt = minted["token"].as_str().unwrap().to_owned();
    let minted_jti = minted["jti"].as_str().unwrap().to_owned();

    let resp = app
        .clone()
        .oneshot(req(
            "GET",
            "/api/v1/auth/whoami",
            Some(&minted_jwt),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(json_of(resp).await?["sub"], "ci-bot");

    let resp = app
        .clone()
        .oneshot(req("GET", "/api/v1/tokens", Some(&admin), Value::Null))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let listed_tokens = json_of(resp).await?;
    assert!(
        listed_tokens["tokens"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["jti"] == minted_jti && t["revoked"] == false)
    );

    let resp = app
        .clone()
        .oneshot(req(
            "DELETE",
            &format!("/api/v1/tokens/{minted_jti}"),
            Some(&admin),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = app
        .clone()
        .oneshot(req(
            "GET",
            "/api/v1/auth/whoami",
            Some(&minted_jwt),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // 5. Remote HTTP GC dry-run + execute.
    let resp = app
        .clone()
        .oneshot(req(
            "POST",
            "/api/v1/gc",
            Some(&admin),
            json!({"dry_run": true}),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let gc_dry = json_of(resp).await?;
    assert_eq!(gc_dry["dry_run"], true);

    let resp = app
        .clone()
        .oneshot(req(
            "POST",
            "/api/v1/gc",
            Some(&admin),
            json!({"dry_run": false}),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(json_of(resp).await?["dry_run"], false);

    // 6. SSRF guard rejects private/loopback/metadata URLs by default.
    assert!(webhooks::validate_url("http://127.0.0.1:8080/hook", false).is_err());
    assert!(webhooks::validate_url("http://169.254.169.254/latest/meta-data/", false).is_err());
    assert!(webhooks::validate_url("http://10.0.0.1/hook", false).is_err());
    assert!(webhooks::validate_url("http://localhost/hook", false).is_err());
    assert!(webhooks::validate_url("https://hooks.example.com/cast", false).is_ok());

    // 7. Outbound webhooks: signed HMAC-SHA256 delivery, formatters, delivery log, replay, & builder.unreachable.
    #[derive(Clone)]
    struct ReceivedHook {
        event: String,
        signature: Option<String>,
        body: Vec<u8>,
    }
    let received: Arc<Mutex<Vec<ReceivedHook>>> = Arc::default();
    let recv_clone = received.clone();
    let hook_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let hook_url = format!("http://{}/hook", hook_listener.local_addr()?);
    let hook_app = Router::new().route(
        "/hook",
        post(move |headers: HeaderMap, body: Bytes| {
            let store = recv_clone.clone();
            async move {
                let event = headers
                    .get("x-cast-event")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                let signature = headers
                    .get("x-cast-signature-256")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                store.lock().unwrap().push(ReceivedHook {
                    event,
                    signature,
                    body: body.to_vec(),
                });
                (StatusCode::OK, "ok")
            }
        }),
    );
    let hook_server = tokio::spawn(async move {
        axum::serve(hook_listener, hook_app).await.unwrap();
    });

    // Create global webhook subscribed to builder.unreachable + slack formatter.
    let secret_str = "super-secret-hmac-key";
    let resp = app
        .clone()
        .oneshot(req(
            "POST",
            "/api/v1/webhooks",
            Some(&admin),
            json!({
                "url": hook_url,
                "format": "slack",
                "events": ["builder.unreachable", "run.failed"],
                "secret": secret_str
            }),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let created_hook = json_of(resp).await?;
    let hook_id = created_hook["id"].as_str().unwrap().to_owned();
    assert_eq!(created_hook["has_secret"], true);
    assert!(created_hook.get("secret").is_none());

    // Verify matrix & discord formatters directly.
    let matrix_payload =
        webhooks::format_payload("matrix", "run.failed", &json!({"repo": "acme/app"}));
    assert_eq!(matrix_payload["msgtype"], "m.notice");
    let discord_payload =
        webhooks::format_payload("discord", "run.failed", &json!({"repo": "acme/app"}));
    assert!(discord_payload["embeds"].as_array().unwrap().len() == 1);

    // Trigger periodic builder health check -> worker-alpha flips healthy -> unreachable and fires webhook!
    let pass_results = builders::health_check_pass(&state).await?;
    assert!(!pass_results.is_empty());
    let updated_alpha = builder::Entity::find_by_id("b-1")
        .one(&state.db)
        .await?
        .unwrap();
    assert!(updated_alpha.last_error.is_some());

    {
        let log_guard = received.lock().unwrap();
        assert_eq!(log_guard.len(), 1);
        let item = &log_guard[0];
        assert_eq!(item.event, "builder.unreachable");
        let expected_sig = webhooks::sign_payload(secret_str, &item.body);
        assert_eq!(item.signature.as_deref(), Some(expected_sig.as_str()));
        let parsed: Value = serde_json::from_slice(&item.body)?;
        assert!(parsed["text"].as_str().unwrap().contains("worker-alpha"));
        assert!(parsed["blocks"].is_array());
    }

    // Delivery log lists the delivery; replay sends it again.
    let resp = app
        .clone()
        .oneshot(req(
            "GET",
            &format!("/api/v1/webhooks/{hook_id}/deliveries"),
            Some(&admin),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let delivs = json_of(resp).await?;
    assert_eq!(delivs["total"], 1);
    let delivery_id = delivs["items"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(delivs["items"][0]["succeeded"], true);

    let resp = app
        .clone()
        .oneshot(req(
            "POST",
            &format!("/api/v1/webhooks/{hook_id}/deliveries/{delivery_id}/replay"),
            Some(&admin),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(json_of(resp).await?["succeeded"], true);
    assert_eq!(received.lock().unwrap().len(), 2);

    // Test endpoint sends synchronous test delivery.
    let resp = app
        .clone()
        .oneshot(req(
            "POST",
            &format!("/api/v1/webhooks/{hook_id}/test"),
            Some(&admin),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(json_of(resp).await?["event"], "webhook.test");

    // PATCH + DELETE webhook.
    let resp = app
        .clone()
        .oneshot(req(
            "PATCH",
            &format!("/api/v1/webhooks/{hook_id}"),
            Some(&admin),
            json!({"enabled": false, "format": "generic"}),
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(json_of(resp).await?["enabled"], false);

    let resp = app
        .clone()
        .oneshot(req(
            "DELETE",
            &format!("/api/v1/webhooks/{hook_id}"),
            Some(&admin),
            Value::Null,
        ))
        .await?;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // OpenAPI schema includes all Phase 4 routes.
    let resp = app
        .clone()
        .oneshot(req("GET", "/api/v1/schema", None, Value::Null))
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let schema = json_of(resp).await?;
    for path in [
        "/api/v1/jobs/{id}/provenance",
        "/api/v1/runs/{id}/provenance",
        "/api/v1/provenance/verify",
        "/api/v1/queues",
        "/api/v1/analytics/overview",
        "/api/v1/analytics/repos/{repo}",
        "/api/v1/tokens",
        "/api/v1/tokens/{jti}",
        "/api/v1/gc",
        "/api/v1/webhooks",
        "/api/v1/webhooks/{id}",
        "/api/v1/webhooks/{id}/deliveries",
        "/api/v1/webhooks/{id}/deliveries/{delivery_id}/replay",
        "/api/v1/webhooks/{id}/test",
    ] {
        assert!(
            schema["paths"].get(path).is_some(),
            "missing {path} in OpenAPI schema"
        );
    }

    hook_server.abort();
    Ok(())
}

#[tokio::test]
async fn phase5_cli_help_and_live_subcommands_parity() -> Result<()> {
    let bin = env!("CARGO_BIN_EXE_cast");

    // 1. Help smoke checks across all 9 top-level command groups.
    for args in [
        vec!["--help"],
        vec!["serve", "--help"],
        vec!["admin", "--help"],
        vec!["auth", "--help"],
        vec!["repo", "--help"],
        vec!["run", "--help"],
        vec!["builder", "--help"],
        vec!["publish", "--help"],
        vec!["config", "--help"],
        vec!["system", "--help"],
    ] {
        let out = Command::new(bin)
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await?;
        assert!(
            out.status.success(),
            "cast {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 2. Live CLI parity tests against a real HTTP server (with secrets key configured for config cred/secret).
    let (root, mut state, _) = setup_app(false, true).await?;
    let sec_key_path = root.path().join("secrets.key");
    std::fs::write(&sec_key_path, hex::encode([9u8; 32]))?;
    Arc::make_mut(&mut state.config).secrets.key_file = Some(sec_key_path);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = format!("http://{}", listener.local_addr()?);
    let app = api::router(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let admin_tok = issue_token(&state, "*/*", admin_perms()).await?;
    let cfg_path = root.path().join("client.toml");
    let xdg_cfg = root.path().join("xdg-config");
    let xdg_state = root.path().join("xdg-state");
    let xdg_rt = root.path().join("xdg-runtime");

    let run_cli = |args: &[&str]| {
        let cfg_path = cfg_path.clone();
        let xdg_cfg = xdg_cfg.clone();
        let xdg_state = xdg_state.clone();
        let xdg_rt = xdg_rt.clone();
        let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        async move {
            let out = Command::new(bin)
                .args(&args)
                .env("CAST_CONFIG", &cfg_path)
                .env("XDG_CONFIG_HOME", &xdg_cfg)
                .env("XDG_STATE_HOME", &xdg_state)
                .env("XDG_RUNTIME_DIR", &xdg_rt)
                .stdin(Stdio::null())
                .output()
                .await?;
            anyhow::ensure!(
                out.status.success(),
                "cast {args:?} exited {:?}: {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr)
            );
            Ok::<Vec<u8>, anyhow::Error>(out.stdout)
        }
    };

    run_cli(&["auth", "login", "local", &addr, &admin_tok]).await?;
    assert!(!xdg_cfg.exists(), "must never write under XDG_CONFIG_HOME");
    assert!(!std::fs::read_to_string(&cfg_path)?.contains(&admin_tok));

    // system schema
    let schema: Value = serde_json::from_slice(&run_cli(&["system", "schema"]).await?)?;
    assert_eq!(schema["openapi"], "3.1.0");
    assert!(schema["paths"].get("/api/v1/tokens/{jti}/rotate").is_some());
    assert!(
        schema["paths"]
            .get("/api/v1/publications/{id}/override")
            .is_some()
    );

    // repo add + show + edit + refs + flake-inputs + outputs + schedule ls (--all and per-repo) + caches clear
    run_cli(&["repo", "add", "https://git.example/acme/demo.git"]).await?;
    let shown: Value =
        serde_json::from_slice(&run_cli(&["--json", "repo", "show", "acme/demo"]).await?)?;
    assert_eq!(shown["name"], "demo");
    let edited: Value = serde_json::from_slice(
        &run_cli(&[
            "--json",
            "repo",
            "edit",
            "acme/demo",
            "--private",
            "true",
            "--description",
            "CLI updated",
            "--priority",
            "5",
            "--poll-interval",
            "120s",
        ])
        .await?,
    )?;
    assert_eq!(edited["private"], true);
    assert_eq!(edited["description"], "CLI updated");
    assert_eq!(edited["default_priority"], 5);
    assert_eq!(edited["poll_interval"], 120);

    let refs: Value =
        serde_json::from_slice(&run_cli(&["--json", "repo", "refs", "acme/demo"]).await?)?;
    assert!(refs["items"].is_array());
    let fi: Value =
        serde_json::from_slice(&run_cli(&["--json", "repo", "flake-inputs", "acme/demo"]).await?)?;
    assert!(fi.get("inputs").is_some());
    let outs: Value =
        serde_json::from_slice(&run_cli(&["--json", "repo", "outputs", "acme/demo"]).await?)?;
    assert!(outs["items"].is_array());
    let scheds: Value = serde_json::from_slice(
        &run_cli(&["--json", "repo", "schedule", "ls", "acme/demo"]).await?,
    )?;
    assert!(scheds["items"].is_array());
    let all_scheds: Value =
        serde_json::from_slice(&run_cli(&["--json", "repo", "schedule", "ls", "--all"]).await?)?;
    assert!(all_scheds["items"].is_array());
    run_cli(&["repo", "caches", "acme/demo", "packages"]).await?;
    let cleared: Value = serde_json::from_slice(
        &run_cli(&["--json", "repo", "caches", "acme/demo", "clear"]).await?,
    )?;
    assert_eq!(cleared["default"], true);

    // builder add + show + edit + drain + undrain + policy (GET & PUT) + builder system rm
    run_cli(&[
        "builder",
        "add",
        "cli-worker",
        "--address",
        "127.0.0.1:2222",
        "--systems",
        "x86_64-linux",
    ])
    .await?;
    let b_show: Value =
        serde_json::from_slice(&run_cli(&["--json", "builder", "show", "cli-worker"]).await?)?;
    assert_eq!(b_show["name"], "cli-worker");
    let b_edit: Value = serde_json::from_slice(
        &run_cli(&["--json", "builder", "edit", "cli-worker", "--jobs", "8"]).await?,
    )?;
    assert_eq!(b_edit["jobs"], 8);
    let b_drain: Value =
        serde_json::from_slice(&run_cli(&["--json", "builder", "drain", "cli-worker"]).await?)?;
    assert_eq!(b_drain["draining"], true);
    let b_undrain: Value =
        serde_json::from_slice(&run_cli(&["--json", "builder", "undrain", "cli-worker"]).await?)?;
    assert_eq!(b_undrain["draining"], false);
    let pol_get: Value =
        serde_json::from_slice(&run_cli(&["--json", "builder", "policy", "cli-worker"]).await?)?;
    assert_eq!(pol_get["trusted"], false);
    run_cli(&["builder", "policy", "cli-worker", "--trusted"]).await?;
    let pol_after: Value =
        serde_json::from_slice(&run_cli(&["--json", "builder", "policy", "cli-worker"]).await?)?;
    assert_eq!(pol_after["trusted"], true);
    run_cli(&["builder", "system", "rm", "x86_64-linux"]).await?;

    // system queue, analytics, feed, gc
    let q: Value = serde_json::from_slice(&run_cli(&["--json", "system", "queue"]).await?)?;
    assert!(q["builders"].is_array());
    let an: Value =
        serde_json::from_slice(&run_cli(&["--json", "system", "analytics", "--days", "7"]).await?)?;
    assert_eq!(an["window_days"], 7);
    let fd: Value = serde_json::from_slice(
        &run_cli(&["--json", "system", "feed", "--after", "0", "--limit", "10"]).await?,
    )?;
    assert!(fd["events"].is_array());
    let gc: Value =
        serde_json::from_slice(&run_cli(&["--json", "system", "gc", "--dry-run"]).await?)?;
    assert_eq!(gc["dry_run"], true);

    // publish queue ls + cancel + cancel-failed + rm
    let repo_row = database::find_repo(&state.db, "acme", "demo")
        .await?
        .unwrap();
    let now = database::now();
    for (rid, status) in [("r-1", "succeeded"), ("r-2", "building")] {
        run::ActiveModel {
            id: Set(rid.into()),
            repo_id: Set(repo_row.id.clone()),
            branch: Set("main".into()),
            commit: Set("c".repeat(40)),
            tree_hash: Set(None),
            status: Set(status.into()),
            priority: Set(0),
            created_at: Set(now),
            started_at: Set(Some(now)),
            finished_at: Set((status == "succeeded").then_some(now + 100)),
            eval_log_id: Set(None),
            config: Set(json!({})),
            error: Set(None),
            parent_run_id: Set(None),
            run_number: Set(Some(1)),
            attempt: Set(1),
            pr_number: Set(None),
        }
        .insert(&state.db)
        .await?;
    }
    let log_dir = state.config.state.path.join("logs").join("cli-log-1");
    let mut writer = logstore::Writer::create(&log_dir, 64 * 1024)?;
    writer.append(b"line one alpha\nline two needle\nline three omega\n")?;
    let meta = writer.close()?;
    log::ActiveModel {
        id: Set("cli-log-1".into()),
        path: Set(log_dir.to_string_lossy().into_owned()),
        size: Set(meta.size as i64),
        truncated: Set(meta.truncated),
    }
    .insert(&state.db)
    .await?;
    job::ActiveModel {
        id: Set("j-cli-1".into()),
        run_id: Set("r-2".into()),
        attr: Set("app".into()),
        system: Set("x86_64-linux".into()),
        drv_path: Set(format!("/nix/store/{}-app.drv", "0".repeat(32))),
        outputs: Set(json!({})),
        cache_status: Set("notBuilt".into()),
        status: Set("queued".into()),
        builder: Set(None),
        started_at: Set(None),
        finished_at: Set(None),
        log_id: Set(Some("cli-log-1".into())),
        error: Set(None),
        attempts: Set(0),
    }
    .insert(&state.db)
    .await?;
    for (pid, st) in [
        ("pub-c1", "failed"),
        ("pub-c2", "failed"),
        ("pub-rm", "queued"),
    ] {
        publish_queue::ActiveModel {
            id: Set(pid.into()),
            job_id: Set("j-cli-1".into()),
            target_cache: Set("packages".into()),
            pin_name: Set(None),
            attempts: Set(1),
            last_error: Set((st == "failed").then_some("err".into())),
            next_attempt_at: Set(now),
            status: Set(st.into()),
        }
        .insert(&state.db)
        .await?;
    }
    let pubs: Value =
        serde_json::from_slice(&run_cli(&["--json", "publish", "queue", "ls"]).await?)?;
    assert_eq!(pubs["total"], 3);
    let cancelled_one: Value = serde_json::from_slice(
        &run_cli(&["--json", "publish", "queue", "cancel", "pub-c1"]).await?,
    )?;
    assert_eq!(cancelled_one["status"], "cancelled");
    let cancelled_failed: Value =
        serde_json::from_slice(&run_cli(&["--json", "publish", "queue", "cancel-failed"]).await?)?;
    assert_eq!(cancelled_failed["cancelled"], 1);
    let removed_pub: Value =
        serde_json::from_slice(&run_cli(&["--json", "publish", "queue", "rm", "pub-rm"]).await?)?;
    assert_eq!(removed_pub["status"], "cancelled");

    // publish pin ls + release by name
    let pin_key = "a".repeat(64);
    pin_owner::ActiveModel {
        id: Set(pin_key.clone()),
        repo_id: Set(repo_row.id.clone()),
        endpoint: Set("http://bank.local/".into()),
        name: Set("prod-pin".into()),
        claimed_at: Set(database::now()),
    }
    .insert(&state.db)
    .await?;
    let pins: Value = serde_json::from_slice(&run_cli(&["--json", "publish", "pin", "ls"]).await?)?;
    assert_eq!(pins.as_array().unwrap().len(), 1);
    run_cli(&["publish", "pin", "release", "prod-pin"]).await?;

    // auth token create + ls + show + rotate + revoke via CLI
    let tok: Value = serde_json::from_slice(
        &run_cli(&[
            "--json", "auth", "token", "create", "--sub", "cli-user", "--read", "acme/*",
        ])
        .await?,
    )?;
    let tok_jti = tok["jti"].as_str().unwrap().to_owned();
    let tok_list: Value =
        serde_json::from_slice(&run_cli(&["--json", "auth", "token", "ls"]).await?)?;
    assert!(
        tok_list["tokens"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["jti"] == tok_jti)
    );
    let tok_show: Value =
        serde_json::from_slice(&run_cli(&["--json", "auth", "token", "show", &tok_jti]).await?)?;
    assert_eq!(tok_show["jti"], tok_jti);
    assert_eq!(tok_show["subject"], "cli-user");
    let rotated: Value = serde_json::from_slice(
        &run_cli(&["--json", "auth", "token", "rotate", &tok_jti, "--ttl", "1h"]).await?,
    )?;
    assert_eq!(rotated["replaced_jti"], tok_jti);
    let rotated_jti = rotated["jti"].as_str().unwrap().to_owned();
    assert_ne!(rotated_jti, tok_jti);
    let old_after: Value =
        serde_json::from_slice(&run_cli(&["--json", "auth", "token", "show", &tok_jti]).await?)?;
    assert_eq!(old_after["revoked"], true);
    run_cli(&["auth", "token", "revoke", &rotated_jti]).await?;

    // config cred set + ls + show + rm
    let cred_set: Value = serde_json::from_slice(
        &run_cli(&[
            "--json",
            "config",
            "cred",
            "set",
            "bank-token",
            "--value",
            "super-secret-bank-tok",
        ])
        .await?,
    )?;
    assert_eq!(cred_set["name"], "bank-token");
    assert_eq!(cred_set["configured"], true);
    let cred_ls: Value =
        serde_json::from_slice(&run_cli(&["--json", "config", "cred", "ls"]).await?)?;
    assert_eq!(cred_ls.as_array().unwrap().len(), 1);
    let cred_show: Value = serde_json::from_slice(
        &run_cli(&["--json", "config", "cred", "show", "bank-token"]).await?,
    )?;
    assert_eq!(cred_show["configured"], true);
    run_cli(&["config", "cred", "rm", "bank-token"]).await?;

    // config secret set (via stdin) + ls + edit + rotate-key + rm
    let mut set_sec = Command::new(bin)
        .args([
            "--json",
            "config",
            "secret",
            "set",
            "DEPLOY_KEY",
            "--ref",
            "main",
            "--description",
            "initial",
        ])
        .env("CAST_CONFIG", &cfg_path)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .env("XDG_STATE_HOME", &xdg_state)
        .env("XDG_RUNTIME_DIR", &xdg_rt)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    {
        use tokio::io::AsyncWriteExt;
        set_sec
            .stdin
            .take()
            .unwrap()
            .write_all(b"secret-val-123\n")
            .await?;
    }
    let set_sec_out = set_sec.wait_with_output().await?;
    assert!(
        set_sec_out.status.success(),
        "{}",
        String::from_utf8_lossy(&set_sec_out.stderr)
    );
    let sec_edit: Value = serde_json::from_slice(
        &run_cli(&[
            "--json",
            "config",
            "secret",
            "edit",
            "DEPLOY_KEY",
            "--env",
            "prod",
            "--description",
            "updated",
        ])
        .await?,
    )?;
    assert_eq!(sec_edit["environment"], "prod");
    assert_eq!(sec_edit["description"], "updated");
    let sec_rot: Value =
        serde_json::from_slice(&run_cli(&["--json", "config", "secret", "rotate-key"]).await?)?;
    assert!(sec_rot.get("rotated").is_some());
    run_cli(&["config", "secret", "rm", "DEPLOY_KEY"]).await?;

    // config webhook add + ls + show + edit + rm via CLI
    let wh: Value = serde_json::from_slice(
        &run_cli(&[
            "--json",
            "config",
            "webhook",
            "add",
            "https://hooks.example.com/cast",
            "--payload-format",
            "discord",
            "--event",
            "run.failed",
        ])
        .await?,
    )?;
    let wh_id = wh["id"].as_str().unwrap().to_owned();
    let wh_list: Value =
        serde_json::from_slice(&run_cli(&["--json", "config", "webhook", "ls"]).await?)?;
    assert_eq!(wh_list["total"], 1);
    let wh_show: Value =
        serde_json::from_slice(&run_cli(&["--json", "config", "webhook", "show", &wh_id]).await?)?;
    assert_eq!(wh_show["id"], wh_id);
    let wh_edit: Value = serde_json::from_slice(
        &run_cli(&[
            "--json",
            "config",
            "webhook",
            "edit",
            &wh_id,
            "--enabled",
            "false",
        ])
        .await?,
    )?;
    assert_eq!(wh_edit["enabled"], false);
    run_cli(&["config", "webhook", "rm", &wh_id]).await?;

    // run compare, priority, flake-inputs, provenance show, job show/provenance/log/cancel, cancel-all, rm
    let cmp: Value =
        serde_json::from_slice(&run_cli(&["--json", "run", "compare", "r-1", "r-2"]).await?)?;
    assert!(cmp.get("summary").is_some());
    let prio: Value =
        serde_json::from_slice(&run_cli(&["--json", "run", "priority", "r-2", "10"]).await?)?;
    assert_eq!(prio["priority"], 10);
    let rfi: Value =
        serde_json::from_slice(&run_cli(&["--json", "run", "flake-inputs", "r-1"]).await?)?;
    assert_eq!(rfi["run_id"], "r-1");
    let jshow: Value =
        serde_json::from_slice(&run_cli(&["--json", "run", "job", "show", "j-cli-1"]).await?)?;
    assert_eq!(jshow["id"], "j-cli-1");
    let jprov: Value = serde_json::from_slice(
        &run_cli(&["--json", "run", "job", "provenance", "j-cli-1"]).await?,
    )?;
    assert_eq!(jprov["count"], 0);
    let rprov: Value =
        serde_json::from_slice(&run_cli(&["--json", "run", "provenance", "show", "r-1"]).await?)?;
    assert_eq!(rprov["count"], 0);

    // run job log --tail / --grep / --download
    let tail_out =
        String::from_utf8(run_cli(&["run", "job", "log", "j-cli-1", "--tail", "1"]).await?)?;
    assert_eq!(tail_out.trim(), "line three omega");
    let grep_json: Value = serde_json::from_slice(
        &run_cli(&["run", "job", "log", "j-cli-1", "--grep", "needle"]).await?,
    )?;
    assert_eq!(grep_json["total_matches"], 1);
    let dl_path = root.path().join("downloaded.log");
    run_cli(&[
        "run",
        "job",
        "log",
        "j-cli-1",
        "--download",
        dl_path.to_str().unwrap(),
    ])
    .await?;
    assert!(std::fs::read_to_string(&dl_path)?.contains("line two needle"));

    let jcancel: Value =
        serde_json::from_slice(&run_cli(&["--json", "run", "job", "cancel", "j-cli-1"]).await?)?;
    assert_eq!(jcancel["cancel_requested"], true);
    let call: Value = serde_json::from_slice(
        &run_cli(&["--json", "run", "cancel-all", "--repo", "acme/demo"]).await?,
    )?;
    assert!(call["cancelled"].as_u64().is_some());
    run_cli(&["run", "rm", "r-1"]).await?;

    server.abort();
    Ok(())
}
