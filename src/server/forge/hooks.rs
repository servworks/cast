use std::{sync::Arc, time::Duration};

use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::sync::Semaphore;

use crate::server::forge::{
    cast::Cast,
    config::{Config, Instance, Kind, secret},
};

#[derive(Clone)]
pub struct Hooks {
    pub config: Arc<Config>,
    pub cast: Cast,
    bodies: Arc<Semaphore>,
    receivers: Arc<Semaphore>,
}

impl Hooks {
    pub fn new(config: Arc<Config>, cast: Cast) -> Self {
        Self {
            config,
            cast,
            bodies: Arc::new(Semaphore::new(64)),
            receivers: Arc::new(Semaphore::new(8)),
        }
    }
}

pub fn router(hooks: Hooks) -> Router {
    Router::new()
        .route("/hooks/github", post(github))
        .route("/hooks/gitea", post(gitea))
        .route("/api/v1/hooks/github", post(github))
        .route("/api/v1/hooks/gitea", post(gitea))
        .route("/health", get(|| async { "ok" }))
        .route(
            "/healthz",
            get(|| async {
                Json(json!({
                    "status": "ok",
                    "service": "cast-forge",
                    "version": env!("CARGO_PKG_VERSION"),
                }))
            }),
        )
        .route(
            "/readyz",
            get(|| async {
                let mut checks = std::collections::BTreeMap::new();
                checks.insert("hooks".into(), "ok".into());
                let (_, payload) = oath::observability::ReadyzResponse::new(
                    "cast-forge",
                    env!("CARGO_PKG_VERSION"),
                    checks,
                );
                Json(payload)
            }),
        )
        .route(
            "/metrics",
            get(|| async {
                (
                    StatusCode::OK,
                    [(
                        axum::http::header::CONTENT_TYPE,
                        "text/plain; version=0.0.4; charset=utf-8",
                    )],
                    format!(
                        "# TYPE cast_forge_build_info gauge\ncast_forge_build_info{{version=\"{}\"}} 1\n",
                        env!("CARGO_PKG_VERSION")
                    ),
                )
            }),
        )
        .with_state(hooks)
}

fn reply(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn error(status: StatusCode, message: &str) -> Response {
    let code = match status {
        StatusCode::BAD_REQUEST => "bad_request",
        StatusCode::UNAUTHORIZED => "unauthorized",
        StatusCode::FORBIDDEN => "forbidden",
        StatusCode::NOT_FOUND => "not_found",
        StatusCode::CONFLICT => "conflict",
        StatusCode::TOO_MANY_REQUESTS => "too_many_requests",
        StatusCode::SERVICE_UNAVAILABLE => "service_unavailable",
        _ => "internal_error",
    };
    (
        status,
        Json(oath::observability::ErrorEnvelope::new(code, message)),
    )
        .into_response()
}

fn ignored() -> Response {
    reply(StatusCode::ACCEPTED, json!({ "ignored": true }))
}

async fn github(State(hooks): State<Hooks>, request: Request) -> Response {
    receive(&hooks, request, Kind::Github).await
}

async fn gitea(State(hooks): State<Hooks>, request: Request) -> Response {
    receive(&hooks, request, Kind::Gitea).await
}

fn single<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

fn signature(raw: &str, kind: Kind) -> Option<[u8; 32]> {
    let raw = match kind {
        Kind::Github => raw.strip_prefix("sha256=")?,
        Kind::Gitea => raw,
    };
    if raw.len() != 64 || !raw.is_ascii() {
        return None;
    }
    let mut bytes = [0; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&raw[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

#[derive(Deserialize)]
struct Repository {
    full_name: String,
    html_url: String,
}

#[derive(Deserialize)]
struct Push {
    repository: Repository,
    #[serde(rename = "ref")]
    reference: String,
    after: String,
    #[serde(default)]
    deleted: bool,
}

async fn authenticate<'a>(
    config: &'a Config,
    kind: Kind,
    body: &[u8],
    signature: &[u8; 32],
) -> Result<&'a Instance, (StatusCode, &'static str)> {
    let mut authenticated = None;
    for instance in config.forges.values() {
        if instance.kind != kind {
            continue;
        }
        let Some(path) = &instance.webhook_secret_file else {
            continue;
        };
        let Ok(secret) = secret(path).await else {
            tracing::error!(path = %path.display(), "cannot read a webhook secret");
            return Err((StatusCode::INTERNAL_SERVER_ERROR, "internal error"));
        };
        let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(&secret) else {
            return Err((StatusCode::INTERNAL_SERVER_ERROR, "internal error"));
        };
        mac.update(body);
        if mac.verify_slice(signature).is_ok() {
            if authenticated.is_some() {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "webhook secret identifies multiple forge instances",
                ));
            }
            authenticated = Some(instance);
        }
    }
    authenticated.ok_or((StatusCode::UNAUTHORIZED, "authentication required"))
}

async fn receive(hooks: &Hooks, request: Request, kind: Kind) -> Response {
    let Ok(body_permit) = hooks.bodies.clone().try_acquire_owned() else {
        return error(StatusCode::TOO_MANY_REQUESTS, "too many requests");
    };
    let prefix = kind.as_str();
    let headers = request.headers();
    let Some(event) = single(headers, &format!("x-{prefix}-event"))
        .filter(|event| !event.is_empty() && event.len() <= 64)
        .map(str::to_owned)
    else {
        return error(StatusCode::BAD_REQUEST, "missing or duplicate event header");
    };
    if single(headers, &format!("x-{prefix}-delivery"))
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 128
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        .is_none()
    {
        return error(StatusCode::BAD_REQUEST, "invalid delivery ID");
    }
    let signature_name = match kind {
        Kind::Github => "x-hub-signature-256",
        Kind::Gitea => "x-gitea-signature",
    };
    let Some(signature) = single(headers, signature_name).and_then(|raw| signature(raw, kind))
    else {
        return error(StatusCode::UNAUTHORIZED, "authentication required");
    };
    let json_body = single(headers, "content-type").is_some_and(|value| {
        value
            .split(';')
            .next()
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
    });
    if !json_body {
        return error(StatusCode::BAD_REQUEST, "webhooks require application/json");
    }
    let body = match tokio::time::timeout(
        Duration::from_secs(3),
        to_bytes(request.into_body(), 1024 * 1024),
    )
    .await
    {
        Ok(Ok(body)) => body,
        Ok(Err(_)) => {
            return error(
                StatusCode::BAD_REQUEST,
                "webhook body exceeds 1 MiB or could not be read",
            );
        }
        Err(_) => return error(StatusCode::BAD_REQUEST, "webhook body timed out"),
    };
    drop(body_permit);
    let Ok(_permit) = hooks.receivers.clone().try_acquire_owned() else {
        return error(StatusCode::TOO_MANY_REQUESTS, "too many requests");
    };
    let instance = match authenticate(&hooks.config, kind, &body, &signature).await {
        Ok(instance) => instance,
        Err((status, message)) => return error(status, message),
    };
    if event == "pull_request" {
        return pull_request(hooks, instance, &body).await;
    }
    if event != "push" {
        return ignored();
    }
    let Ok(push) = serde_json::from_slice::<Push>(&body) else {
        return error(StatusCode::BAD_REQUEST, "invalid push payload");
    };
    let Some((owner, name)) = instance.repository(&push.repository.html_url) else {
        return ignored();
    };
    if !push
        .repository
        .full_name
        .eq_ignore_ascii_case(&format!("{owner}/{name}"))
    {
        return error(StatusCode::BAD_REQUEST, "inconsistent repository identity");
    }
    let trigger = if push.reference.starts_with("refs/heads/") {
        "push"
    } else if push.reference.starts_with("refs/tags/") {
        "tag"
    } else {
        return ignored();
    };
    if push.deleted || push.after.bytes().all(|byte| byte == b'0') {
        return ignored();
    }
    if crate::server::core::git::validate_object_id(&push.after).is_err() {
        return error(StatusCode::BAD_REQUEST, "invalid push commit");
    }
    let body = json!({ "kind": trigger, "ref": push.reference, "commit": push.after });
    forward(hooks, instance, &owner, &name, body).await
}

#[derive(Deserialize)]
struct Side {
    #[serde(rename = "ref")]
    reference: String,
    #[serde(default)]
    sha: String,
    #[serde(default)]
    repo: Option<SideRepository>,
}

#[derive(Deserialize)]
struct SideRepository {
    full_name: String,
}

#[derive(Deserialize)]
struct PullRequest {
    #[serde(default)]
    title: String,
    #[serde(default)]
    html_url: String,
    head: Side,
    base: Side,
}

#[derive(Deserialize)]
struct PullRequestEvent {
    action: String,
    number: u64,
    pull_request: PullRequest,
    repository: Repository,
}

async fn pull_request(hooks: &Hooks, instance: &Instance, body: &[u8]) -> Response {
    let Ok(event) = serde_json::from_slice::<PullRequestEvent>(body) else {
        return error(StatusCode::BAD_REQUEST, "invalid pull request payload");
    };
    let Some((owner, name)) = instance.repository(&event.repository.html_url) else {
        return ignored();
    };
    if !event
        .repository
        .full_name
        .eq_ignore_ascii_case(&format!("{owner}/{name}"))
    {
        return error(StatusCode::BAD_REQUEST, "inconsistent repository identity");
    }
    let id = event.number.to_string();
    let request = event.pull_request;
    let body = match event.action.as_str() {
        "closed" => json!({ "kind": "change.closed", "change": { "id": id } }),
        "opened" | "reopened" | "synchronize" | "synchronized" => {
            if crate::server::core::git::validate_object_id(&request.head.sha).is_err() {
                return error(StatusCode::BAD_REQUEST, "invalid pull request head");
            }
            let same_repository = request.head.repo.as_ref().is_some_and(|repo| {
                repo.full_name
                    .eq_ignore_ascii_case(&event.repository.full_name)
            });
            let mut meta = serde_json::Map::new();
            for (key, value) in [("title", request.title), ("url", request.html_url)] {
                let value: String = value
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(1024)
                    .collect();
                if !value.is_empty() {
                    meta.insert(key.into(), json!(value));
                }
            }
            let mut change = json!({
                "id": id,
                "base_ref": format!("refs/heads/{}", request.base.reference),
                "meta": meta,
            });
            if same_repository {
                change["head_ref"] = json!(format!("refs/heads/{}", request.head.reference));
            }
            json!({
                "kind": "change",
                "ref": format!("refs/pull/{id}/head"),
                "commit": request.head.sha,
                "change": change,
            })
        }
        _ => return ignored(),
    };
    forward(hooks, instance, &owner, &name, body).await
}

async fn forward(
    hooks: &Hooks,
    instance: &Instance,
    owner: &str,
    name: &str,
    body: Value,
) -> Response {
    let repositories = match hooks.cast.repos().await {
        Ok(repositories) => repositories,
        Err(failure) => {
            tracing::warn!(error = %failure, "listing cast repositories");
            return error(StatusCode::SERVICE_UNAVAILABLE, "cast is unavailable");
        }
    };
    let mut matches = repositories.into_iter().filter(|repository| {
        instance
            .repository(&repository.url)
            .is_some_and(|(o, n)| o.eq_ignore_ascii_case(owner) && n.eq_ignore_ascii_case(name))
    });
    let Some(repository) = matches.next() else {
        return ignored();
    };
    if matches.next().is_some() {
        return error(StatusCode::CONFLICT, "several repositories use this remote");
    }
    match hooks
        .cast
        .trigger(&repository.owner, &repository.name, &body)
        .await
    {
        Ok((status, body)) => reply(
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            body,
        ),
        Err(failure) => {
            tracing::warn!(error = %failure, "forwarding a trigger to cast");
            error(StatusCode::SERVICE_UNAVAILABLE, "cast is unavailable")
        }
    }
}
