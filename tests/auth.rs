use std::{collections::BTreeMap, net::SocketAddr, sync::Arc, time::Duration};

use anyhow::Result;
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode},
    response::Response,
};
use cast::server::token::{Access, Permissions};
use cast::server::{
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
        trusted_unix_socket: false,
        proxy_secret_file: None,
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
        assert_eq!(header.starts_with("__Host-cast="), https);
        let cookie = header.split(';').next().unwrap();
        let raw = cookie.split_once('=').unwrap().1;
        assert_eq!(raw.len(), 43);
        let body = json_body(response).await?;
        let rows = web_session::Entity::find().all(&state.db).await?;
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.id, hex::encode(Sha256::digest(raw.as_bytes())));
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
        ("cookie", "cast_session=invalid"),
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
            exec: false,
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
        parent_jti: Set(None),
        admin: Set(Some(claims.admin)),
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

#[tokio::test]
async fn unified_auth_endpoints_jti_policy_and_ssh_login_work() -> Result<()> {
    let root = tempfile::tempdir()?;
    let hs512_path = root.path().join("token-hs512");
    let hs512_secret = [7u8; 64];
    std::fs::write(&hs512_path, hs512_secret)?;
    let proxy_secret_path = root.path().join("proxy-secret");
    std::fs::write(&proxy_secret_path, "top-secret-proxy-token\n")?;

    let mut config = Config::default();
    config.database.url = format!(
        "sqlite://{}?mode=rwc",
        root.path().join("unified.db").display()
    );
    config.state.path = root.path().into();
    config.build.gc_roots = root.path().join("roots");
    config.auth.token = Some(cast::server::config::Token {
        hs512_secret_file: Some(hs512_path),
        issuer: Some("https://auth.servworks.dev/".into()),
        audience: Some("cast".into()),
        require_registered_jti: false,
        ..Default::default()
    });
    config.auth.proxy = Some(Proxy {
        header: "X-Forwarded-Preferred-Username".into(),
        groups_header: "X-Forwarded-Groups".into(),
        trusted_proxies: vec!["127.0.0.1".parse()?],
        trusted_unix_socket: false,
        proxy_secret_file: Some(proxy_secret_path),
        admin_group: "servworks_admins".into(),
    });
    let mut state = AppState::new(config).await?;
    let app = router(state.clone());

    // Anonymous whoami -> 401
    assert_eq!(
        app.clone()
            .oneshot(request("GET", "/api/v1/auth/whoami", &[], ""))
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // Proxy auth requires BOTH trusted IP and X-Proxy-Secret when both are configured
    let proxy_headers_no_secret = [
        ("x-forwarded-preferred-username", "alice"),
        ("x-forwarded-groups", "servworks_admins"),
    ];
    assert_eq!(
        app.clone()
            .oneshot(trusted(request(
                "GET",
                "/api/v1/auth/whoami",
                &proxy_headers_no_secret,
                ""
            )))
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let proxy_headers = [
        ("x-forwarded-preferred-username", "alice"),
        ("x-forwarded-groups", "servworks_admins"),
        ("x-proxy-secret", "top-secret-proxy-token"),
    ];
    let whoami = app
        .clone()
        .oneshot(trusted(request(
            "GET",
            "/api/v1/auth/whoami",
            &proxy_headers,
            "",
        )))
        .await?;
    assert_eq!(whoami.status(), StatusCode::OK);
    let whoami_json = json_body(whoami).await?;
    assert_eq!(whoami_json["sub"], "alice");
    assert_eq!(whoami_json["admin"], true);
    assert_eq!(whoami_json["auth_method"], "proxy");
    assert_eq!(whoami_json["service"], "cast");
    assert_eq!(whoami_json["groups"], json!(["servworks_admins"]));
    assert!(whoami_json["jti"].is_null());
    assert!(whoami_json["exp"].is_null());

    // External unregistered HS512 JWS accepted by default (require-registered-jti = false)
    let (ext_tok, ext_claims, alg) = state.token_key.as_ref().unwrap().issue_with_options(
        "bob".into(),
        Duration::from_secs(60),
        false,
        Access {
            repos: BTreeMap::from([(
                "team/*".into(),
                Permissions {
                    read: true,
                    ..Default::default()
                },
            )]),
            exec: false,
        },
        None,
        None,
    )?;
    assert_eq!(alg.as_str(), "HS512");
    // Case-insensitive Bearer scheme
    let bearer_lower = format!("bearer {ext_tok}");
    let res = app
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/auth/whoami",
            &[("authorization", bearer_lower.as_str())],
            "",
        ))
        .await?;
    assert_eq!(res.status(), StatusCode::OK);
    let body = json_body(res).await?;
    assert_eq!(body["sub"], "bob");
    assert_eq!(body["auth_method"], "jwt");
    assert_eq!(body["service"], "cast");
    assert_eq!(body["jti"], ext_claims.jti);
    assert_eq!(body["exp"], ext_claims.exp);
    assert!(body["groups"].is_array());

    // Unregistered JTI rejected when require-registered-jti = true
    let mut strict_state = state.clone();
    Arc::make_mut(&mut strict_state.config)
        .auth
        .token
        .as_mut()
        .unwrap()
        .require_registered_jti = true;
    assert_eq!(
        router(strict_state)
            .oneshot(request(
                "GET",
                "/api/v1/auth/whoami",
                &[("authorization", bearer_lower.as_str())],
                "",
            ))
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // Revoked tombstone JTI rejected with 401 even when require-registered-jti = false
    token::ActiveModel {
        id: Set(ext_claims.jti.clone()),
        name: Set("revoked-external".into()),
        subject: Set("external".into()),
        scopes: Set(json!({})),
        expiry: Set(0),
        issued_by: Set("tombstone".into()),
        revoked: Set(true),
        parent_jti: Set(None),
        admin: Set(Some(false)),
    }
    .insert(&state.db)
    .await?;
    assert_eq!(
        app.clone()
            .oneshot(request(
                "GET",
                "/api/v1/auth/whoami",
                &[("authorization", bearer_lower.as_str())],
                "",
            ))
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // Browser --web cli-login & cli-exchange
    assert_eq!(
        app.clone()
            .oneshot(request(
                "GET",
                "/api/v1/auth/cli-login?callback=http://127.0.0.1:4321/cb&state=0123456789abcdef",
                &[],
                ""
            ))
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    // Reject non-loopback open redirect
    assert_eq!(
        app.clone()
            .oneshot(trusted(request(
                "GET",
                "/api/v1/auth/cli-login?callback=https://evil.example/cb&state=0123456789abcdef",
                &proxy_headers,
                ""
            )))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    // Reject too-short state
    assert_eq!(
        app.clone()
            .oneshot(trusted(request(
                "GET",
                "/api/v1/auth/cli-login?callback=http://127.0.0.1:4321/cb&state=short",
                &proxy_headers,
                ""
            )))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let redirect = app
        .clone()
        .oneshot(trusted(request(
            "GET",
            "/api/v1/auth/cli-login?callback=http://127.0.0.1:4321/cb&state=0123456789abcdef",
            &proxy_headers,
            "",
        )))
        .await?;
    assert_eq!(redirect.status(), StatusCode::FOUND);
    let location = url::Url::parse(redirect.headers()["location"].to_str()?)?;
    let code = location
        .query_pairs()
        .find(|(k, _)| k == "code")
        .unwrap()
        .1
        .into_owned();
    let exchanged = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/cli-exchange",
            &[("content-type", "application/json")],
            &json!({"code": code, "state": "0123456789abcdef"}).to_string(),
        ))
        .await?;
    assert_eq!(exchanged.status(), StatusCode::OK);
    let exchanged_json = json_body(exchanged).await?;
    assert_eq!(exchanged_json["sub"], "alice");
    assert_eq!(exchanged_json["alg"], "HS512");
    let alice_jwt = exchanged_json["token"].as_str().unwrap().to_owned();

    // Replay of single-use code -> 401
    assert_eq!(
        app.clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/cli-exchange",
                &[("content-type", "application/json")],
                &json!({"code": code, "state": "0123456789abcdef"}).to_string(),
            ))
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // SSH key registration, permission capping, challenge & SSHSIG verify
    let key_path = root.path().join("id_ed25519");
    let status = tokio::process::Command::new("ssh-keygen")
        .args(["-t", "ed25519", "-N", "", "-f"])
        .arg(&key_path)
        .status()
        .await?;
    assert!(status.success());
    let pubkey = std::fs::read_to_string(root.path().join("id_ed25519.pub"))?;

    let alice_auth = format!("Bearer {alice_jwt}");
    let created = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/ssh-keys",
            &[
                ("authorization", alice_auth.as_str()),
                ("content-type", "application/json"),
            ],
            &json!({"name": "laptop", "public_key": pubkey.trim()}).to_string(),
        ))
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created_json = json_body(created).await?;
    let key_id = created_json["id"].as_str().unwrap().to_owned();
    assert_eq!(created_json["subject"], "alice");
    assert!(
        created_json["fingerprint"]
            .as_str()
            .unwrap()
            .starts_with("SHA256:")
    );

    // Non-admin cannot register admin SSH key
    let (bob_tok, _, _) = state.token_key.as_ref().unwrap().issue_with_options(
        "bob".into(),
        Duration::from_secs(60),
        false,
        Access::default(),
        None,
        None,
    )?;
    let bob_auth = format!("Bearer {bob_tok}");
    assert_eq!(
        app.clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/ssh-keys",
                &[
                    ("authorization", bob_auth.as_str()),
                    ("content-type", "application/json"),
                ],
                &json!({"name": "escalate", "public_key": pubkey.trim(), "admin": true})
                    .to_string(),
            ))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );

    // SSH challenge + real ssh-keygen -Y sign + verify
    let chal = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/ssh/challenge",
            &[("content-type", "application/json")],
            r#"{"username":"alice"}"#,
        ))
        .await?;
    assert_eq!(chal.status(), StatusCode::OK);
    let chal_json = json_body(chal).await?;
    let challenge_id = chal_json["challenge_id"].as_str().unwrap();
    let challenge = chal_json["challenge"].as_str().unwrap();
    assert_eq!(chal_json["namespace"], "servworks-login:cast");
    assert_eq!(challenge.len(), 64);

    let mut signer = tokio::process::Command::new("ssh-keygen")
        .args(["-Y", "sign", "-f"])
        .arg(&key_path)
        .args(["-n", "servworks-login:cast"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()?;
    {
        use tokio::io::AsyncWriteExt;
        signer
            .stdin
            .take()
            .unwrap()
            .write_all(challenge.as_bytes())
            .await?;
    }
    let signed = signer.wait_with_output().await?;
    assert!(signed.status.success());
    let signature = String::from_utf8(signed.stdout)?;

    let verified = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/ssh/verify",
            &[("content-type", "application/json")],
            &json!({
                "challenge_id": challenge_id,
                "public_key": pubkey.trim(),
                "signature": signature,
            })
            .to_string(),
        ))
        .await?;
    assert_eq!(verified.status(), StatusCode::OK);
    let verified_json = json_body(verified).await?;
    assert_eq!(verified_json["sub"], "alice");
    assert_eq!(verified_json["alg"], "HS512");

    // Replay of challenge -> 401
    assert_eq!(
        app.clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/ssh/verify",
                &[("content-type", "application/json")],
                &json!({
                    "challenge_id": challenge_id,
                    "public_key": pubkey.trim(),
                    "signature": signature,
                })
                .to_string(),
            ))
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // Bob cannot delete Alice's SSH key; Alice can
    assert_eq!(
        app.clone()
            .oneshot(request(
                "DELETE",
                &format!("/api/v1/auth/ssh-keys/{key_id}"),
                &[("authorization", bob_auth.as_str())],
                "",
            ))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.clone()
            .oneshot(request(
                "DELETE",
                &format!("/api/v1/auth/ssh-keys/{key_id}"),
                &[("authorization", alice_auth.as_str())],
                "",
            ))
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );

    // Non-admin read-only caller cannot escalate to per-repo or global `exec` via SSH keys.
    for bad_perms in [
        json!({ "repos": { "team/*": { "read": true, "exec": true } } }),
        json!({ "exec": true, "repos": {} }),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(request(
                    "POST",
                    "/api/v1/auth/ssh-keys",
                    &[
                        ("authorization", bob_auth.as_str()),
                        ("content-type", "application/json"),
                    ],
                    &json!({
                        "name": "esc-attempt",
                        "public_key": pubkey.trim(),
                        "permissions": bad_perms,
                    })
                    .to_string(),
                ))
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
    }

    let _ = &mut state;
    Ok(())
}

#[tokio::test]
async fn cli_login_csrf_callback_expiry_cap_proxy_dups_and_ssh_rate_limit() -> Result<()> {
    let root = tempfile::tempdir()?;
    let hs512_path = root.path().join("token-hs512");
    std::fs::write(&hs512_path, [5u8; 64])?;
    let proxy_secret_path = root.path().join("proxy-secret");
    std::fs::write(&proxy_secret_path, "secret-value")?;

    let mut config = Config::default();
    config.database.url = format!(
        "sqlite://{}?mode=rwc",
        root.path().join("hardening.db").display()
    );
    config.state.path = root.path().into();
    config.build.gc_roots = root.path().join("roots");
    config.auth.token = Some(cast::server::config::Token {
        hs512_secret_file: Some(hs512_path),
        issuer: Some("https://auth.servworks.dev/".into()),
        audience: Some("cast".into()),
        require_registered_jti: false,
        ..Default::default()
    });
    config.auth.proxy = Some(Proxy {
        header: "X-Forwarded-Preferred-Username".into(),
        groups_header: "X-Forwarded-Groups".into(),
        trusted_proxies: vec!["127.0.0.1".parse()?],
        trusted_unix_socket: false,
        proxy_secret_file: Some(proxy_secret_path),
        admin_group: "admin".into(),
    });
    let state = AppState::new(config).await?;
    let app = router(state.clone());

    // Duplicate X-Proxy-Secret is rejected.
    let mut dup_secret = trusted(request(
        "GET",
        "/api/v1/auth/whoami",
        &[
            ("x-forwarded-preferred-username", "alice"),
            ("x-forwarded-groups", "admin"),
            ("x-proxy-secret", "secret-value"),
        ],
        "",
    ));
    dup_secret
        .headers_mut()
        .append("x-proxy-secret", "secret-value".parse()?);
    assert_eq!(
        app.clone().oneshot(dup_secret).await?.status(),
        StatusCode::UNAUTHORIZED
    );

    // Sec-Fetch-Site: cross-site on cli-login -> 403 Forbidden.
    let proxy_headers = [
        ("x-forwarded-preferred-username", "alice"),
        ("x-forwarded-groups", "admin"),
        ("x-proxy-secret", "secret-value"),
        ("sec-fetch-site", "cross-site"),
    ];
    assert_eq!(
        app.clone()
            .oneshot(trusted(request(
                "GET",
                "/api/v1/auth/cli-login?callback=http://127.0.0.1:4321/cb&state=0123456789abcdef",
                &proxy_headers,
                ""
            )))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );

    // Port 0, query, fragment, and credentials in callback URL -> 400 BadRequest.
    let ok_proxy = [
        ("x-forwarded-preferred-username", "alice"),
        ("x-forwarded-groups", "admin"),
        ("x-proxy-secret", "secret-value"),
    ];
    for bad_cb in [
        "http://127.0.0.1:0/cb",
        "http://127.0.0.1:4321/cb?x=1",
        "http://127.0.0.1:4321/cb#frag",
        "http://user:pass@127.0.0.1:4321/cb",
    ] {
        let mut uri = url::Url::parse("http://localhost/api/v1/auth/cli-login")?;
        uri.query_pairs_mut()
            .append_pair("callback", bad_cb)
            .append_pair("state", "0123456789abcdef");
        let path_and_query = format!("{}?{}", uri.path(), uri.query().unwrap());
        assert_eq!(
            app.clone()
                .oneshot(trusted(request("GET", &path_and_query, &ok_proxy, "")))
                .await?
                .status(),
            StatusCode::BAD_REQUEST,
            "{bad_cb}"
        );
    }

    // JWT-authenticated cli-login caps minted token expiry to <= caller_exp.
    let (short_tok, short_claims, _) = state.token_key.as_ref().unwrap().issue_with_options(
        "bob".into(),
        Duration::from_secs(120),
        false,
        Access::default(),
        None,
        None,
    )?;
    let auth_hdr = format!("Bearer {short_tok}");
    let redirect = app
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/auth/cli-login?callback=http://127.0.0.1:4321/cb&state=0123456789abcdef",
            &[("authorization", auth_hdr.as_str())],
            "",
        ))
        .await?;
    assert_eq!(redirect.status(), StatusCode::FOUND);
    assert_eq!(redirect.headers()["cache-control"], "no-store");
    assert_eq!(redirect.headers()["referrer-policy"], "no-referrer");
    let location = url::Url::parse(redirect.headers()["location"].to_str()?)?;
    let code = location
        .query_pairs()
        .find(|(k, _)| k == "code")
        .unwrap()
        .1
        .into_owned();
    let exchanged = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/cli-exchange",
            &[("content-type", "application/json")],
            &json!({"code": code, "state": "0123456789abcdef"}).to_string(),
        ))
        .await?;
    assert_eq!(exchanged.status(), StatusCode::OK);
    let minted = json_body(exchanged).await?;
    assert!(
        minted["expires_at"].as_u64().unwrap() <= short_claims.exp,
        "minted cli-login token must not extend beyond caller JWT exp"
    );

    // SSH challenge per-IP rate limiting shares bucket between IPv4 and IPv4-mapped IPv6.
    for i in 0..20 {
        let mut req = request(
            "POST",
            "/api/v1/auth/ssh/challenge",
            &[("content-type", "application/json")],
            "{}",
        );
        let addr: SocketAddr = if i % 2 == 0 {
            "203.0.113.5:5000".parse()?
        } else {
            "[::ffff:203.0.113.5]:5001".parse()?
        };
        req.extensions_mut().insert(ConnectInfo(addr));
        assert_eq!(app.clone().oneshot(req).await?.status(), StatusCode::OK);
    }
    let mut limited = request(
        "POST",
        "/api/v1/auth/ssh/challenge",
        &[("content-type", "application/json")],
        "{}",
    );
    limited
        .extensions_mut()
        .insert(ConnectInfo("203.0.113.5:5002".parse::<SocketAddr>()?));
    assert_eq!(
        app.clone().oneshot(limited).await?.status(),
        StatusCode::TOO_MANY_REQUESTS
    );

    // Trusted proxy resolves real client IP from X-Forwarded-For for SSH challenge rate limiting.
    for i in 0..20 {
        let xff = if i % 2 == 0 {
            "198.51.100.44"
        } else {
            "198.51.100.99, ::ffff:198.51.100.44, 127.0.0.1"
        };
        let req = trusted(request(
            "POST",
            "/api/v1/auth/ssh/challenge",
            &[
                ("content-type", "application/json"),
                ("x-forwarded-for", xff),
            ],
            "{}",
        ));
        assert_eq!(app.clone().oneshot(req).await?.status(), StatusCode::OK);
    }
    let proxied_limited = trusted(request(
        "POST",
        "/api/v1/auth/ssh/challenge",
        &[
            ("content-type", "application/json"),
            ("x-forwarded-for", "198.51.100.44"),
        ],
        "{}",
    ));
    assert_eq!(
        app.clone().oneshot(proxied_limited).await?.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    let other_proxied = trusted(request(
        "POST",
        "/api/v1/auth/ssh/challenge",
        &[
            ("content-type", "application/json"),
            ("x-forwarded-for", "198.51.100.45"),
        ],
        "{}",
    ));
    assert_eq!(
        app.clone().oneshot(other_proxied).await?.status(),
        StatusCode::OK
    );

    // Non-admin JWT may register capped SSH keys; escalation is forbidden; parent_jti revocation cascades;
    // low-priv JWT for alice cannot delete alice's admin key; per-subject SSH key registration caps at 32 keys.
    let (alice_admin_tok, _, _) = state.token_key.as_ref().unwrap().issue_with_options(
        "alice".into(),
        Duration::from_secs(3600),
        true,
        Access::default(),
        None,
        None,
    )?;
    let (alice_read_tok, alice_read_claims, _) =
        state.token_key.as_ref().unwrap().issue_with_options(
            "alice".into(),
            Duration::from_secs(600),
            false,
            Access {
                repos: BTreeMap::from([(
                    "team/*".into(),
                    Permissions {
                        read: true,
                        ..Default::default()
                    },
                )]),
                exec: false,
            },
            None,
            None,
        )?;
    token::ActiveModel {
        id: Set(alice_read_claims.jti.clone()),
        name: Set("alice-read".into()),
        subject: Set("alice".into()),
        scopes: Set(serde_json::to_value(&alice_read_claims.access)?),
        expiry: Set(alice_read_claims.exp as i64),
        issued_by: Set("test".into()),
        revoked: Set(false),
        parent_jti: Set(None),
        admin: Set(Some(alice_read_claims.admin)),
    }
    .insert(&state.db)
    .await?;
    let alice_admin_hdr = format!("Bearer {alice_admin_tok}");
    let alice_read_hdr = format!("Bearer {alice_read_tok}");

    let gen_keypair = |idx: usize| -> Result<(std::path::PathBuf, String)> {
        let kp = root.path().join(format!("cap_key_{idx}"));
        let st = std::process::Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&kp)
            .status()?;
        assert!(st.success());
        let pk = std::fs::read_to_string(kp.with_extension("pub"))?
            .trim()
            .to_owned();
        Ok((kp, pk))
    };

    let (capped_priv, capped_pub) = gen_keypair(99)?;
    // Non-admin JWT cannot escalate outside its own scope.
    assert_eq!(
        app.clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/ssh-keys",
                &[
                    ("authorization", alice_read_hdr.as_str()),
                    ("content-type", "application/json"),
                ],
                &json!({
                    "name": "esc-control",
                    "public_key": capped_pub,
                    "permissions": { "repos": { "team/app": { "control": true } } }
                })
                .to_string(),
            ))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    // Non-admin JWT CAN register a subset-scoped SSH key with parent_jti + expires_at.
    let capped_created = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/ssh-keys",
            &[
                ("authorization", alice_read_hdr.as_str()),
                ("content-type", "application/json"),
            ],
            &json!({
                "name": "capped-read",
                "public_key": capped_pub,
                "permissions": { "repos": { "team/app": { "read": true } } }
            })
            .to_string(),
        ))
        .await?;
    assert_eq!(capped_created.status(), StatusCode::CREATED);
    let capped_json = json_body(capped_created).await?;
    let capped_key_id = capped_json["id"].as_str().unwrap().to_owned();
    assert_eq!(capped_json["parent_jti"], alice_read_claims.jti);
    assert_eq!(capped_json["expires_at"], alice_read_claims.exp);

    // Helper to attempt SSH login with `capped_priv`.
    let try_ssh_login = |app: Router| {
        let priv_path = capped_priv.clone();
        let pub_str = capped_pub.clone();
        async move {
            let chal = app
                .clone()
                .oneshot(request(
                    "POST",
                    "/api/v1/auth/ssh/challenge",
                    &[("content-type", "application/json")],
                    r#"{"username":"alice"}"#,
                ))
                .await?;
            assert_eq!(chal.status(), StatusCode::OK);
            let cj = json_body(chal).await?;
            let cid = cj["challenge_id"].as_str().unwrap().to_owned();
            let ch = cj["challenge"].as_str().unwrap().to_owned();
            let mut signer = tokio::process::Command::new("ssh-keygen")
                .args(["-Y", "sign", "-f"])
                .arg(&priv_path)
                .args(["-n", "servworks-login:cast"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()?;
            {
                use tokio::io::AsyncWriteExt;
                signer
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(ch.as_bytes())
                    .await?;
            }
            let signed = signer.wait_with_output().await?;
            assert!(signed.status.success());
            let sig = String::from_utf8(signed.stdout)?;
            let res = app
                .oneshot(request(
                    "POST",
                    "/api/v1/auth/ssh/verify",
                    &[("content-type", "application/json")],
                    &json!({
                        "challenge_id": cid,
                        "public_key": pub_str,
                        "signature": sig,
                    })
                    .to_string(),
                ))
                .await?;
            Ok::<Response, anyhow::Error>(res)
        }
    };

    // Before revoking parent_jti, SSH login succeeds and minted exp is capped to parent_jti exp.
    let ok_verify = try_ssh_login(app.clone()).await?;
    assert_eq!(ok_verify.status(), StatusCode::OK);
    let ok_verify_json = json_body(ok_verify).await?;
    assert!(ok_verify_json["expires_at"].as_u64().unwrap() <= alice_read_claims.exp);

    // Revoke parent_jti -> ssh_verify MUST cascade and reject with 401!
    token::Entity::update_many()
        .col_expr(token::Column::Revoked, Expr::value(true))
        .filter(token::Column::Id.eq(&alice_read_claims.jti))
        .exec(&state.db)
        .await?;
    let revoked_verify = try_ssh_login(app.clone()).await?;
    assert_eq!(revoked_verify.status(), StatusCode::UNAUTHORIZED);

    // Clean up capped key before testing 32-key per-subject cap.
    assert_eq!(
        app.clone()
            .oneshot(request(
                "DELETE",
                &format!("/api/v1/auth/ssh-keys/{capped_key_id}"),
                &[("authorization", alice_admin_hdr.as_str())],
                "",
            ))
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );

    let (_, first_pub) = gen_keypair(0)?;
    let created = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/ssh-keys",
            &[
                ("authorization", alice_admin_hdr.as_str()),
                ("content-type", "application/json"),
            ],
            &json!({"name": "admin-key-0", "public_key": first_pub}).to_string(),
        ))
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let admin_key_id = json_body(created).await?["id"].as_str().unwrap().to_owned();

    // Un-revoke alice_read_claims so we can verify scoped JWT still cannot delete alice's admin SSH key.
    token::Entity::update_many()
        .col_expr(token::Column::Revoked, Expr::value(false))
        .filter(token::Column::Id.eq(&alice_read_claims.jti))
        .exec(&state.db)
        .await?;
    assert_eq!(
        app.clone()
            .oneshot(request(
                "DELETE",
                &format!("/api/v1/auth/ssh-keys/{admin_key_id}"),
                &[("authorization", alice_read_hdr.as_str())],
                "",
            ))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );

    // Fill remaining 31 slots for alice (total 32) and verify 33rd is rejected.
    for i in 1..32 {
        let (_, pk) = gen_keypair(i)?;
        let res = app
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/ssh-keys",
                &[
                    ("authorization", alice_admin_hdr.as_str()),
                    ("content-type", "application/json"),
                ],
                &json!({"name": format!("k-{i}"), "public_key": pk}).to_string(),
            ))
            .await?;
        assert_eq!(res.status(), StatusCode::CREATED);
    }
    let (_, extra_pub) = gen_keypair(32)?;
    let over_cap = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/ssh-keys",
            &[
                ("authorization", alice_admin_hdr.as_str()),
                ("content-type", "application/json"),
            ],
            &json!({"name": "k-32", "public_key": extra_pub}).to_string(),
        ))
        .await?;
    assert_eq!(over_cap.status(), StatusCode::BAD_REQUEST);
    Ok(())
}

#[tokio::test]
async fn glob_double_star_rejected_on_ssh_key_registration() -> Result<()> {
    let (root, state) = app(false).await?;
    let router = router(state.clone());
    let kp = root.path().join("glob_key");
    let st = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&kp)
        .status()?;
    assert!(st.success());
    let pubkey = std::fs::read_to_string(kp.with_extension("pub"))?
        .trim()
        .to_owned();

    let mint = |pat: &str| {
        let (tok, _, _) = state
            .token_key
            .as_ref()
            .unwrap()
            .issue_with_options(
                "alice".into(),
                Duration::from_secs(600),
                false,
                Access {
                    repos: BTreeMap::from([(
                        pat.to_owned(),
                        Permissions {
                            read: true,
                            ..Default::default()
                        },
                    )]),
                    exec: false,
                },
                None,
                None,
            )
            .unwrap();
        format!("Bearer {tok}")
    };

    for (caller_pat, requested_pat) in [
        ("team/*", "team/**"),
        ("*", "**"),
        ("*/*", "*/**"),
        ("*/*", "**/secret"),
    ] {
        let hdr = mint(caller_pat);
        let resp = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/ssh-keys",
                &[
                    ("authorization", hdr.as_str()),
                    ("content-type", "application/json"),
                ],
                &json!({
                    "name": "esc-glob",
                    "public_key": pubkey,
                    "permissions": { "repos": { requested_pat: { "read": true } } }
                })
                .to_string(),
            ))
            .await?;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "caller {caller_pat} must not mint {requested_pat}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn server_admin_token_rotation_preserves_admin_and_double_rotate_conflicts() -> Result<()> {
    let (_root, state) = app(false).await?;
    let router = router(state.clone());

    let (bootstrap_tok, bootstrap_claims, _) =
        state.token_key.as_ref().unwrap().issue_with_options(
            "root-admin".into(),
            Duration::from_secs(3600),
            true,
            Access::default(),
            None,
            None,
        )?;
    token::ActiveModel {
        id: Set(bootstrap_claims.jti),
        name: Set("root-admin".into()),
        subject: Set("root-admin".into()),
        scopes: Set(serde_json::to_value(&bootstrap_claims.access)?),
        expiry: Set(bootstrap_claims.exp as i64),
        issued_by: Set("test".into()),
        revoked: Set(false),
        parent_jti: Set(None),
        admin: Set(Some(true)),
    }
    .insert(&state.db)
    .await?;
    let admin_hdr = format!("Bearer {bootstrap_tok}");

    let created = router
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/tokens",
            &[
                ("authorization", admin_hdr.as_str()),
                ("content-type", "application/json"),
            ],
            &json!({
                "subject": "halo-ui",
                "name": "halo-ui",
                "validity_secs": 3600,
                "admin": true
            })
            .to_string(),
        ))
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created_json = json_body(created).await?;
    let halo_jti = created_json["jti"].as_str().unwrap().to_owned();
    assert_eq!(created_json["admin"], true);

    let rotated = router
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/tokens/{halo_jti}/rotate"),
            &[("authorization", admin_hdr.as_str())],
            "",
        ))
        .await?;
    assert_eq!(rotated.status(), StatusCode::CREATED);
    let rotated_json = json_body(rotated).await?;
    assert_eq!(rotated_json["admin"], true);
    let rotated_tok = rotated_json["token"].as_str().unwrap().to_owned();
    let rotated_jti = rotated_json["jti"].as_str().unwrap().to_owned();
    let rotated_hdr = format!("Bearer {rotated_tok}");

    let whoami = router
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/auth/whoami",
            &[("authorization", rotated_hdr.as_str())],
            "",
        ))
        .await?;
    assert_eq!(whoami.status(), StatusCode::OK);
    assert_eq!(json_body(whoami).await?["admin"], true);

    let list_resp = router
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/tokens",
            &[("authorization", rotated_hdr.as_str())],
            "",
        ))
        .await?;
    assert_eq!(list_resp.status(), StatusCode::OK);

    let second = router
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/tokens/{halo_jti}/rotate"),
            &[("authorization", admin_hdr.as_str())],
            "",
        ))
        .await?;
    assert_eq!(second.status(), StatusCode::CONFLICT);

    let r1 = router.clone().oneshot(request(
        "POST",
        &format!("/api/v1/tokens/{rotated_jti}/rotate"),
        &[("authorization", admin_hdr.as_str())],
        "",
    ));
    let r2 = router.clone().oneshot(request(
        "POST",
        &format!("/api/v1/tokens/{rotated_jti}/rotate"),
        &[("authorization", admin_hdr.as_str())],
        "",
    ));
    let (res1, res2) = tokio::join!(r1, r2);
    let mut statuses = [res1?.status(), res2?.status()];
    statuses.sort_by_key(|s| s.as_u16());
    assert_eq!(statuses, [StatusCode::CREATED, StatusCode::CONFLICT]);
    Ok(())
}

#[tokio::test]
async fn transitive_parent_jti_cascade_and_fail_closed_chains() -> Result<()> {
    let (root, state) = app(false).await?;
    let router = router(state.clone());

    let (t1_tok, t1_claims, _) = state.token_key.as_ref().unwrap().issue_with_options(
        "alice".into(),
        Duration::from_secs(3600),
        true,
        Access::default(),
        None,
        None,
    )?;
    token::ActiveModel {
        id: Set(t1_claims.jti.clone()),
        name: Set("t1".into()),
        subject: Set("alice".into()),
        scopes: Set(serde_json::to_value(&t1_claims.access)?),
        expiry: Set(t1_claims.exp as i64),
        issued_by: Set("test".into()),
        revoked: Set(false),
        parent_jti: Set(None),
        admin: Set(Some(true)),
    }
    .insert(&state.db)
    .await?;
    let t1_hdr = format!("Bearer {t1_tok}");

    let login = router
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/auth/cli-login?callback=http://127.0.0.1:4321/cb&state=0123456789abcdef",
            &[("authorization", t1_hdr.as_str())],
            "",
        ))
        .await?;
    assert_eq!(login.status(), StatusCode::FOUND);
    let loc = login.headers()["location"].to_str()?.to_owned();
    let loc_url = url::Url::parse(&loc)?;
    let code = loc_url
        .query_pairs()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.into_owned())
        .unwrap();

    let exch = router
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/cli-exchange",
            &[("content-type", "application/json")],
            &json!({"code": code, "state": "0123456789abcdef"}).to_string(),
        ))
        .await?;
    assert_eq!(exch.status(), StatusCode::OK);
    let exch_json = json_body(exch).await?;
    let t2_tok = exch_json["token"].as_str().unwrap().to_owned();
    let t2_jti = exch_json["jti"].as_str().unwrap().to_owned();
    let t2_hdr = format!("Bearer {t2_tok}");

    let t2_row = token::Entity::find_by_id(&t2_jti)
        .one(&state.db)
        .await?
        .unwrap();
    assert_eq!(t2_row.parent_jti.as_deref(), Some(t1_claims.jti.as_str()));
    assert_eq!(t2_row.admin, Some(true));

    let kp = root.path().join("chain_key");
    let st = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&kp)
        .status()?;
    assert!(st.success());
    let pubkey = std::fs::read_to_string(kp.with_extension("pub"))?
        .trim()
        .to_owned();

    let k2_resp = router
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/ssh-keys",
            &[
                ("authorization", t2_hdr.as_str()),
                ("content-type", "application/json"),
            ],
            &json!({"name": "k2", "public_key": pubkey}).to_string(),
        ))
        .await?;
    assert_eq!(k2_resp.status(), StatusCode::CREATED);
    assert_eq!(json_body(k2_resp).await?["parent_jti"], t2_jti);

    let try_ssh = |router: Router| {
        let priv_path = kp.clone();
        let pub_str = pubkey.clone();
        async move {
            let chal = router
                .clone()
                .oneshot(request(
                    "POST",
                    "/api/v1/auth/ssh/challenge",
                    &[("content-type", "application/json")],
                    r#"{"username":"alice"}"#,
                ))
                .await?;
            assert_eq!(chal.status(), StatusCode::OK);
            let cj = json_body(chal).await?;
            let cid = cj["challenge_id"].as_str().unwrap().to_owned();
            let ch = cj["challenge"].as_str().unwrap().to_owned();
            let mut signer = tokio::process::Command::new("ssh-keygen")
                .args(["-Y", "sign", "-f"])
                .arg(&priv_path)
                .args(["-n", "servworks-login:cast"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()?;
            {
                use tokio::io::AsyncWriteExt;
                signer
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(ch.as_bytes())
                    .await?;
            }
            let signed = signer.wait_with_output().await?;
            assert!(signed.status.success());
            let sig = String::from_utf8(signed.stdout)?;
            let res = router
                .oneshot(request(
                    "POST",
                    "/api/v1/auth/ssh/verify",
                    &[("content-type", "application/json")],
                    &json!({"challenge_id": cid, "public_key": pub_str, "signature": sig})
                        .to_string(),
                ))
                .await?;
            Ok::<Response, anyhow::Error>(res)
        }
    };

    let t3_resp = try_ssh(router.clone()).await?;
    assert_eq!(t3_resp.status(), StatusCode::OK);
    let t3_json = json_body(t3_resp).await?;
    let t3_tok = t3_json["token"].as_str().unwrap().to_owned();
    let t3_hdr = format!("Bearer {t3_tok}");

    assert_eq!(
        router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/auth/whoami",
                &[("authorization", t2_hdr.as_str())],
                "",
            ))
            .await?
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/auth/whoami",
                &[("authorization", t3_hdr.as_str())],
                "",
            ))
            .await?
            .status(),
        StatusCode::OK
    );

    token::Entity::update_many()
        .col_expr(token::Column::Revoked, Expr::value(true))
        .filter(token::Column::Id.eq(&t1_claims.jti))
        .exec(&state.db)
        .await?;

    assert_eq!(
        router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/auth/whoami",
                &[("authorization", t2_hdr.as_str())],
                "",
            ))
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/auth/whoami",
                &[("authorization", t3_hdr.as_str())],
                "",
            ))
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        try_ssh(router.clone()).await?.status(),
        StatusCode::UNAUTHORIZED
    );

    // Separate admin token verifies rotating T2 fails when ancestor T1 is revoked.
    let (other_admin_tok, _, _) = state.token_key.as_ref().unwrap().issue_with_options(
        "admin2".into(),
        Duration::from_secs(3600),
        true,
        Access::default(),
        None,
        None,
    )?;
    let other_admin_hdr = format!("Bearer {other_admin_tok}");
    assert_eq!(
        router
            .clone()
            .oneshot(request(
                "POST",
                &format!("/api/v1/tokens/{t2_jti}/rotate"),
                &[("authorization", other_admin_hdr.as_str())],
                "",
            ))
            .await?
            .status(),
        StatusCode::CONFLICT
    );

    // Cycle A -> B -> A fails closed with 401.
    let (cyc_a_tok, cyc_a_claims, _) = state.token_key.as_ref().unwrap().issue_with_options(
        "cyc".into(),
        Duration::from_secs(600),
        false,
        Access::default(),
        None,
        None,
    )?;
    let (_, cyc_b_claims, _) = state.token_key.as_ref().unwrap().issue_with_options(
        "cyc".into(),
        Duration::from_secs(600),
        false,
        Access::default(),
        None,
        None,
    )?;
    token::ActiveModel {
        id: Set(cyc_a_claims.jti.clone()),
        name: Set("cyc-a".into()),
        subject: Set("cyc".into()),
        scopes: Set(json!({})),
        expiry: Set(cyc_a_claims.exp as i64),
        issued_by: Set("test".into()),
        revoked: Set(false),
        parent_jti: Set(Some(cyc_b_claims.jti.clone())),
        admin: Set(Some(false)),
    }
    .insert(&state.db)
    .await?;
    token::ActiveModel {
        id: Set(cyc_b_claims.jti.clone()),
        name: Set("cyc-b".into()),
        subject: Set("cyc".into()),
        scopes: Set(json!({})),
        expiry: Set(cyc_b_claims.exp as i64),
        issued_by: Set("test".into()),
        revoked: Set(false),
        parent_jti: Set(Some(cyc_a_claims.jti.clone())),
        admin: Set(Some(false)),
    }
    .insert(&state.db)
    .await?;
    let cyc_hdr = format!("Bearer {cyc_a_tok}");
    assert_eq!(
        router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/auth/whoami",
                &[("authorization", cyc_hdr.as_str())],
                "",
            ))
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // Depth > 16 chain fails closed with 401.
    let mut prev_jti: Option<String> = None;
    let mut leaf_tok = String::new();
    for i in 0..17 {
        let (tok, claims, _) = state.token_key.as_ref().unwrap().issue_with_options(
            "deep".into(),
            Duration::from_secs(600),
            false,
            Access::default(),
            None,
            None,
        )?;
        token::ActiveModel {
            id: Set(claims.jti.clone()),
            name: Set(format!("deep-{i}")),
            subject: Set("deep".into()),
            scopes: Set(json!({})),
            expiry: Set(claims.exp as i64),
            issued_by: Set("test".into()),
            revoked: Set(false),
            parent_jti: Set(prev_jti.take()),
            admin: Set(Some(false)),
        }
        .insert(&state.db)
        .await?;
        prev_jti = Some(claims.jti);
        leaf_tok = tok;
    }
    let deep_hdr = format!("Bearer {leaf_tok}");
    assert_eq!(
        router
            .oneshot(request(
                "GET",
                "/api/v1/auth/whoami",
                &[("authorization", deep_hdr.as_str())],
                "",
            ))
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    Ok(())
}

#[tokio::test]
async fn legacy_null_admin_token_rotation_guards_against_downgrade() -> Result<()> {
    let (_root, state) = app(false).await?;
    let router = router(state.clone());

    let (admin_tok, admin_claims, _) = state.token_key.as_ref().unwrap().issue_with_options(
        "root-admin".into(),
        Duration::from_secs(3600),
        true,
        Access::default(),
        None,
        None,
    )?;
    token::ActiveModel {
        id: Set(admin_claims.jti),
        name: Set("root-admin".into()),
        subject: Set("root-admin".into()),
        scopes: Set(serde_json::to_value(&admin_claims.access)?),
        expiry: Set(admin_claims.exp as i64),
        issued_by: Set("test".into()),
        revoked: Set(false),
        parent_jti: Set(None),
        admin: Set(Some(true)),
    }
    .insert(&state.db)
    .await?;
    let admin_hdr = format!("Bearer {admin_tok}");

    let future_exp = oath::token::unix_now() as i64 + 3600;

    // Pre-m0030 --server-admin token: admin is NULL, scopes are empty.
    token::ActiveModel {
        id: Set("legacy-halo-ui".into()),
        name: Set("halo-ui".into()),
        subject: Set("halo-ui".into()),
        scopes: Set(json!({})),
        expiry: Set(future_exp),
        issued_by: Set("cast admin".into()),
        revoked: Set(false),
        parent_jti: Set(None),
        admin: Set(None),
    }
    .insert(&state.db)
    .await?;

    // Ambiguous rotation must fail with 409 without revoking the legacy token.
    let ambig = router
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/tokens/legacy-halo-ui/rotate",
            &[("authorization", admin_hdr.as_str())],
            "",
        ))
        .await?;
    assert_eq!(ambig.status(), StatusCode::CONFLICT);
    let ambig_json = json_body(ambig).await?;
    assert!(
        ambig_json["message"]
            .as_str()
            .unwrap_or("")
            .contains("legacy token admin status is unknown"),
        "unexpected conflict body: {ambig_json}"
    );
    let still_active = token::Entity::find_by_id("legacy-halo-ui")
        .one(&state.db)
        .await?
        .unwrap();
    assert!(!still_active.revoked);

    // Explicit admin: true rotates cleanly and preserves admin privileges.
    let explicit = router
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/tokens/legacy-halo-ui/rotate",
            &[
                ("authorization", admin_hdr.as_str()),
                ("content-type", "application/json"),
            ],
            r#"{"admin":true}"#,
        ))
        .await?;
    assert_eq!(explicit.status(), StatusCode::CREATED);
    let explicit_json = json_body(explicit).await?;
    assert_eq!(explicit_json["admin"], true);
    let new_jti = explicit_json["jti"].as_str().unwrap();
    let new_row = token::Entity::find_by_id(new_jti)
        .one(&state.db)
        .await?
        .unwrap();
    assert_eq!(new_row.admin, Some(true));
    assert!(
        token::Entity::find_by_id("legacy-halo-ui")
            .one(&state.db)
            .await?
            .unwrap()
            .revoked
    );

    // Pre-m0030 wildcard-admin token: admin is NULL, scopes has */* admin.
    let wildcard_scopes = serde_json::to_value(Access {
        repos: BTreeMap::from([(
            "*/*".into(),
            Permissions {
                admin: true,
                ..Default::default()
            },
        )]),
        exec: false,
    })?;
    token::ActiveModel {
        id: Set("legacy-wildcard".into()),
        name: Set("legacy-wildcard".into()),
        subject: Set("legacy-wildcard".into()),
        scopes: Set(wildcard_scopes),
        expiry: Set(future_exp),
        issued_by: Set("cast admin".into()),
        revoked: Set(false),
        parent_jti: Set(None),
        admin: Set(None),
    }
    .insert(&state.db)
    .await?;

    let get_wc = router
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/tokens/legacy-wildcard",
            &[("authorization", admin_hdr.as_str())],
            "",
        ))
        .await?;
    assert_eq!(get_wc.status(), StatusCode::OK);
    assert_eq!(json_body(get_wc).await?["admin"], true);

    let rot_wc = router
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/tokens/legacy-wildcard/rotate",
            &[("authorization", admin_hdr.as_str())],
            "",
        ))
        .await?;
    assert_eq!(rot_wc.status(), StatusCode::CREATED);
    assert_eq!(json_body(rot_wc).await?["admin"], true);

    // Post-m0030 non-admin token with empty scopes: admin is Some(false), rotates cleanly.
    token::ActiveModel {
        id: Set("post-m0030-nonadmin".into()),
        name: Set("post-m0030-nonadmin".into()),
        subject: Set("reader".into()),
        scopes: Set(json!({})),
        expiry: Set(future_exp),
        issued_by: Set("cast admin".into()),
        revoked: Set(false),
        parent_jti: Set(None),
        admin: Set(Some(false)),
    }
    .insert(&state.db)
    .await?;
    let rot_nonadmin = router
        .oneshot(request(
            "POST",
            "/api/v1/tokens/post-m0030-nonadmin/rotate",
            &[("authorization", admin_hdr.as_str())],
            "",
        ))
        .await?;
    assert_eq!(rot_nonadmin.status(), StatusCode::CREATED);
    assert_eq!(json_body(rot_nonadmin).await?["admin"], false);
    Ok(())
}
