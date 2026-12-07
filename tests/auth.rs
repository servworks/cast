use std::{collections::BTreeMap, net::SocketAddr, sync::Arc, time::Duration};

use anyhow::Result;
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode},
    response::Response,
};
use muros::server::token::{Access, Permissions};
use muros::server::{
    AppState,
    api::router,
    config::{Config, Proxy},
    database::{
        self,
        entities::{token, web_session},
    },
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, Set, sea_query::Expr,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

async fn app(https: bool) -> Result<(tempfile::TempDir, AppState)> {
    let root = tempfile::tempdir()?;
    let secret = root.path().join("token-secret");
    std::fs::write(&secret, [42; 32])?;
    let mut config = Config::default();
    if https {
        config.api_endpoint = "https://localhost:8090/".parse()?;
    }
    config.database.url = format!(
        "sqlite://{}?mode=rwc",
        root.path().join("auth.db").display()
    );
    config.state.path = root.path().into();
    config.build.gc_roots = root.path().join("roots");
    config.token.hs256_secret_file = Some(secret);
    config.auth.proxy = Some(Proxy {
        header: "X-Forwarded-Preferred-Username".into(),
        groups_header: "X-Forwarded-Groups".into(),
        trusted_proxies: vec!["127.0.0.1".parse()?],
        admin_group: "admin".into(),
    });
    let state = AppState::new(config).await?;
    database::add_repo(
        &state.db,
        serde_json::from_value(json!({
            "url":"https://example.org/team/project.git", "owner":"team", "name":"project"
        }))?,
        "test",
    )
    .await?;
    Ok((root, state))
}

fn request(method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Request<Body> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost:8090");
    for (key, value) in headers {
        request = request.header(*key, *value);
    }
    request.body(Body::from(body.to_owned())).unwrap()
}

fn trusted(mut request: Request<Body>) -> Request<Body> {
    request
        .extensions_mut()
        .insert(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()));
    request
}

fn user() -> Vec<(&'static str, &'static str)> {
    vec![
        ("x-forwarded-preferred-username", "alice"),
        ("x-forwarded-groups", "users, admin, builders"),
    ]
}

async fn json_body(response: Response) -> Result<Value> {
    Ok(serde_json::from_slice(
        &to_bytes(response.into_body(), 65536).await?,
    )?)
}

async fn session(router: &Router) -> Result<(String, String)> {
    let response = router
        .clone()
        .oneshot(trusted(request("GET", "/auth/me", &user(), "")))
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let cookie = response.headers()["set-cookie"]
        .to_str()?
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let body = json_body(response).await?;
    assert_eq!(body["subject"], "alice");
    assert_eq!(body["admin"], true);
    Ok((cookie, body["csrf"].as_str().unwrap().to_owned()))
}

fn change(cookie: &str, csrf: &str) -> Request<Body> {
    let mut headers = user();
    headers.extend([
        ("cookie", cookie),
        ("x-csrf-token", csrf),
        ("origin", "http://localhost:8090"),
        ("content-type", "application/json"),
    ]);
    trusted(request(
        "PATCH",
        "/api/v1/repos/team/project",
        &headers,
        r#"{"enabled":false}"#,
    ))
}

#[tokio::test]
async fn identity_uses_only_the_trusted_tcp_peer_and_unambiguous_headers() -> Result<()> {
    let (_root, state) = app(false).await?;
    let router = router(state);
    for peer in [None, Some("192.0.2.42:1234"), Some("127.0.0.2:1234")] {
        let mut headers = user();
        headers.extend([
            ("x-forwarded-for", "127.0.0.1"),
            ("forwarded", "for=127.0.0.1"),
        ]);
        let mut req = request("GET", "/auth/me", &headers, "");
        if let Some(peer) = peer {
            req.extensions_mut()
                .insert(ConnectInfo(peer.parse::<SocketAddr>()?));
        }
        let response = router.clone().oneshot(req).await?;
        assert!(!response.headers().contains_key("set-cookie"));
        let body = json_body(response).await?;
        assert_eq!(body["subject"], "");
        assert_eq!(body["admin"], false);
    }
    for name in ["", " alice", "alice ", "ali\tce"] {
        let headers = [
            ("x-forwarded-preferred-username", name),
            ("x-forwarded-groups", "admin"),
        ];
        let body = json_body(
            router
                .clone()
                .oneshot(trusted(request("GET", "/auth/me", &headers, "")))
                .await?,
        )
        .await?;
        assert_eq!(body["subject"], "");
    }
    let mut duplicate = user();
    duplicate.push(("x-forwarded-preferred-username", "mallory"));
    let body = json_body(
        router
            .clone()
            .oneshot(trusted(request("GET", "/auth/me", &duplicate, "")))
            .await?,
    )
    .await?;
    assert_eq!(body["subject"], "");
    for groups in ["", "not-admin", "admins", "Admin", "admin;users"] {
        let headers = [
            ("x-forwarded-preferred-username", "alice"),
            ("x-forwarded-groups", groups),
        ];
        let body = json_body(
            router
                .clone()
                .oneshot(trusted(request("GET", "/auth/me", &headers, "")))
                .await?,
        )
        .await?;
        assert_eq!(body["admin"], false);
    }
    let mut duplicate = user();
    duplicate.push(("x-forwarded-groups", "admin"));
    let body = json_body(
        router
            .oneshot(trusted(request("GET", "/auth/me", &duplicate, "")))
            .await?,
    )
    .await?;
    assert_eq!(body["admin"], false);
    Ok(())
}

#[tokio::test]
async fn cookies_are_host_only_random_hashed_and_reused_until_expiry() -> Result<()> {
    for https in [false, true] {
        let (_root, state) = app(https).await?;
        let router = router(state.clone());
        let response = router
            .clone()
            .oneshot(trusted(request("GET", "/auth/me", &user(), "")))
            .await?;
        let header = response.headers()["set-cookie"].to_str()?.to_owned();
        assert!(
            header.contains("HttpOnly")
                && header.contains("SameSite=Lax")
                && header.contains("Path=/")
        );
        assert!(header.contains("Max-Age=43200") && !header.contains("Domain="));
        assert_eq!(header.contains("Secure"), https);
        assert_eq!(header.starts_with("__Host-muros="), https);
        let cookie = header.split(';').next().unwrap();
        let raw = cookie.split_once('=').unwrap().1;
        assert_eq!(raw.len(), 43);
        let body = json_body(response).await?;
        let rows = web_session::Entity::find().all(&state.db).await?;
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.id, format!("{:x}", Sha256::digest(raw.as_bytes())));
        assert_ne!(row.id, raw);
        assert_eq!(row.csrf, body["csrf"]);
        assert_ne!(row.csrf, raw);
        assert!(row.expires_at > database::now() + 43_000_000);
        let mut headers = user();
        headers.push(("cookie", cookie));
        let response = router
            .clone()
            .oneshot(trusted(request("GET", "/auth/me", &headers, "")))
            .await?;
        assert!(!response.headers().contains_key("set-cookie"));
        assert_eq!(json_body(response).await?["csrf"], body["csrf"]);
        let (other, _) = session(&router).await?;
        assert_ne!(other, cookie);
        let response = router
            .oneshot(trusted(request(
                "GET",
                "/auth/me",
                &[("cookie", cookie)],
                "",
            )))
            .await?;
        assert_eq!(json_body(response).await?["subject"], "");
    }
    Ok(())
}

#[tokio::test]
async fn browser_mutations_require_csrf_and_same_origin_and_current_roles() -> Result<()> {
    let (_root, state) = app(false).await?;
    let router = router(state.clone());
    let (cookie, csrf) = session(&router).await?;
    for header in ["cookie", "x-csrf-token", "origin"] {
        let mut req = change(&cookie, &csrf);
        req.headers_mut().remove(header);
        assert_eq!(
            router.clone().oneshot(req).await?.status(),
            StatusCode::FORBIDDEN,
            "missing {header}"
        );
    }
    for (header, value) in [
        ("x-csrf-token", "incorrect"),
        ("origin", "null"),
        ("origin", "https://evil.example"),
        ("origin", "http://localhost:8091"),
        ("origin", "http://localhost:8090.evil.example"),
        ("cookie", "muros_session=invalid"),
        ("x-forwarded-groups", "users"),
        ("x-forwarded-preferred-username", "bob"),
    ] {
        let mut req = change(&cookie, &csrf);
        req.headers_mut().insert(header, value.parse()?);
        assert_eq!(
            router.clone().oneshot(req).await?.status(),
            StatusCode::FORBIDDEN,
            "changed {header}"
        );
    }
    for (header, value, expected) in [
        ("origin", "http://localhost:8090", StatusCode::FORBIDDEN),
        ("x-csrf-token", csrf.as_str(), StatusCode::FORBIDDEN),
        ("cookie", cookie.as_str(), StatusCode::UNAUTHORIZED),
    ] {
        let mut req = change(&cookie, &csrf);
        req.headers_mut().append(header, value.parse()?);
        assert_eq!(
            router.clone().oneshot(req).await?.status(),
            expected,
            "duplicate {header}"
        );
    }
    let mut no_identity = change(&cookie, &csrf);
    no_identity
        .headers_mut()
        .remove("x-forwarded-preferred-username");
    assert_eq!(
        router.clone().oneshot(no_identity).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    let mut untrusted = change(&cookie, &csrf);
    untrusted
        .extensions_mut()
        .remove::<ConnectInfo<SocketAddr>>();
    assert_eq!(
        router.clone().oneshot(untrusted).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(
        database::find_repo(&state.db, "team", "project")
            .await?
            .unwrap()
            .enabled
    );
    let mut referer = change(&cookie, &csrf);
    referer.headers_mut().remove("origin");
    referer.headers_mut().insert(
        "referer",
        "http://localhost:8090/repos/team/project".parse()?,
    );
    assert_eq!(
        router.clone().oneshot(referer).await?.status(),
        StatusCode::OK
    );
    let mut bad_origin = change(&cookie, &csrf);
    bad_origin.headers_mut().insert("origin", "null".parse()?);
    bad_origin
        .headers_mut()
        .insert("referer", "http://localhost:8090/".parse()?);
    assert_eq!(
        router.clone().oneshot(bad_origin).await?.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        router.oneshot(change(&cookie, &csrf)).await?.status(),
        StatusCode::OK
    );
    Ok(())
}

#[tokio::test]
async fn sessions_survive_restart_but_expire_and_bind_to_provider_configuration() -> Result<()> {
    let (_root, state) = app(false).await?;
    let config = (*state.config).clone();
    let (cookie, csrf) = session(&router(state.clone())).await?;
    state.db.close().await?;
    let mut state = AppState::new(config).await?;
    assert_eq!(
        router(state.clone())
            .oneshot(change(&cookie, &csrf))
            .await?
            .status(),
        StatusCode::OK
    );
    Arc::make_mut(&mut state.config)
        .auth
        .proxy
        .as_mut()
        .unwrap()
        .header = "x-forwarded-preferred-username".into();
    assert_eq!(
        router(state.clone())
            .oneshot(change(&cookie, &csrf))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let (cookie, csrf) = session(&router(state.clone())).await?;
    web_session::Entity::update_many()
        .col_expr(
            web_session::Column::ExpiresAt,
            Expr::value(database::now() - 1),
        )
        .exec(&state.db)
        .await?;
    assert_eq!(
        router(state.clone())
            .oneshot(change(&cookie, &csrf))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    session(&router(state.clone())).await?;
    assert!(
        web_session::Entity::find()
            .filter(web_session::Column::ExpiresAt.lte(database::now()))
            .all(&state.db)
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn login_rotates_and_logout_revokes_with_csrf_protected_form() -> Result<()> {
    let (_root, state) = app(false).await?;
    let router = router(state.clone());
    let response = router
        .clone()
        .oneshot(request(
            "GET",
            "/auth/login?rd=https://evil.example",
            &[],
            "",
        ))
        .await?;
    assert_eq!(
        response.headers()["location"],
        "/oauth2/start?rd=%2Fauth%2Flogin"
    );
    let (cookie, csrf) = session(&router).await?;
    let mut headers = user();
    headers.push(("cookie", &cookie));
    let response = router
        .clone()
        .oneshot(trusted(request(
            "GET",
            "/auth/login?rd=https://evil.example",
            &headers,
            "",
        )))
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()["location"], "/");
    let rotated = response.headers()["set-cookie"]
        .to_str()?
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    assert_ne!(rotated, cookie);
    assert_eq!(
        router
            .clone()
            .oneshot(change(&cookie, &csrf))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let rows = web_session::Entity::find().all(&state.db).await?;
    assert_eq!(rows.len(), 1);
    headers.pop();
    headers.extend([
        ("cookie", rotated.as_str()),
        ("origin", "http://localhost:8090"),
        ("content-type", "application/x-www-form-urlencoded"),
    ]);
    assert_eq!(
        router
            .clone()
            .oneshot(trusted(request("GET", "/auth/logout", &headers, "")))
            .await?
            .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    let wrong = router
        .clone()
        .oneshot(trusted(request(
            "POST",
            "/auth/logout",
            &headers,
            "csrf=wrong",
        )))
        .await?;
    assert_eq!(wrong.status(), StatusCode::FORBIDDEN);
    let mut cross_origin = trusted(request(
        "POST",
        "/auth/logout",
        &headers,
        &format!("csrf={}", rows[0].csrf),
    ));
    cross_origin
        .headers_mut()
        .insert("origin", "https://evil.example".parse()?);
    assert_eq!(
        router.clone().oneshot(cross_origin).await?.status(),
        StatusCode::FORBIDDEN
    );
    let response = router
        .clone()
        .oneshot(trusted(request(
            "POST",
            "/auth/logout",
            &headers,
            &format!("csrf={}", rows[0].csrf),
        )))
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()["location"], "/oauth2/sign_out");
    assert!(
        response.headers()["set-cookie"]
            .to_str()?
            .contains("Max-Age=0")
    );
    assert!(web_session::Entity::find().all(&state.db).await?.is_empty());
    assert_eq!(
        router
            .oneshot(change(&rotated, &rows[0].csrf))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    Ok(())
}

#[tokio::test]
async fn bearer_auth_never_falls_back_and_never_mints_browser_sessions() -> Result<()> {
    let (_root, state) = app(false).await?;
    let router = router(state.clone());
    let (cookie, csrf) = session(&router).await?;
    let (bearer, claims) = state.token_key.as_ref().unwrap().issue(
        "tester".into(),
        Duration::from_secs(60),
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
    let row = token::ActiveModel {
        id: Set(claims.jti),
        name: Set("test".into()),
        subject: Set(claims.sub),
        scopes: Set(serde_json::to_value(claims.access)?),
        expiry: Set(claims.exp as i64),
        issued_by: Set("test".into()),
        revoked: Set(false),
    }
    .insert(&state.db)
    .await?;
    let valid = format!("Bearer {bearer}");
    for auth in ["invalid", "Bearer invalid"] {
        let mut req = change(&cookie, &csrf);
        req.headers_mut().insert("authorization", auth.parse()?);
        assert_eq!(
            router.clone().oneshot(req).await?.status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let mut req = change(&cookie, &csrf);
    req.headers_mut().append("authorization", valid.parse()?);
    req.headers_mut().append("authorization", valid.parse()?);
    assert_eq!(
        router.clone().oneshot(req).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    let headers = [
        ("authorization", valid.as_str()),
        ("content-type", "application/json"),
    ];
    assert_eq!(
        router
            .clone()
            .oneshot(request(
                "PATCH",
                "/api/v1/repos/team/project",
                &headers,
                r#"{"enabled":false}"#
            ))
            .await?
            .status(),
        StatusCode::OK
    );
    let response = router
        .clone()
        .oneshot(request("GET", "/auth/me", &headers, ""))
        .await?;
    assert!(!response.headers().contains_key("set-cookie"));
    assert_eq!(json_body(response).await?["csrf"], "");
    assert_eq!(
        router
            .clone()
            .oneshot(request("GET", "/auth/login", &headers, ""))
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let mut row = row.into_active_model();
    row.revoked = Set(true);
    row.update(&state.db).await?;
    let mut req = change(&cookie, &csrf);
    req.headers_mut().insert("authorization", valid.parse()?);
    assert_eq!(
        router.oneshot(req).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    Ok(())
}

#[tokio::test]
async fn actual_socket_peer_ignores_forwarded_address() -> Result<()> {
    let (_root, state) = app(false).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (shutdown, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            router(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            let _ = stopped.await;
        })
        .await
    });
    let response = reqwest::Client::new()
        .get(format!("http://{address}/auth/me"))
        .header("host", "localhost:8090")
        .header("x-forwarded-preferred-username", "alice")
        .header("x-forwarded-groups", "admin")
        .header("x-forwarded-for", "192.0.2.42")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.json::<Value>().await?["admin"], true);
    shutdown.send(()).unwrap();
    server.await??;
    Ok(())
}
