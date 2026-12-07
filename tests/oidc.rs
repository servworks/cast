use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use anyhow::Result;
use axum::{
    Form, Json, Router,
    body::{Body, to_bytes},
    extract::{Query, State},
    http::{HeaderMap, Request, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use muros::server::{
    AppState,
    api::router,
    config::{Config, Oidc},
    database::{
        self,
        entities::{oidc_login, web_session},
    },
};
use p256::{elliptic_curve::sec1::ToEncodedPoint, pkcs8::EncodePrivateKey};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, Set, sea_query::Expr,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

#[derive(Clone, Default)]
struct Behavior {
    claims: HashMap<String, Value>,
    discovery: &'static str,
    token: &'static str,
    post_auth: bool,
    key: u8,
}

#[derive(Clone)]
struct Provider {
    issuer: String,
    behavior: Arc<Mutex<Behavior>>,
    codes: Arc<Mutex<HashMap<String, (String, String)>>>,
    token_hits: Arc<AtomicUsize>,
    redirect_hits: Arc<AtomicUsize>,
    discovery_hits: Arc<AtomicUsize>,
    release: Arc<tokio::sync::Notify>,
}

fn key(seed: u8) -> (EncodingKey, Value) {
    let secret = p256::SecretKey::from_slice(&[seed + 1; 32]).unwrap();
    let public = secret.public_key().to_encoded_point(false);
    let der = secret.to_pkcs8_der().unwrap();
    (
        EncodingKey::from_ec_der(der.as_bytes()),
        json!({"kty":"EC", "crv":"P-256", "alg":"ES256", "use":"sig",
        "kid":format!("key-{seed}"), "x":URL_SAFE_NO_PAD.encode(public.x().unwrap()), "y":URL_SAFE_NO_PAD.encode(public.y().unwrap())}),
    )
}

async fn discovery(State(provider): State<Provider>) -> Response {
    provider.discovery_hits.fetch_add(1, Ordering::SeqCst);
    let behavior = provider.behavior.lock().unwrap().clone();
    if behavior.discovery == "stall" {
        provider.release.notified().await;
    }
    if behavior.discovery == "redirect" {
        return Redirect::to("/redirected").into_response();
    }
    let issuer = if behavior.discovery == "issuer" {
        "https://wrong.example"
    } else {
        &provider.issuer
    };
    let token = if behavior.discovery == "insecure" {
        "http://192.0.2.1/token".into()
    } else {
        format!("{}/token", provider.issuer)
    };
    let mut body = json!({"issuer":issuer, "authorization_endpoint":format!("{}/authorize",provider.issuer),
        "token_endpoint":token, "jwks_uri":format!("{}/jwks",provider.issuer), "response_types_supported":["code"],
        "subject_types_supported":["public"], "id_token_signing_alg_values_supported":["ES256"],
        "token_endpoint_auth_methods_supported":[if behavior.post_auth { "client_secret_post" } else { "client_secret_basic" }]});
    if behavior.discovery == "large" {
        body["padding"] = "x".repeat(1024 * 1024).into();
    }
    Json(body).into_response()
}

async fn jwks(State(provider): State<Provider>) -> Response {
    let behavior = provider.behavior.lock().unwrap();
    if behavior.discovery == "jwks_redirect" {
        return Redirect::to("/redirected").into_response();
    }
    Json(json!({"keys":[key(behavior.key).1]})).into_response()
}

async fn redirected(State(provider): State<Provider>) -> StatusCode {
    provider.redirect_hits.fetch_add(1, Ordering::SeqCst);
    StatusCode::INTERNAL_SERVER_ERROR
}

async fn authorize(
    State(provider): State<Provider>,
    Query(input): Query<HashMap<String, String>>,
) -> Redirect {
    assert_eq!(input["client_id"], "muros");
    assert_eq!(input["response_type"], "code");
    assert_eq!(input["redirect_uri"], "http://localhost:8090/auth/callback");
    assert_eq!(input["code_challenge_method"], "S256");
    assert!(input["scope"].split(' ').any(|scope| scope == "openid"));
    let code = uuid::Uuid::new_v4().to_string();
    provider.codes.lock().unwrap().insert(
        code.clone(),
        (input["nonce"].clone(), input["code_challenge"].clone()),
    );
    let mut redirect = url::Url::parse(&input["redirect_uri"]).unwrap();
    redirect
        .query_pairs_mut()
        .append_pair("code", &code)
        .append_pair("state", &input["state"])
        .append_pair("iss", &provider.issuer);
    Redirect::to(redirect.as_str())
}

fn half_hash(value: &str) -> String {
    URL_SAFE_NO_PAD.encode(&Sha256::digest(value.as_bytes())[..16])
}

async fn token(
    State(provider): State<Provider>,
    headers: HeaderMap,
    Form(input): Form<HashMap<String, String>>,
) -> Response {
    provider.token_hits.fetch_add(1, Ordering::SeqCst);
    let behavior = provider.behavior.lock().unwrap();
    if behavior.token == "redirect" {
        return Redirect::to("/redirected").into_response();
    }
    if behavior.post_auth {
        assert_eq!(input["client_id"], "muros");
        assert_eq!(input["client_secret"], "test-client-secret");
    } else {
        assert_eq!(
            headers["authorization"],
            format!("Basic {}", STANDARD.encode("muros:test-client-secret"))
        );
    }
    assert_eq!(input["grant_type"], "authorization_code");
    assert_eq!(input["redirect_uri"], "http://localhost:8090/auth/callback");
    let code = &input["code"];
    let (nonce, challenge) = provider.codes.lock().unwrap().remove(code).unwrap();
    assert_eq!(
        URL_SAFE_NO_PAD.encode(Sha256::digest(input["code_verifier"].as_bytes())),
        challenge
    );
    let now = database::now() / 1000;
    let mut claims = json!({"iss":provider.issuer, "aud":"muros", "sub":"stable-user-id", "iat":now, "exp":now+600,
        "nonce":nonce, "preferred_username":"Alice", "build_role":["users","admin"],
        "at_hash":half_hash("test-access-token"), "c_hash":half_hash(code)});
    for (name, value) in &behavior.claims {
        claims[name] = value.clone();
    }
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some(format!("key-{}", behavior.key));
    let secret = key(if behavior.token == "signature" {
        behavior.key + 1
    } else {
        behavior.key
    })
    .0;
    let id_token = if behavior.token == "unsigned" {
        format!(
            "{}.{}.",
            URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        )
    } else {
        jsonwebtoken::encode(&header, &claims, &secret).unwrap()
    };
    let mut response = json!({"access_token":"test-access-token", "token_type":"Bearer", "expires_in":600, "id_token":id_token});
    if behavior.token == "missing" {
        response.as_object_mut().unwrap().remove("id_token");
    }
    if behavior.token == "large" {
        response["padding"] = "x".repeat(1024 * 1024).into();
    }
    Json(response).into_response()
}

struct Fixture {
    _root: tempfile::TempDir,
    state: AppState,
    provider: Provider,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn fixture() -> Result<Fixture> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let provider = Provider {
        issuer: format!("http://{}", listener.local_addr()?),
        behavior: Default::default(),
        codes: Default::default(),
        token_hits: Default::default(),
        redirect_hits: Default::default(),
        discovery_hits: Default::default(),
        release: Default::default(),
    };
    let routes = Router::new()
        .route("/.well-known/openid-configuration", get(discovery))
        .route("/jwks", get(jwks))
        .route("/authorize", get(authorize))
        .route("/token", post(token))
        .route("/redirected", get(redirected))
        .with_state(provider.clone());
    let task = tokio::spawn(async move {
        axum::serve(listener, routes).await.unwrap();
    });
    let root = tempfile::tempdir()?;
    let path = root.path().join("client-secret");
    std::fs::write(&path, "test-client-secret\n")?;
    let mut config = Config::default();
    config.state.path = root.path().into();
    config.build.gc_roots = root.path().join("roots");
    config.database.url = format!(
        "sqlite://{}?mode=rwc",
        root.path().join("oidc.db").display()
    );
    if let Ok(base) = std::env::var("MUROS_TEST_OIDC_POSTGRES") {
        use sea_orm::{ConnectionTrait, Database, Statement};
        let db = Database::connect(&base).await?;
        let schema = format!("oidc_test_{}", uuid::Uuid::new_v4().simple());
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
    config.auth.oidc = Some(Oidc {
        issuer: provider.issuer.clone(),
        client_id: "muros".into(),
        client_secret_file: path,
        admin_claim: "build_role".into(),
        admin_value: "admin".into(),
        trusted_proxies: Vec::new(),
    });
    let state = AppState::new(config).await?;
    Ok(Fixture {
        _root: root,
        state,
        provider,
        task,
    })
}

fn request(method: &str, path: &str, cookie: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost:8090")
        .header("cookie", cookie)
        .body(Body::from(body.to_owned()))
        .unwrap()
}

fn cookie(response: &Response, name: &str) -> String {
    response
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with(&format!("{name}=")))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .into()
}

struct Login {
    cookie: String,
    location: String,
    state: String,
}

async fn login(state: &AppState, cookies: &str) -> Result<Login> {
    let response = router(state.clone())
        .oneshot(request(
            "GET",
            "/auth/login?rd=https://evil.example",
            cookies,
            "",
        ))
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(response.headers()["referrer-policy"], "no-referrer");
    let cookie = cookie(&response, "muros_login");
    let location = response.headers()["location"].to_str()?.to_owned();
    let url = url::Url::parse(&location)?;
    let state = url
        .query_pairs()
        .find(|(key, _)| key == "state")
        .unwrap()
        .1
        .into_owned();
    Ok(Login {
        cookie,
        location,
        state,
    })
}

async fn authorize_login(login: &Login) -> Result<String> {
    let response = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?
        .get(&login.location)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let url = url::Url::parse(response.headers()["location"].to_str()?)?;
    Ok(format!("{}?{}", url.path(), url.query().unwrap()))
}

async fn callback(state: &AppState, flow: &Login, path: &str) -> Result<Response> {
    Ok(router(state.clone())
        .oneshot(request("GET", path, &flow.cookie, ""))
        .await?)
}

async fn me(state: &AppState, cookie: &str) -> Result<Value> {
    let response = router(state.clone())
        .oneshot(request("GET", "/auth/me", cookie, ""))
        .await?;
    Ok(serde_json::from_slice(
        &to_bytes(response.into_body(), 65536).await?,
    )?)
}

#[tokio::test]
async fn oidc_pkce_es256_roles_sessions_restart_and_logout() -> Result<()> {
    for post_auth in [false, true] {
        let mut fixture = fixture().await?;
        fixture.provider.behavior.lock().unwrap().post_auth = post_auth;
        if !post_auth {
            fixture
                .provider
                .behavior
                .lock()
                .unwrap()
                .claims
                .insert("exp".into(), json!(database::now() / 1000 + 86400));
        }
        let flow = login(&fixture.state, "").await?;
        let pending = oidc_login::Entity::find()
            .one(&fixture.state.db)
            .await?
            .unwrap();
        assert_eq!(
            pending.id,
            format!("{:x}", Sha256::digest(flow.state.as_bytes()))
        );
        assert_ne!(pending.browser_hash, flow.cookie.split_once('=').unwrap().1);
        let path = authorize_login(&flow).await?;
        let config = (*fixture.state.config).clone();
        fixture.state.db.clone().close().await?;
        fixture.state = AppState::new(config).await?;
        let response = callback(&fixture.state, &flow, &path).await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()["location"], "/");
        assert!(
            response
                .headers()
                .get_all("set-cookie")
                .iter()
                .any(|value| value.to_str().unwrap().contains("muros_login=;"))
        );
        let session = cookie(&response, "muros_session");
        let identity = me(&fixture.state, &session).await?;
        assert_eq!(identity["subject"], "stable-user-id");
        assert_eq!(identity["name"], "Alice");
        assert_eq!(identity["admin"], true);
        let sessions = web_session::Entity::find().all(&fixture.state.db).await?;
        assert_eq!(sessions.len(), 1);
        assert!(
            sessions[0].expires_at
                <= database::now() + if post_auth { 600_000 } else { 43_200_000 }
        );
        assert!(
            oidc_login::Entity::find()
                .all(&fixture.state.db)
                .await?
                .is_empty()
        );
        assert_eq!(
            callback(&fixture.state, &flow, &path).await?.status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(fixture.provider.token_hits.load(Ordering::SeqCst), 1);
        let config = (*fixture.state.config).clone();
        fixture.state.db.clone().close().await?;
        fixture.state = AppState::new(config).await?;
        assert_eq!(me(&fixture.state, &session).await?, identity);
        let mut req = request(
            "POST",
            "/auth/logout",
            &session,
            &format!("csrf={}", identity["csrf"].as_str().unwrap()),
        );
        req.headers_mut()
            .insert("content-type", "application/x-www-form-urlencoded".parse()?);
        req.headers_mut()
            .insert("origin", "http://localhost:8090".parse()?);
        let response = router(fixture.state.clone()).oneshot(req).await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()["location"], "/");
        assert_eq!(me(&fixture.state, &session).await?["subject"], "");
    }
    Ok(())
}

#[tokio::test]
async fn oidc_login_state_is_browser_bound_single_use_expiring_and_configuration_bound()
-> Result<()> {
    let fixture = fixture().await?;
    let flow = login(&fixture.state, "").await?;
    let other = login(&fixture.state, "").await?;
    let path = authorize_login(&flow).await?;
    for cookies in [
        "",
        &other.cookie,
        &format!("{}; {}", flow.cookie, flow.cookie),
    ] {
        let response = router(fixture.state.clone())
            .oneshot(request("GET", &path, cookies, ""))
            .await?;
        assert!(matches!(
            response.status(),
            StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED
        ));
    }
    let wrong = path.replace(&flow.state, &"x".repeat(43));
    assert_eq!(
        callback(&fixture.state, &flow, &wrong).await?.status(),
        StatusCode::BAD_REQUEST
    );
    let duplicate = format!("{path}&state={}", flow.state);
    assert_eq!(
        callback(&fixture.state, &flow, &duplicate).await?.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(fixture.provider.token_hits.load(Ordering::SeqCst), 0);
    let (one, two) = tokio::join!(
        callback(&fixture.state, &flow, &path),
        callback(&fixture.state, &flow, &path)
    );
    let mut statuses = [one?.status().as_u16(), two?.status().as_u16()];
    statuses.sort();
    assert_eq!(statuses, [303, 400]);
    assert_eq!(fixture.provider.token_hits.load(Ordering::SeqCst), 1);
    let flow = login(&fixture.state, "").await?;
    let path = authorize_login(&flow).await?;
    oidc_login::Entity::update_many()
        .col_expr(
            oidc_login::Column::ExpiresAt,
            Expr::value(database::now() - 1),
        )
        .exec(&fixture.state.db)
        .await?;
    assert_eq!(
        callback(&fixture.state, &flow, &path).await?.status(),
        StatusCode::BAD_REQUEST
    );
    let flow = login(&fixture.state, "").await?;
    let path = authorize_login(&flow).await?;
    let mut changed = fixture.state.clone();
    Arc::make_mut(&mut changed.config)
        .auth
        .oidc
        .as_mut()
        .unwrap()
        .admin_value = "changed".into();
    assert_eq!(
        callback(&changed, &flow, &path).await?.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(fixture.provider.token_hits.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn oidc_rejects_wrong_claims_signatures_unsigned_tokens_and_provider_errors() -> Result<()> {
    for (claim, value) in [
        ("iss", json!("https://wrong.example")),
        ("aud", json!("other")),
        ("azp", json!("other")),
        ("aud", json!(["muros", "other"])),
        ("aud", json!(["muros", "muros"])),
        ("nonce", json!("wrong")),
        ("nonce", Value::Null),
        ("exp", json!(0)),
        ("iat", json!(database::now() / 1000 + 3600)),
        ("nbf", json!(database::now() / 1000 + 3600)),
        ("nbf", json!("invalid")),
        ("at_hash", json!("wrong")),
        ("c_hash", json!("wrong")),
        ("sub", json!("")),
    ] {
        let fixture = fixture().await?;
        fixture
            .provider
            .behavior
            .lock()
            .unwrap()
            .claims
            .insert(claim.into(), value.clone());
        let flow = login(&fixture.state, "").await?;
        let path = authorize_login(&flow).await?;
        let response = callback(&fixture.state, &flow, &path).await?;
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "{claim}={value}"
        );
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert!(
            web_session::Entity::find()
                .all(&fixture.state.db)
                .await?
                .is_empty()
        );
        assert!(
            oidc_login::Entity::find()
                .all(&fixture.state.db)
                .await?
                .is_empty()
        );
    }
    for mode in ["signature", "unsigned", "missing", "redirect", "large"] {
        let fixture = fixture().await?;
        fixture.provider.behavior.lock().unwrap().token = mode;
        let flow = login(&fixture.state, "").await?;
        let path = authorize_login(&flow).await?;
        assert_eq!(
            callback(&fixture.state, &flow, &path).await?.status(),
            StatusCode::BAD_REQUEST,
            "{mode}"
        );
        assert_eq!(fixture.provider.redirect_hits.load(Ordering::SeqCst), 0);
        assert!(
            web_session::Entity::find()
                .all(&fixture.state.db)
                .await?
                .is_empty()
        );
    }
    let fixture = fixture().await?;
    let flow = login(&fixture.state, "").await?;
    let error = format!("/auth/callback?state={}&error=access_denied", flow.state);
    assert_eq!(
        callback(&fixture.state, &flow, &error).await?.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(fixture.provider.token_hits.load(Ordering::SeqCst), 0);
    assert!(
        oidc_login::Entity::find()
            .all(&fixture.state.db)
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn oidc_discovery_fails_closed_and_refetches_rotated_keys() -> Result<()> {
    for mode in ["issuer", "redirect", "jwks_redirect", "large", "insecure"] {
        let fixture = fixture().await?;
        fixture.provider.behavior.lock().unwrap().discovery = mode;
        let response = router(fixture.state.clone())
            .oneshot(request("GET", "/auth/login", "", ""))
            .await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{mode}");
        assert_eq!(fixture.provider.redirect_hits.load(Ordering::SeqCst), 0);
        assert!(
            oidc_login::Entity::find()
                .all(&fixture.state.db)
                .await?
                .is_empty()
        );
    }
    let fixture = fixture().await?;
    let flow = login(&fixture.state, "").await?;
    let path = authorize_login(&flow).await?;
    fixture.provider.behavior.lock().unwrap().key = 1;
    assert_eq!(
        callback(&fixture.state, &flow, &path).await?.status(),
        StatusCode::SEE_OTHER
    );
    Ok(())
}

#[tokio::test]
async fn a_real_login_succeeds_during_a_flood_from_another_address() -> Result<()> {
    let mut fixture = fixture().await?;
    Arc::make_mut(&mut fixture.state.config)
        .auth
        .oidc
        .as_mut()
        .unwrap()
        .trusted_proxies = vec!["127.0.0.1".parse()?];
    let app = router(fixture.state.clone());
    let behind_proxy = |path: &str, cookie: &str, browser: &str| {
        let mut request = request("GET", path, cookie, "");
        request
            .headers_mut()
            .insert("x-forwarded-for", browser.parse().unwrap());
        request.extensions_mut().insert(axum::extract::ConnectInfo(
            "127.0.0.1:4000".parse::<std::net::SocketAddr>().unwrap(),
        ));
        request
    };
    let mut admitted = 0;
    for _ in 0..20_000 {
        let response = app
            .clone()
            .oneshot(behind_proxy("/auth/login", "", "198.51.100.66"))
            .await?;
        match response.status() {
            StatusCode::SEE_OTHER => admitted += 1,
            StatusCode::TOO_MANY_REQUESTS => {}
            other => panic!("unexpected {other}"),
        }
    }
    assert_eq!(
        admitted, 20,
        "the flooding address keeps at most 20 unfinished logins"
    );
    let response = app
        .clone()
        .oneshot(behind_proxy("/auth/login", "", "203.0.113.5"))
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let flow = Login {
        cookie: cookie(&response, "muros_login"),
        location: response.headers()["location"].to_str()?.to_owned(),
        state: String::new(),
    };
    let path = authorize_login(&flow).await?;
    let response = app
        .clone()
        .oneshot(behind_proxy(&path, &flow.cookie, "203.0.113.5"))
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let identity = me(&fixture.state, &cookie(&response, "muros_session")).await?;
    assert_eq!(identity["subject"], "stable-user-id", "{identity}");
    Ok(())
}

#[tokio::test]
async fn oidc_bounds_inflight_logins_and_uses_secure_browser_state_cookies() -> Result<()> {
    let mut fixture = fixture().await?;
    fixture.provider.behavior.lock().unwrap().discovery = "stall";
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let app = router(fixture.state.clone());
        tasks.push(tokio::spawn(async move {
            app.oneshot(request("GET", "/auth/login", "", ""))
                .await
                .unwrap()
        }));
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while fixture.provider.discovery_hits.load(Ordering::SeqCst) != 1 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await?;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let response = router(fixture.state.clone())
        .oneshot(request("GET", "/auth/login", "", ""))
        .await?;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(fixture.provider.discovery_hits.load(Ordering::SeqCst), 1);
    fixture.provider.behavior.lock().unwrap().discovery = "";
    fixture.provider.release.notify_waiters();
    for task in tasks {
        assert_eq!(task.await?.status(), StatusCode::SEE_OTHER);
    }
    assert_eq!(fixture.provider.discovery_hits.load(Ordering::SeqCst), 1);
    Arc::make_mut(&mut fixture.state.config).api_endpoint = "https://localhost:8090/".parse()?;
    let response = router(fixture.state.clone())
        .oneshot(request("GET", "/auth/login", "", ""))
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let cookie = response.headers()["set-cookie"].to_str()?;
    assert!(
        cookie.starts_with("__Host-muros_login=")
            && cookie.contains("Secure")
            && cookie.contains("HttpOnly")
            && cookie.contains("SameSite=Lax")
            && cookie.contains("Path=/")
            && cookie.contains("Max-Age=600")
            && !cookie.contains("Domain=")
    );
    let url = url::Url::parse(response.headers()["location"].to_str()?)?;
    assert_eq!(
        url.query_pairs()
            .find(|(key, _)| key == "redirect_uri")
            .unwrap()
            .1,
        "https://localhost:8090/auth/callback"
    );
    Ok(())
}

#[tokio::test]
async fn oidc_roles_are_exact_and_reauthentication_rotates_the_session() -> Result<()> {
    let fixture = fixture().await?;
    let mut previous = String::new();
    for (index, (role, admin)) in [
        (json!(["admin"]), true),
        (json!("admin"), true),
        (json!("admins"), false),
        (json!(["users"]), false),
        (json!(true), false),
    ]
    .into_iter()
    .enumerate()
    {
        fixture
            .provider
            .behavior
            .lock()
            .unwrap()
            .claims
            .insert("build_role".into(), role);
        let flow = login(&fixture.state, &previous).await?;
        let path = authorize_login(&flow).await?;
        let response = callback(&fixture.state, &flow, &path).await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let session = cookie(&response, "muros_session");
        assert_ne!(session, previous);
        let identity = me(&fixture.state, &session).await?;
        assert_eq!(identity["admin"], admin);
        let input = json!({"url":"https://example.org/team/project.git", "owner":"team", "name":format!("case-{index}")}).to_string();
        let mut req = request("POST", "/api/v1/repos", &session, &input);
        req.headers_mut()
            .insert("content-type", "application/json".parse()?);
        req.headers_mut()
            .insert("origin", "http://localhost:8090".parse()?);
        assert_eq!(
            router(fixture.state.clone()).oneshot(req).await?.status(),
            StatusCode::FORBIDDEN
        );
        let mut req = request("POST", "/api/v1/repos", &session, &input);
        req.headers_mut()
            .insert("content-type", "application/json".parse()?);
        req.headers_mut()
            .insert("origin", "http://localhost:8090".parse()?);
        req.headers_mut()
            .insert("x-csrf-token", identity["csrf"].as_str().unwrap().parse()?);
        assert_eq!(
            router(fixture.state.clone()).oneshot(req).await?.status(),
            if admin {
                StatusCode::CREATED
            } else {
                StatusCode::FORBIDDEN
            }
        );
        assert_eq!(me(&fixture.state, &previous).await?["subject"], "");
        assert_eq!(
            web_session::Entity::find()
                .all(&fixture.state.db)
                .await?
                .len(),
            1
        );
        let mut changed = fixture.state.clone();
        Arc::make_mut(&mut changed.config)
            .auth
            .oidc
            .as_mut()
            .unwrap()
            .admin_claim = "other".into();
        assert_eq!(me(&changed, &session).await?["subject"], "");
        previous = session;
    }
    let mut session = web_session::Entity::find()
        .one(&fixture.state.db)
        .await?
        .unwrap()
        .into_active_model();
    session.expires_at = Set(database::now() - 1);
    session.update(&fixture.state.db).await?;
    assert_eq!(me(&fixture.state, &previous).await?["subject"], "");
    assert!(
        oidc_login::Entity::find()
            .filter(oidc_login::Column::ExpiresAt.gt(database::now()))
            .all(&fixture.state.db)
            .await?
            .is_empty()
    );
    Ok(())
}
