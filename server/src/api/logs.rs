use std::{convert::Infallible, path::Path};

use axum::{
    Router,
    extract::{Path as ApiPath, State},
    http::header,
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::get,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use sea_orm::EntityTrait;
use serde_json::json;

use super::ApiError;
use crate::{
    AppState,
    database::entities::{job, log, run},
    logs,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/jobs/{id}/log", get(whole))
        .route("/api/v1/jobs/{id}/log/stream", get(stream))
        .route("/api/v1/runs/{id}/log", get(eval_whole))
        .route("/api/v1/runs/{id}/log/stream", get(eval_stream))
}

async fn record(state: &AppState, id: String, eval: bool) -> Result<log::Model, ApiError> {
    let id = if eval {
        run::Entity::find_by_id(id)
            .one(&state.db)
            .await?
            .ok_or(ApiError::NotFound)?
            .eval_log_id
    } else {
        job::Entity::find_by_id(id)
            .one(&state.db)
            .await?
            .ok_or(ApiError::NotFound)?
            .log_id
    };
    log::Entity::find_by_id(id.ok_or(ApiError::NotFound)?)
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)
}

async fn whole(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<String>,
) -> Result<Response, ApiError> {
    whole_record(&state, record(&state, id, false).await?).await
}

async fn eval_whole(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<String>,
) -> Result<Response, ApiError> {
    whole_record(&state, record(&state, id, true).await?).await
}

async fn whole_record(state: &AppState, log: log::Model) -> Result<Response, ApiError> {
    let snapshot = state.logs.snapshot(&log.id, Path::new(&log.path)).await?;
    Ok((
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        snapshot.bytes,
    )
        .into_response())
}

async fn stream(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<String>,
) -> Result<Response, ApiError> {
    stream_record(&state, record(&state, id, false).await?).await
}

async fn eval_stream(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<String>,
) -> Result<Response, ApiError> {
    stream_record(&state, record(&state, id, true).await?).await
}

async fn stream_record(state: &AppState, record: log::Model) -> Result<Response, ApiError> {
    let live = state.logs.live(&record.id)?;
    let (mut snapshot, mut receiver) = if let Some(log) = &live {
        let (snapshot, receiver) = log.subscribe().await?;
        (snapshot, Some(receiver))
    } else {
        (
            state
                .logs
                .snapshot(&record.id, Path::new(&record.path))
                .await?,
            None,
        )
    };
    let events = async_stream::stream! {
        let mut failure = None;
        loop {
            yield Ok::<_, Infallible>(Event::default().event("reset").data(json!({"offset": snapshot.metadata.size, "truncated": snapshot.metadata.truncated}).to_string()));
            for chunk in snapshot.bytes.chunks(64 * 1024) {
                yield Ok(Event::default().event("data").data(STANDARD.encode(chunk)));
            }
            if snapshot.metadata.closed || receiver.is_none() { break; }
            let incoming = receiver.as_mut().unwrap();
            loop {
                match incoming.recv().await {
                    Ok(logs::Event::Bytes { offset, bytes }) => { yield Ok(Event::default().event("data").id(offset.to_string()).data(STANDARD.encode(bytes.as_slice()))); }
                    Ok(logs::Event::Closed) | Err(tokio::sync::broadcast::error::RecvError::Closed) => { receiver = None; break; }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        match live.as_ref().unwrap().subscribe().await {
                            Ok((next, next_receiver)) => { snapshot = next; receiver = Some(next_receiver); }
                            Err(error) => { tracing::warn!(%error, "resetting log subscriber failed"); failure = Some(format!("{error:#}")); receiver = None; }
                        }
                        break;
                    }
                }
            }
            if receiver.is_none() { break; }
        }
        yield Ok(match failure {
            Some(error) => Event::default().event("error").data(json!({"error": error}).to_string()),
            None => Event::default().event("done").data("{}"),
        });
    };
    Ok(Sse::new(events)
        .keep_alive(KeepAlive::default())
        .into_response())
}
