use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{io::AsyncReadExt, net::UnixListener, sync::mpsc, task::JoinHandle};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Dispatch,
    Execution,
    UnattributedExecution,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Observation {
    pub activity: u64,
    pub parent: u64,
    pub derivation: String,
    pub kind: Kind,
    pub endpoint: Option<String>,
    pub dispatch_activity: Option<u64>,
}

#[derive(Default)]
pub struct Tracker {
    dispatches: BTreeMap<u64, (String, String)>,
    count: usize,
}

impl Tracker {
    pub fn consume(&mut self, bytes: &[u8]) -> Result<Option<Observation>> {
        let row: Value = serde_json::from_slice(bytes).context("invalid Nix activity record")?;
        if row["action"] == "stop" {
            self.dispatches
                .remove(&row["id"].as_u64().context("invalid Nix activity ID")?);
            return Ok(None);
        }
        if row["action"] != "start" || row["type"] != 105 {
            return Ok(None);
        }
        self.count += 1;
        ensure!(self.count <= 100_000, "Nix build activity limit exceeded");
        let activity = row["id"].as_u64().context("invalid Nix activity ID")?;
        let parent = row["parent"]
            .as_u64()
            .context("invalid Nix activity parent")?;
        let derivation = row["fields"][0]
            .as_str()
            .context("missing Nix build derivation")?
            .to_owned();
        crate::server::core::eval::validate_store_path(&derivation)?;
        ensure!(
            derivation.ends_with(".drv"),
            "Nix activity does not name a derivation"
        );
        let reported = row["fields"][1]
            .as_str()
            .context("missing Nix build machine")?;
        ensure!(
            reported.len() <= 8192 && !reported.chars().any(char::is_control),
            "invalid Nix build machine"
        );
        let (kind, endpoint, dispatch_activity) = if reported.is_empty() {
            let mut matches = self
                .dispatches
                .iter()
                .filter(|(_, (drv, _))| drv == &derivation);
            match (matches.next(), matches.next()) {
                (Some((id, (_, endpoint))), None) => {
                    (Kind::Execution, Some(endpoint.clone()), Some(*id))
                }
                _ => (Kind::UnattributedExecution, None, None),
            }
        } else {
            ensure!(
                self.dispatches.len() < 16_384,
                "too many concurrent Nix dispatches"
            );
            ensure!(
                self.dispatches
                    .insert(activity, (derivation.clone(), reported.into()))
                    .is_none(),
                "duplicate Nix dispatch activity"
            );
            (Kind::Dispatch, Some(reported.into()), Some(activity))
        };
        Ok(Some(Observation {
            activity,
            parent,
            derivation,
            kind,
            endpoint,
            dispatch_activity,
        }))
    }
}

pub struct Observer {
    directory: tempfile::TempDir,
    listener: UnixListener,
}

pub struct Collection(JoinHandle<Result<()>>);
impl Collection {
    pub async fn result(&mut self) -> Result<()> {
        (&mut self.0).await.context("Nix observer task failed")?
    }
}
impl Drop for Collection {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Observer {
    pub fn new() -> Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("muros-events-")
            .tempdir_in("/tmp")?;
        let listener = UnixListener::bind(directory.path().join("activity"))?;
        Ok(Self {
            directory,
            listener,
        })
    }

    pub fn path(&self) -> std::path::PathBuf {
        self.directory.path().join("activity")
    }

    pub fn start(self, pid: u32, sender: mpsc::Sender<Observation>) -> Collection {
        Collection(tokio::spawn(async move {
            let (mut stream, _) = self.listener.accept().await?;
            ensure!(
                stream.peer_cred()?.pid() == Some(pid as i32),
                "Nix activity producer identity mismatch"
            );
            let mut tracker = Tracker::default();
            let mut framing = Framing::default();
            let mut bytes = [0; 8192];
            loop {
                let count = stream.read(&mut bytes).await?;
                if count == 0 {
                    ensure!(framing.empty(), "incomplete Nix activity record");
                    break;
                }
                for record in framing.push(&bytes[..count])? {
                    if let Some(event) = tracker.consume(&record)? {
                        sender
                            .send(event)
                            .await
                            .context("Nix observation receiver closed")?;
                    }
                }
            }
            drop(self);
            Ok(())
        }))
    }
}

#[derive(Default)]
struct Framing {
    line: Vec<u8>,
    ignored: bool,
}

impl Framing {
    fn empty(&self) -> bool {
        self.line.is_empty() && !self.ignored
    }

    fn push(&mut self, bytes: &[u8]) -> Result<Vec<Vec<u8>>> {
        let mut result = Vec::new();
        for part in bytes.split_inclusive(|byte| *byte == b'\n') {
            if !self.ignored {
                self.line.extend_from_slice(part);
                if self.line.starts_with(b"{\"action\":\"msg\",")
                    || self.line.starts_with(b"{\"action\":\"result\",")
                {
                    self.ignored = true;
                    self.line.clear();
                } else {
                    ensure!(
                        self.line.len() <= 65536,
                        "Nix activity record exceeds 64 KiB"
                    );
                }
            }
            if part.ends_with(b"\n") {
                if !self.ignored {
                    result.push(std::mem::take(&mut self.line));
                }
                self.ignored = false;
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DRV: &str = "/nix/store/00000000000000000000000000000000-proof.drv";

    fn activity(id: u64, endpoint: &str) -> Vec<u8> {
        serde_json::to_vec(
            &json!({"action":"start","id":id,"parent":9,"type":105,"fields":[DRV,endpoint,1,1]}),
        )
        .unwrap()
    }

    #[test]
    fn execution_requires_one_active_same_derivation_dispatch_not_a_parent_guess() -> Result<()> {
        let mut tracker = Tracker::default();
        assert_eq!(
            tracker.consume(&activity(1, ""))?.unwrap().kind,
            Kind::UnattributedExecution
        );
        let dispatch = tracker.consume(&activity(2, "ssh-ng://builder"))?.unwrap();
        assert_eq!(dispatch.kind, Kind::Dispatch);
        let execution = tracker.consume(&activity(3, ""))?.unwrap();
        assert_eq!(execution.kind, Kind::Execution);
        assert_eq!(execution.dispatch_activity, Some(2));
        assert_eq!(execution.parent, 9);
        tracker.consume(&activity(4, "ssh-ng://other"))?;
        assert_eq!(
            tracker.consume(&activity(5, ""))?.unwrap().kind,
            Kind::UnattributedExecution
        );
        tracker.consume(br#"{"action":"stop","id":4}"#)?;
        assert_eq!(
            tracker
                .consume(&activity(6, ""))?
                .unwrap()
                .endpoint
                .as_deref(),
            Some("ssh-ng://builder")
        );
        tracker.consume(br#"{"action":"stop","id":2}"#)?;
        assert_eq!(
            tracker.consume(&activity(7, ""))?.unwrap().kind,
            Kind::UnattributedExecution
        );
        Ok(())
    }

    #[test]
    fn untrusted_log_payloads_cannot_create_execution_records_or_unbounded_buffers() -> Result<()> {
        let spoof = String::from_utf8(activity(9, "ssh-ng://forbidden"))?;
        let mut bytes = serde_json::to_vec(
            &json!({"action":"result","id":1,"type":101,"fields":[format!("{}{}", "x".repeat(2 * 1024 * 1024), spoof)]}),
        )?;
        bytes.push(b'\n');
        let mut framing = Framing::default();
        for chunk in bytes.chunks(8192) {
            assert!(framing.push(chunk)?.is_empty());
            assert!(framing.line.len() <= 8192);
        }
        assert!(framing.empty());
        let mut tracker = Tracker::default();
        assert!(
            tracker
                .consume(br#"{"action":"msg","msg":"fake build on forbidden"}"#)?
                .is_none()
        );
        assert!(Framing::default().push(&vec![b'x'; 65537]).is_err());
        Ok(())
    }

    #[test]
    fn framing_preserves_fragmented_records_and_rejects_malformed_activity() -> Result<()> {
        let mut framing = Framing::default();
        let mut record = activity(1, "ssh-ng://builder");
        record.push(b'\n');
        let mut output = Vec::new();
        for chunk in record.chunks(3) {
            output.extend(framing.push(chunk)?);
        }
        assert_eq!(output, vec![record]);
        assert!(framing.empty());
        assert!(
            Tracker::default()
                .consume(br#"{"action":"start","type":105}"#)
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn socket_requires_the_expected_process_and_complete_records() -> Result<()> {
        use tokio::{io::AsyncWriteExt, net::UnixStream};
        for (pid, truncated, accepted) in [
            (std::process::id(), false, true),
            (std::process::id().wrapping_add(1), false, false),
            (std::process::id(), true, false),
        ] {
            let observer = Observer::new()?;
            let path = observer.path();
            let (tx, mut rx) = mpsc::channel(2);
            let mut stream = UnixStream::connect(&path).await?;
            let mut record = activity(1, "ssh-ng://builder");
            if !truncated {
                record.push(b'\n');
            }
            stream.write_all(&record).await?;
            stream.shutdown().await?;
            let mut collection = observer.start(pid, tx);
            let result =
                tokio::time::timeout(std::time::Duration::from_secs(2), collection.result())
                    .await?;
            assert_eq!(result.is_ok(), accepted, "{result:?}");
            assert_eq!(rx.recv().await.is_some(), accepted);
            assert!(!path.exists());
        }
        Ok(())
    }

    #[tokio::test]
    async fn aborting_a_missing_producer_releases_the_listener_and_directory() -> Result<()> {
        let observer = Observer::new()?;
        let path = observer.path();
        let (tx, mut rx) = mpsc::channel(1);
        let collection = observer.start(std::process::id(), tx);
        drop(collection);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv(),)
                .await?
                .is_none()
        );
        assert!(!path.exists());
        Ok(())
    }
}
