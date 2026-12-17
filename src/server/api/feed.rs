use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use serde_json::json;

use super::ApiError;
use crate::server::{AppState, access::Identity, feed};

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/v1/feed", get(read))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    #[serde(default)]
    after: Option<i64>,
    #[serde(default)]
    since: Option<i64>,
    limit: Option<u64>,
    wait: Option<String>,
}

async fn read(
    State(state): State<AppState>,
    identity: Identity,
    Query(cursor): Query<Cursor>,
) -> Result<Response, ApiError> {
    if !identity.signed_in() {
        return Err(ApiError::Unauthorized);
    }
    let after = match (cursor.after, cursor.since) {
        (Some(a), Some(s)) if a != s => {
            return Err(ApiError::BadRequest(
                "conflicting after and since parameters".into(),
            ));
        }
        (Some(a), _) => a,
        (None, Some(s)) => s,
        (None, None) => 0,
    };
    let wait = match cursor.wait.as_deref() {
        None => Duration::ZERO,
        Some(text) => humantime::parse_duration(text)
            .map_err(|error| ApiError::BadRequest(format!("invalid wait: {error}")))?,
    };
    if wait > Duration::from_secs(60) || after < 0 {
        return Err(ApiError::BadRequest(
            "wait is at most 60s and after is not negative".into(),
        ));
    }
    let limit = cursor.limit.unwrap_or(500).clamp(1, 1000);
    match feed::read(&state, &identity, after, limit, wait).await? {
        feed::Page::Gone { newest } => Ok((
            StatusCode::GONE,
            Json(json!({
                "error": "the cursor is older than the feed retention; resync from /api/v1/runs, then continue from cursor",
                "cursor": newest,
            })),
        )
            .into_response()),
        feed::Page::Events { events, cursor } => {
            Ok(Json(json!({ "events": events, "cursor": cursor })).into_response())
        }
    }
}
