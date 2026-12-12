use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};

use crate::server::core::logstore::{Metadata, Plan, Writer};
use anyhow::{Context, Result};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, sea_query::Expr};
use tokio::sync::broadcast;

use crate::server::{AppState, database::entities::log};

async fn save_metadata(state: &AppState, id: &str, metadata: Metadata) -> Result<()> {
    log::Entity::update_many()
        .col_expr(
            log::Column::Size,
            Expr::value(metadata.size.min(i64::MAX as u64) as i64),
        )
        .col_expr(log::Column::Truncated, Expr::value(metadata.truncated))
        .filter(log::Column::Id.eq(id))
        .exec(&state.db)
        .await?;
    Ok(())
}

async fn mirror_log_to_s3(state: &AppState, id: &str, path: &Path) {
    let Some(s3) = &state.s3 else {
        return;
    };
    match state.logs.snapshot(id, path).await {
        Ok(snapshot) => {
            if let Err(error) = s3
                .put_object(
                    &format!("logs/{id}"),
                    snapshot.bytes,
                    "text/plain; charset=utf-8",
                )
                .await
            {
                tracing::warn!(log = id, %error, "mirroring log to S3 failed");
            }
        }
        Err(error) => {
            tracing::warn!(log = id, %error, "reading log snapshot for S3 mirror failed");
        }
    }
}

pub async fn finish(state: &AppState, id: &str, capture: &Arc<LiveLog>) -> Result<()> {
    let metadata = capture.close().await?;
    save_metadata(state, id, metadata).await?;
    if state.s3.is_some()
        && let Some(record) = log::Entity::find_by_id(id).one(&state.db).await?
    {
        mirror_log_to_s3(state, id, Path::new(&record.path)).await;
    }
    Ok(())
}

pub async fn recover(state: &AppState, id: &str) -> Result<()> {
    if let Some(live) = state.logs.live(id)? {
        match finish(state, id, &live).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                let _ = live.events.send(Event::Closed);
                tracing::warn!(log = id, %error, "closing interrupted live log failed");
            }
        }
    }
    if let Some(record) = log::Entity::find_by_id(id).one(&state.db).await? {
        let log_path = PathBuf::from(&record.path);
        let seal_path = log_path.clone();
        let sealed =
            tokio::task::spawn_blocking(move || crate::server::core::logstore::seal(&seal_path))
                .await?;
        match sealed {
            Ok(metadata) => {
                save_metadata(state, id, metadata).await?;
                mirror_log_to_s3(state, id, &log_path).await;
            }
            Err(error) => tracing::warn!(log = id, %error, "sealing interrupted log failed"),
        }
    }
    Ok(())
}

#[derive(Clone)]
pub enum Event {
    Bytes { offset: u64, bytes: Arc<Vec<u8>> },
    Closed,
}

pub struct Snapshot {
    pub bytes: Vec<u8>,
    pub metadata: Metadata,
}

pub struct LiveLog {
    writer: Mutex<Writer>,
    events: broadcast::Sender<Event>,
}

impl LiveLog {
    async fn with<T: Send + 'static>(
        self: &Arc<Self>,
        f: impl FnOnce(&mut Writer, &broadcast::Sender<Event>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let log = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut writer = log
                .writer
                .lock()
                .map_err(|_| anyhow::anyhow!("log writer panicked"))?;
            f(&mut writer, &log.events)
        })
        .await?
    }

    pub async fn append(self: &Arc<Self>, bytes: Vec<u8>) -> Result<()> {
        self.with(move |writer, events| {
            writer.append(&bytes)?;
            let _ = events.send(Event::Bytes {
                offset: writer.metadata().size,
                bytes: Arc::new(bytes),
            });
            Ok(())
        })
        .await
    }

    pub async fn flush(self: &Arc<Self>) -> Result<()> {
        self.with(|writer, _| writer.flush()).await
    }

    pub async fn plan(self: &Arc<Self>) -> Result<(Plan, broadcast::Receiver<Event>)> {
        self.with(|writer, events| {
            let receiver = events.subscribe();
            Ok((writer.plan()?, receiver))
        })
        .await
    }

    pub async fn subscribe(self: &Arc<Self>) -> Result<(Snapshot, broadcast::Receiver<Event>)> {
        let (plan, receiver) = self.plan().await?;
        Ok((materialize(plan).await?, receiver))
    }

    pub async fn close(self: &Arc<Self>) -> Result<Metadata> {
        self.with(|writer, events| {
            let metadata = writer.close()?;
            let _ = events.send(Event::Closed);
            Ok(metadata)
        })
        .await
    }
}

#[derive(Default)]
pub struct Hub {
    entries: Mutex<HashMap<String, Weak<LiveLog>>>,
}

impl Hub {
    pub async fn create(&self, id: &str, path: PathBuf, cap: usize) -> Result<Arc<LiveLog>> {
        let writer = tokio::task::spawn_blocking(move || Writer::create(&path, cap)).await??;
        let (events, _) = broadcast::channel(128);
        let log = Arc::new(LiveLog {
            writer: Mutex::new(writer),
            events,
        });
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("log registry panicked"))?;
        entries.retain(|_, entry| entry.strong_count() > 0);
        entries.insert(id.into(), Arc::downgrade(&log));
        Ok(log)
    }

    pub fn live(&self, id: &str) -> Result<Option<Arc<LiveLog>>> {
        Ok(self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("log registry panicked"))?
            .get(id)
            .and_then(Weak::upgrade))
    }

    pub async fn plan(
        &self,
        id: &str,
        path: &Path,
    ) -> Result<(Plan, Option<broadcast::Receiver<Event>>)> {
        if let Some(log) = self.live(id)? {
            let (plan, receiver) = log.plan().await?;
            return Ok((plan, Some(receiver)));
        }
        let path = path.to_owned();
        let plan = tokio::task::spawn_blocking(move || {
            crate::server::core::logstore::plan(&path).context("reading stored log")
        })
        .await??;
        Ok((plan, None))
    }

    pub async fn snapshot(&self, id: &str, path: &Path) -> Result<Snapshot> {
        materialize(self.plan(id, path).await?.0).await
    }
}

async fn materialize(plan: Plan) -> Result<Snapshot> {
    let metadata = plan.metadata.clone();
    let bytes = tokio::task::spawn_blocking(move || plan.read_all()).await??;
    Ok(Snapshot { bytes, metadata })
}

pub fn chunks(plan: Plan) -> tokio::sync::mpsc::Receiver<Result<Vec<u8>>> {
    let (sender, receiver) = tokio::sync::mpsc::channel(2);
    tokio::task::spawn_blocking(move || {
        for chunk in plan.reader() {
            if sender.blocking_send(chunk).is_err() {
                break;
            }
        }
    });
    receiver
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn snapshots_and_subscriptions_have_no_overlap_and_signal_lag() -> Result<()> {
        let root = tempfile::tempdir()?;
        let hub = Hub::default();
        let log = hub.create("id", root.path().join("id"), 1024).await?;
        log.append(b"before".to_vec()).await?;
        let (snapshot, mut receiver) = log.subscribe().await?;
        assert_eq!(snapshot.bytes, b"before");
        assert_eq!(snapshot.metadata.size, 6);
        log.append(b"after".to_vec()).await?;
        match receiver.recv().await? {
            Event::Bytes { offset, bytes } => {
                assert_eq!(offset, 11);
                assert_eq!(bytes.as_slice(), b"after");
            }
            _ => panic!("missing append"),
        }
        for _ in 0..150 {
            log.append(vec![b'.']).await?;
        }
        assert!(matches!(
            receiver.recv().await,
            Err(broadcast::error::RecvError::Lagged(_))
        ));
        let (snapshot, mut receiver) = log.subscribe().await?;
        assert_eq!(snapshot.metadata.size, 161);
        assert_eq!(snapshot.bytes.len(), 161);
        log.close().await?;
        assert!(matches!(receiver.recv().await?, Event::Closed));
        drop(log);
        assert!(hub.live("id")?.is_none());
        assert!(
            hub.snapshot("id", &root.path().join("id"))
                .await?
                .metadata
                .closed
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "decodes 64 MiB several times; run oslo make test-logs"]
    async fn reading_a_64_mib_log_does_not_hold_up_appends() -> Result<()> {
        let root = tempfile::tempdir()?;
        let hub = Hub::default();
        let log = hub
            .create("big", root.path().join("big"), 128 * 1024 * 1024)
            .await?;
        let line: Vec<u8> = (0..1024 * 1024).map(|n| b'a' + (n % 26) as u8).collect();
        for _ in 0..64 {
            log.append(line.clone()).await?;
        }
        log.flush().await?;
        let started = std::time::Instant::now();
        log.append(b"warm\n".to_vec()).await?;
        let idle = started.elapsed();
        let readers: Vec<_> = (0..3)
            .map(|_| {
                let log = log.clone();
                tokio::spawn(async move {
                    log.subscribe()
                        .await
                        .map(|(snapshot, _)| snapshot.bytes.len())
                })
            })
            .collect();
        let mut slowest = std::time::Duration::ZERO;
        for _ in 0..50 {
            let started = std::time::Instant::now();
            log.append(b"appended while reading\n".to_vec()).await?;
            slowest = slowest.max(started.elapsed());
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        for reader in readers {
            assert!(reader.await?? >= 64 * 1024 * 1024);
        }
        assert!(
            slowest < std::time::Duration::from_millis(250) + idle * 10,
            "an append waited {slowest:?} while readers decoded the log"
        );
        Ok(())
    }
}
