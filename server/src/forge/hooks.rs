use std::time::Duration;

use anyhow::Result;
use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use hmac::{Hmac, Mac};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde::Deserialize;
use serde_json::json;
use sha2::Sha256;

use super::Kind;
use crate::{AppState, access, api::ApiError, database::entities::repo};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/hooks/github", post(github))
        .route("/api/v1/hooks/gitea", post(gitea))
}

async fn github(State(state): State<AppState>, request: Request) -> Result<Response, ApiError> {
    receive(&state, request, Kind::Github).await
}
async fn gitea(State(state): State<AppState>, request: Request) -> Result<Response, ApiError> {
    receive(&state, request, Kind::Gitea).await
}

use crate::triggers::{digest, ignored};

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

async fn receive(state: &AppState, request: Request, kind: Kind) -> Result<Response, ApiError> {
    let body_permit = state
        .hook_bodies
        .try_acquire()
        .map_err(|_| ApiError::TooManyRequests)?;
    let prefix = kind.as_str();
    let event = access::single(request.headers(), &format!("x-{prefix}-event"))
        .filter(|event| !event.is_empty() && event.len() <= 64)
        .ok_or_else(|| ApiError::BadRequest("missing or duplicate event header".into()))?
        .to_owned();
    let delivery = access::single(request.headers(), &format!("x-{prefix}-delivery"))
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 128
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        .ok_or_else(|| ApiError::BadRequest("invalid delivery ID".into()))?
        .to_owned();
    let signature_name = match kind {
        Kind::Github => "x-hub-signature-256",
        Kind::Gitea => "x-gitea-signature",
    };
    let signature = access::single(request.headers(), signature_name)
        .and_then(|raw| signature(raw, kind))
        .ok_or(ApiError::Unauthorized)?;
    if !access::single(request.headers(), "content-type").is_some_and(|value| {
        value
            .split(';')
            .next()
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
    }) {
        return Err(ApiError::BadRequest(
            "webhooks require application/json".into(),
        ));
    }
    let body = tokio::time::timeout(
        Duration::from_secs(3),
        to_bytes(request.into_body(), 1024 * 1024),
    )
    .await
    .map_err(|_| ApiError::BadRequest("webhook body timed out".into()))?
    .map_err(|_| ApiError::BadRequest("webhook body exceeds 1 MiB or could not be read".into()))?;
    drop(body_permit);
    let _permit = state
        .hook_limit
        .try_acquire()
        .map_err(|_| ApiError::TooManyRequests)?;
    let mut authenticated = None;
    for (name, instance) in &state.config.forges {
        if instance.kind != kind {
            continue;
        }
        let Some(path) = &instance.webhook_secret_file else {
            continue;
        };
        let secret = super::secret(path).await?;
        let mut mac = Hmac::<Sha256>::new_from_slice(&secret)
            .map_err(|error| ApiError::Internal(error.into()))?;
        mac.update(&body);
        if mac.verify_slice(&signature).is_ok() {
            if authenticated.is_some() {
                return Err(ApiError::BadRequest(
                    "webhook secret identifies multiple forge instances".into(),
                ));
            }
            authenticated = Some((name, instance));
        }
    }
    let (provider, instance) = authenticated.ok_or(ApiError::Unauthorized)?;
    if event != "push" {
        return Ok((StatusCode::ACCEPTED, Json(json!({"ignored": true}))).into_response());
    }
    let push: Push = serde_json::from_slice(&body)
        .map_err(|_| ApiError::BadRequest("invalid push payload".into()))?;
    let Some((owner, name)) = instance.repository(&push.repository.html_url) else {
        return Ok(ignored());
    };
    if !push
        .repository
        .full_name
        .eq_ignore_ascii_case(&format!("{owner}/{name}"))
    {
        return Err(ApiError::BadRequest(
            "inconsistent repository identity".into(),
        ));
    }
    let branch = if let Some(branch) = push.reference.strip_prefix("refs/heads/") {
        branch
    } else if push.reference.starts_with("refs/tags/") {
        &push.reference
    } else {
        return Ok(ignored());
    };
    if push.deleted || push.after.bytes().all(|byte| byte == b'0') && !push.after.is_empty() {
        return Ok(ignored());
    }
    if !crate::triggers::valid_branch(branch) {
        return Err(ApiError::BadRequest("invalid branch".into()));
    }
    muros::git::validate_object_id(&push.after)
        .map_err(|_| ApiError::BadRequest("invalid push commit".into()))?;
    let repositories = repo::Entity::find()
        .filter(repo::Column::Forge.eq(prefix))
        .filter(repo::Column::Enabled.eq(true))
        .all(&state.db)
        .await?;
    let mut matches = repositories.into_iter().filter(|repo| {
        instance
            .repository(&repo.url)
            .is_some_and(|(o, n)| o.eq_ignore_ascii_case(&owner) && n.eq_ignore_ascii_case(&name))
    });
    let Some(repository) = matches.next() else {
        return Ok(ignored());
    };
    if matches.next().is_some() {
        return Err(ApiError::Conflict);
    }
    if !crate::triggers::wanted(state, &repository, branch).await? {
        return Ok(ignored());
    }
    let id = digest(
        &serde_json::to_vec(&(provider, kind.as_str(), delivery))
            .map_err(|error| ApiError::Internal(error.into()))?,
    );
    crate::triggers::admit(
        state,
        crate::triggers::Delivery {
            source: provider,
            id,
            body_hash: digest(&body),
            repository,
            branch: branch.into(),
            commit: push.after,
        },
    )
    .await
}
