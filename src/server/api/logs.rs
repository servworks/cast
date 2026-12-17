use std::{convert::Infallible, path::Path};

use axum::{
    Json, Router,
    body::Body,
    extract::{Path as ApiPath, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::get,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use sea_orm::EntityTrait;
use serde::Deserialize;
use serde_json::json;

use tokio::sync::OwnedSemaphorePermit;

use super::ApiError;
use crate::server::{
    AppState,
    access::Identity,
    core::logstore::{self, Metadata},
    database::entities::{job, log},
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

#[derive(Default, Deserialize)]
struct LogQuery {
    #[serde(default)]
    tail: Option<usize>,
    #[serde(default)]
    head: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    timestamps: Option<bool>,
    #[serde(default)]
    download: Option<String>,
}

impl LogQuery {
    fn wants_download(&self) -> bool {
        self.download
            .as_deref()
            .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    }

    fn has_transform(&self) -> bool {
        self.tail.is_some()
            || self.head.is_some()
            || self.offset.is_some()
            || self.limit.is_some()
            || self.q.is_some()
            || self.timestamps.unwrap_or(false)
            || self.wants_download()
    }
}

async fn record(
    state: &AppState,
    identity: &Identity,
    id: String,
    eval: bool,
) -> Result<log::Model, ApiError> {
    let log_id = if eval {
        let run_row = super::load_visible_run(state, identity, &id).await?;
        run_row.eval_log_id
    } else {
        let job_row = super::load_visible_job(state, identity, &id).await?;
        job_row.log_id
    };
    log::Entity::find_by_id(log_id.ok_or(ApiError::NotFound)?)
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
    Query(query): Query<LogQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let permit = permit(&state, &identity)?;
    let log = record(&state, &identity, id.clone(), false).await?;
    whole_record(&state, log, &id, query, &headers, permit).await
}

async fn eval_whole(
    State(state): State<AppState>,
    identity: Identity,
    ApiPath(id): ApiPath<String>,
    Query(query): Query<LogQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let permit = permit(&state, &identity)?;
    let log = record(&state, &identity, id.clone(), true).await?;
    whole_record(&state, log, &id, query, &headers, permit).await
}

fn parse_byte_range(raw: &str, total: usize) -> Option<Result<(usize, usize), ()>> {
    let spec = raw.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return Some(Err(()));
    }
    let (start_s, end_s) = spec.split_once('-')?;
    if total == 0 {
        return Some(Err(()));
    }
    if start_s.is_empty() {
        let suffix: usize = end_s.parse().ok()?;
        if suffix == 0 {
            return Some(Err(()));
        }
        let start = total.saturating_sub(suffix);
        return Some(Ok((start, total - 1)));
    }
    let start: usize = start_s.parse().ok()?;
    if start >= total {
        return Some(Err(()));
    }
    let end = if end_s.is_empty() {
        total - 1
    } else {
        let parsed: usize = end_s.parse().ok()?;
        if parsed < start {
            return Some(Err(()));
        }
        parsed.min(total - 1)
    };
    Some(Ok((start, end)))
}

async fn load_materialized_log(
    state: &AppState,
    log: &log::Model,
) -> Result<(Vec<u8>, Metadata), ApiError> {
    match state.logs.snapshot(&log.id, Path::new(&log.path)).await {
        Ok(snapshot) => Ok((snapshot.bytes, snapshot.metadata)),
        Err(local_err) => {
            if let Some(s3) = &state.s3
                && let Some(bytes) = s3
                    .get_object(&format!("logs/{}", log.id))
                    .await
                    .map_err(ApiError::Internal)?
            {
                let metadata = Metadata {
                    size: bytes.len() as u64,
                    cap: bytes.len().max(1024),
                    truncated: log.truncated,
                    closed: true,
                    timestamps: Vec::new(),
                };
                return Ok((bytes, metadata));
            }
            Err(local_err.into())
        }
    }
}

async fn whole_record(
    state: &AppState,
    log: log::Model,
    download_id: &str,
    query: LogQuery,
    headers: &HeaderMap,
    permit: OwnedSemaphorePermit,
) -> Result<Response, ApiError> {
    let range_header = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    if !query.has_transform() && range_header.is_none() {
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
                            (header::ACCEPT_RANGES, "bytes"),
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
        return Ok((
            [
                (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store"),
                (header::ACCEPT_RANGES, "bytes"),
            ],
            Body::from_stream(body),
        )
            .into_response());
    }

    let (bytes, metadata) = load_materialized_log(state, &log).await?;
    drop(permit);

    if let Some(needle) = &query.q {
        let lower = needle.to_ascii_lowercase();
        let all_lines = logstore::extract_lines(&bytes, &metadata);
        let mut matches: Vec<_> = all_lines
            .into_iter()
            .filter(|line| line.text.to_ascii_lowercase().contains(&lower))
            .collect();
        let total_matches = matches.len();
        let offset = query.offset.unwrap_or(0);
        let limit = query.limit.unwrap_or(500).clamp(1, 5000);
        matches = matches.into_iter().skip(offset).take(limit).collect();
        return Ok(Json(json!({
            "query": needle,
            "total_matches": total_matches,
            "offset": offset,
            "limit": limit,
            "matches": matches,
        }))
        .into_response());
    }

    let wants_lines = query.tail.is_some()
        || query.head.is_some()
        || query.offset.is_some()
        || query.limit.is_some()
        || query.timestamps.unwrap_or(false);
    if wants_lines {
        let show_ts = query.timestamps.unwrap_or(false);
        let lines = logstore::extract_lines(&bytes, &metadata);
        let total_lines = lines.len();
        let sliced: Vec<_> = if let Some(tail) = query.tail {
            let skip = total_lines.saturating_sub(tail);
            lines.into_iter().skip(skip).collect()
        } else if let Some(head) = query.head {
            lines.into_iter().take(head).collect()
        } else {
            let offset = query.offset.unwrap_or(0);
            let limit = query.limit.unwrap_or(total_lines);
            lines.into_iter().skip(offset).take(limit).collect()
        };
        let mut out = String::new();
        for item in &sliced {
            if show_ts && let Some(ts) = &item.timestamp {
                out.push_str(ts);
                out.push(' ');
            }
            out.push_str(&item.text);
            out.push('\n');
        }
        let mut response = (
            [
                (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            out,
        )
            .into_response();
        if let Ok(val) = HeaderValue::from_str(&total_lines.to_string()) {
            response.headers_mut().insert("x-total-lines", val);
        }
        if query.wants_download()
            && let Ok(disp) =
                HeaderValue::from_str(&format!("attachment; filename=\"{download_id}.log\""))
        {
            response
                .headers_mut()
                .insert(header::CONTENT_DISPOSITION, disp);
        }
        return Ok(response);
    }

    if let Some(raw_range) = range_header {
        let total = bytes.len();
        match parse_byte_range(&raw_range, total) {
            Some(Ok((start, end))) => {
                let slice = bytes[start..=end].to_vec();
                let content_range = format!("bytes {start}-{end}/{total}");
                let mut response = (
                    StatusCode::PARTIAL_CONTENT,
                    [
                        (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
                        (header::CACHE_CONTROL, "no-store"),
                        (header::ACCEPT_RANGES, "bytes"),
                    ],
                    slice,
                )
                    .into_response();
                if let Ok(val) = HeaderValue::from_str(&content_range) {
                    response.headers_mut().insert(header::CONTENT_RANGE, val);
                }
                return Ok(response);
            }
            Some(Err(())) => {
                let mut response = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
                if let Ok(val) = HeaderValue::from_str(&format!("bytes */{total}")) {
                    response.headers_mut().insert(header::CONTENT_RANGE, val);
                }
                return Ok(response);
            }
            None => {}
        }
    }

    let mut response = (
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::ACCEPT_RANGES, "bytes"),
        ],
        bytes,
    )
        .into_response();
    if query.wants_download()
        && let Ok(disp) =
            HeaderValue::from_str(&format!("attachment; filename=\"{download_id}.log\""))
    {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, disp);
    }
    Ok(response)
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
    super::load_visible_run(&state, &identity, &row.run_id).await?;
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
    super::load_visible_run(&state, &identity, &row.run_id).await?;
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
