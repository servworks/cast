use axum::{
    Form, Json, Router,
    extract::State,
    http::{HeaderMap, header},
    middleware,
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::json;

use super::{Identity, oidc, sessions};
use crate::server::{AppState, api::ApiError};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/auth/me", get(me))
        .route("/auth/login", get(login))
        .route("/auth/callback", get(oidc::callback))
        .route("/auth/logout", post(logout))
        .layer(middleware::map_response(private_response))
}

async fn private_response(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
        .headers_mut()
        .insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    response
        .headers_mut()
        .insert(header::REFERRER_POLICY, "no-referrer".parse().unwrap());
    response
}

async fn me(State(state): State<AppState>, mut identity: Identity) -> Result<Response, ApiError> {
    let cookie =
        if identity.signed_in() && identity.claims.is_none() && identity.session_id.is_none() {
            Some(sessions::create(&state, &mut identity).await?)
        } else {
            None
        };
    let mut response = Json(json!({"subject": identity.sub, "name": identity.name,
        "admin": identity.admin, "csrf": identity.csrf}))
    .into_response();
    if let Some(cookie) = cookie {
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    Ok(response)
}

async fn login(
    State(state): State<AppState>,
    mut identity: Identity,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if identity.claims.is_some() {
        return Err(ApiError::Unauthorized);
    }
    if state.config.auth.oidc.is_some() {
        return oidc::login(&state, identity, &headers).await;
    }
    if state.config.auth.proxy.is_none() {
        return Err(ApiError::NotFound);
    }
    let response = if identity.signed_in() {
        let cookie = sessions::create(&state, &mut identity).await?;
        let mut response = Redirect::to("/").into_response();
        response.headers_mut().insert(header::SET_COOKIE, cookie);
        response
    } else {
        Redirect::to("/oauth2/start?rd=%2Fauth%2Flogin").into_response()
    };
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Logout {
    csrf: String,
}

async fn logout(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Form(input): Form<Logout>,
) -> Result<Response, ApiError> {
    if !identity.signed_in() || identity.claims.is_some() {
        return Err(ApiError::Unauthorized);
    }
    sessions::check_csrf(&identity, &headers, &state, &input.csrf)?;
    let cookie = sessions::remove(&state, &identity).await?;
    let target = if state.config.auth.proxy.is_some() {
        "/oauth2/sign_out"
    } else {
        "/"
    };
    let mut response = Redirect::to(target).into_response();
    response.headers_mut().insert(header::SET_COOKIE, cookie);
    Ok(response)
}
