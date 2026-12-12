use std::{convert::Infallible, path::Path};

use axum::{
    Json, Router,
    body::Body,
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

use tokio::sync::OwnedSemaphorePermit;

use super::ApiError;
use crate::server::{
    AppState,
    access::Identity,
    database::entities::{job, log, run},
    logs,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/jobs/{id}/log", get(whole))
        .route("/api/v1/jobs/{id}/log/stream", get(stream))
        .route("/api/v1/runs/{id}/log", get(eval_whole))
        .route("/api/v1/runs/{id}/log/stream", get(eval_stream))
        .route("/api/v1/jobs/{id}/artifacts", get(artifacts))
        .route("/api/v1/jobs/{id}/artifacts/{name}", get(artifact))
}

async fn record(
    state: &AppState,
    identity: &Identity,
    id: String,
    eval: bool,
) -> Result<log::Model, ApiError> {
    let id = if eval {
        super::exec::check_adhoc_access(state, identity, &id).await?;
        run::Entity::find_by_id(id)
            .one(&state.db)
            .await?
            .ok_or(ApiError::NotFound)?
            .eval_log_id
    } else {
        let row = job::Entity::find_by_id(id)
            .one(&state.db)
            .await?
            .ok_or(ApiError::NotFound)?;
        super::exec::check_adhoc_access(state, identity, &row.run_id).await?;
        row.log_id
    };
    log::Entity::find_by_id(id.ok_or(ApiError::NotFound)?)
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)
}

pub(crate) fn permit(
    state: &AppState,
    identity: &Identity,
) -> Result<OwnedSemaphorePermit, ApiError> {
    state
        .log_streams
        .clone()
        .try_acquire_owned()
        .or_else(|_| {
            if identity.admin {
                state.admin_log_streams.clone().try_acquire_owned()
            } else {
                Err(tokio::sync::TryAcquireError::NoPermits)
            }
        })
        .map_err(|_| ApiError::TooManyRequests)
}

async fn whole(
    State(state): State<AppState>,
    identity: Identity,
    ApiPath(id): ApiPath<String>,
) -> Result<Response, ApiError> {
    let permit = permit(&state, &identity)?;
    whole_record(&state, record(&state, &identity, id, false).await?, permit).await
}

async fn eval_whole(
    State(state): State<AppState>,
    identity: Identity,
    ApiPath(id): ApiPath<String>,
) -> Result<Response, ApiError> {
    let permit = permit(&state, &identity)?;
    whole_record(&state, record(&state, &identity, id, true).await?, permit).await
}

async fn whole_record(
    state: &AppState,
    log: log::Model,
    permit: OwnedSemaphorePermit,
) -> Result<Response, ApiError> {
    let plan = match state.logs.plan(&log.id, Path::new(&log.path)).await {
        Ok((plan, _)) => plan,
        Err(local_err) => {
            if let Some(s3) = &state.s3
                && let Some(bytes) = s3
                    .get_object(&format!("logs/{}", log.id))
                    .await
                    .map_err(ApiError::Internal)?
            {
                drop(permit);
                return Ok((
                    [
                        (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
                        (header::CACHE_CONTROL, "no-store"),
                    ],
                    bytes,
                )
                    .into_response());
            }
            return Err(local_err.into());
        }
    };
    let mut chunks = logs::chunks(plan);
    let body = async_stream::stream! {
        let _permit = permit;
        while let Some(chunk) = chunks.recv().await {
            yield chunk.map_err(std::io::Error::other);
        }
    };
    Ok((
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from_stream(body),
    )
        .into_response())
}

async fn stream(
    State(state): State<AppState>,
    identity: Identity,
    ApiPath(id): ApiPath<String>,
) -> Result<Response, ApiError> {
    let permit = permit(&state, &identity)?;
    stream_record(&state, record(&state, &identity, id, false).await?, permit).await
}

async fn eval_stream(
    State(state): State<AppState>,
    identity: Identity,
    ApiPath(id): ApiPath<String>,
) -> Result<Response, ApiError> {
    let permit = permit(&state, &identity)?;
    stream_record(&state, record(&state, &identity, id, true).await?, permit).await
}

async fn stream_record(
    state: &AppState,
    record: log::Model,
    permit: OwnedSemaphorePermit,
) -> Result<Response, ApiError> {
    let live = state.logs.live(&record.id)?;
    let (mut plan, mut receiver) = match &live {
        Some(log) => {
            let (plan, receiver) = log.plan().await?;
            (plan, Some(receiver))
        }
        None => match state.logs.plan(&record.id, Path::new(&record.path)).await {
            Ok(planned) => planned,
            Err(local_err) => {
                if let Some(s3) = &state.s3
                    && let Some(bytes) = s3
                        .get_object(&format!("logs/{}", record.id))
                        .await
                        .map_err(ApiError::Internal)?
                {
                    let size = bytes.len();
                    let truncated = record.truncated;
                    let events = async_stream::stream! {
                        let _permit = permit;
                        yield Ok::<_, Infallible>(
                            Event::default()
                                .event("reset")
                                .data(json!({"offset": size, "truncated": truncated}).to_string()),
                        );
                        for chunk in bytes.chunks(64 * 1024) {
                            yield Ok(Event::default().event("data").data(STANDARD.encode(chunk)));
                        }
                        yield Ok(Event::default().event("done").data("{}"));
                    };
                    return Ok(Sse::new(events)
                        .keep_alive(KeepAlive::default())
                        .into_response());
                }
                return Err(local_err.into());
            }
        },
    };
    let events = async_stream::stream! {
        let _permit = permit;
        let mut failure = None;
        loop {
            let metadata = plan.metadata.clone();
            yield Ok::<_, Infallible>(Event::default().event("reset").data(json!({"offset": metadata.size, "truncated": metadata.truncated}).to_string()));
            let mut chunks = logs::chunks(plan);
            while let Some(chunk) = chunks.recv().await {
                match chunk {
                    Ok(bytes) => yield Ok(Event::default().event("data").data(STANDARD.encode(bytes))),
                    Err(error) => { failure = Some(format!("{error:#}")); break; }
                }
            }
            if failure.is_some() || metadata.closed || receiver.is_none() { break; }
            let incoming = receiver.as_mut().unwrap();
            let mut next = None;
            loop {
                match incoming.recv().await {
                    Ok(logs::Event::Bytes { offset, bytes }) => { yield Ok(Event::default().event("data").id(offset.to_string()).data(STANDARD.encode(bytes.as_slice()))); }
                    Ok(logs::Event::Closed) | Err(tokio::sync::broadcast::error::RecvError::Closed) => { receiver = None; break; }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        match live.as_ref().unwrap().plan().await {
                            Ok((fresh, fresh_receiver)) => { next = Some(fresh); receiver = Some(fresh_receiver); }
                            Err(error) => { tracing::warn!(%error, "resetting log subscriber failed"); failure = Some(format!("{error:#}")); receiver = None; }
                        }
                        break;
                    }
                }
            }
            match next {
                Some(fresh) => plan = fresh,
                None => break,
            }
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

async fn ci_job(state: &AppState, id: String) -> Result<(job::Model, String), ApiError> {
    let row = job::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .ok_or(ApiError::NotFound)?;
    let name = crate::server::ci::job_name(&row.attr)
        .ok_or(ApiError::NotFound)?
        .to_owned();
    Ok((row, name))
}

async fn artifacts(
    State(state): State<AppState>,
    identity: Identity,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<Vec<crate::server::core::artifacts::Artifact>>, ApiError> {
    let (row, job) = ci_job(&state, id).await?;
    super::exec::check_adhoc_access(&state, &identity, &row.run_id).await?;
    Ok(Json(
        crate::server::ci::artifact_index_or_s3(&state, &row.run_id, &job).await,
    ))
}

async fn artifact(
    State(state): State<AppState>,
    identity: Identity,
    ApiPath((id, name)): ApiPath<(String, String)>,
) -> Result<Response, ApiError> {
    let (row, job) = ci_job(&state, id).await?;
    super::exec::check_adhoc_access(&state, &identity, &row.run_id).await?;
    if !crate::server::ci::artifact_index_or_s3(&state, &row.run_id, &job)
        .await
        .iter()
        .any(|artifact| artifact.name == name)
    {
        return Err(ApiError::NotFound);
    }
    let permit = permit(&state, &identity)?;
    let path = crate::server::ci::artifact_file(&state, &row.run_id, &job, &name);
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(_) => {
            if let Some(s3) = &state.s3 {
                let key = format!(
                    "artifacts/{}/{}/{}",
                    row.run_id,
                    job,
                    crate::server::core::artifacts::file_name(&name)
                );
                if let Some(bytes) = s3.get_object(&key).await.map_err(ApiError::Internal)? {
                    drop(permit);
                    return Ok((
                        [
                            (header::CONTENT_TYPE, "application/x-tar".to_owned()),
                            (
                                header::CONTENT_DISPOSITION,
                                format!("attachment; filename=\"{name}.tar\""),
                            ),
                        ],
                        bytes,
                    )
                        .into_response());
                }
            }
            return Err(ApiError::NotFound);
        }
    };
    let body = async_stream::stream! {
        use tokio::io::AsyncReadExt;
        let _permit = permit;
        let mut chunk = vec![0; 256 * 1024];
        loop {
            match file.read(&mut chunk).await {
                Ok(0) => break,
                Ok(count) => yield Ok::<_, std::io::Error>(chunk[..count].to_vec()),
                Err(error) => { yield Err(error); break; }
            }
        }
    };
    Ok((
        [
            (header::CONTENT_TYPE, "application/x-tar".to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}.tar\""),
            ),
        ],
        Body::from_stream(body),
    )
        .into_response())
}
