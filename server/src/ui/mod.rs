use askama::Template;
use axum::{
    Router,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware,
    response::{Html, IntoResponse, Response},
    routing::get,
};

use crate::{
    AppState,
    access::{Identity, sessions},
    api::ApiError,
};

mod actions;
mod pages;
mod repo_settings;
mod settings;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(pages::repos))
        .route("/repos/{owner}/{name}", get(pages::repository))
        .route("/runs/{id}", get(pages::run))
        .route("/runs/{id}/log", get(pages::eval_log))
        .route("/jobs/{id}/log", get(pages::job_log))
        .route("/builders", get(pages::builders))
        .route("/settings", get(settings::page))
        .route(
            "/favicon.svg",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "image/svg+xml")],
                    include_str!("../../assets/favicon.svg"),
                )
            }),
        )
        .route(
            "/assets/style.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../../assets/style.css"),
                )
            }),
        )
        .route(
            "/assets/log.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../assets/log.js"),
                )
            }),
        )
        .merge(actions::routes())
        .merge(settings::routes())
        .merge(repo_settings::routes())
        .layer(middleware::map_response(headers))
}

async fn headers(mut response: Response) -> Response {
    for (key, value) in [
        (header::CACHE_CONTROL, "no-store"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "same-origin"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'self'; script-src 'self'; connect-src 'self'; img-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'",
        ),
    ] {
        response
            .headers_mut()
            .insert(key, HeaderValue::from_static(value));
    }
    response
}

#[derive(Template)]
#[template(path = "base.html")]
struct Page<'a> {
    title: &'a str,
    active: &'a str,
    identity: &'a Identity,
    login: bool,
    body: String,
}

async fn render(
    state: &AppState,
    mut identity: Identity,
    title: &str,
    active: &str,
    body: impl FnOnce(&Identity) -> Result<String, askama::Error>,
) -> Result<Response, Error> {
    let cookie = if identity.browser() && identity.session_id.is_none() {
        Some(sessions::create(state, &mut identity).await?)
    } else {
        None
    };
    let mut response = Html(
        Page {
            title,
            active,
            identity: &identity,
            login: state.config.auth.proxy.is_some() || state.config.auth.oidc.is_some(),
            body: body(&identity)?,
        }
        .render()?,
    )
    .into_response();
    if let Some(cookie) = cookie {
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    Ok(response)
}

fn write(
    state: &AppState,
    identity: &Identity,
    headers: &HeaderMap,
    csrf: &str,
) -> Result<(), Error> {
    if !identity.browser() {
        return Err(ApiError::Unauthorized.into());
    }
    sessions::check_csrf(identity, headers, state, csrf)?;
    Ok(())
}

#[derive(Template)]
#[template(path = "message.html")]
struct Message<'a> {
    heading: &'a str,
    message: &'a str,
}

async fn message(
    State(state): State<AppState>,
    identity: Identity,
    heading: &str,
    text: &str,
) -> Result<Response, Error> {
    render(&state, identity, heading, "", |_| {
        Message {
            heading,
            message: text,
        }
        .render()
    })
    .await
}

pub struct Error(ApiError);
impl<E: Into<ApiError>> From<E> for Error {
    fn from(error: E) -> Self {
        Self(error.into())
    }
}
impl From<askama::Error> for ApiError {
    fn from(error: askama::Error) -> Self {
        Self::Internal(error.into())
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = self.0.into_response().status();
        let heading = status.canonical_reason().unwrap_or("Request failed");
        let message = match status {
            StatusCode::FORBIDDEN => {
                "Permission denied or expired form. Return to the page and try again."
            }
            StatusCode::UNAUTHORIZED => {
                "Sign in to continue. API tokens cannot submit browser forms."
            }
            StatusCode::NOT_FOUND => "This item does not exist, or its log is not available yet.",
            StatusCode::CONFLICT => {
                "The item already exists or its state has changed. Reload before trying again."
            }
            StatusCode::BAD_REQUEST => "Invalid input. Check the submitted values and try again.",
            _ => "The request could not be completed.",
        };
        let body = Message { heading, message }.render().unwrap_or_default();
        let html = Page {
            title: heading,
            active: "",
            identity: &Identity::default(),
            login: true,
            body,
        }
        .render()
        .unwrap_or_default();
        (status, Html(html)).into_response()
    }
}

fn time(stamp: Option<i64>) -> String {
    stamp
        .filter(|stamp| *stamp >= 0)
        .and_then(|stamp| {
            std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_millis(stamp as u64))
        })
        .map(|time| humantime::format_rfc3339_seconds(time).to_string())
        .unwrap_or_else(|| "—".into())
}

fn elapsed(start: Option<i64>, end: Option<i64>) -> String {
    start
        .map(|start| {
            let millis = end
                .unwrap_or_else(crate::database::now)
                .saturating_sub(start)
                .max(0) as u64;
            humantime::format_duration(std::time::Duration::from_secs(millis / 1000)).to_string()
        })
        .unwrap_or_else(|| "—".into())
}

fn size(bytes: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < units.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", units[unit])
    }
}
