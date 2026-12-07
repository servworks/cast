use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const VERSION: u32 = 3;
/// The frames a worker sends and accepts, answered to `verbs`.
pub const VERBS: [&str; 15] = [
    "verbs", "spec", "secrets", "context", "source", "base", "input", "cancel", "log", "event",
    "output", "emit", "artifact", "result", "reply",
];
pub const HEADER_LIMIT: usize = 64 * 1024;
pub const PAYLOAD_LIMIT: usize = 1024 * 1024;
pub const OUTPUT_BYTES: usize = 64 * 1024;
pub const EMIT_BYTES: usize = 64 * 1024;
pub const EMIT_COUNT: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Begin,
    End,
    Failed,
}

/// The log line that marks a `step.group` boundary.
pub fn marker(name: &str, phase: Phase, millis: u64) -> String {
    let seconds = millis as f64 / 1000.0;
    match phase {
        Phase::Begin => format!("[muros: begin {name}]\n"),
        Phase::End => format!("[muros: end {name} after {seconds:.1}s]\n"),
        Phase::Failed => format!("[muros: failed {name} after {seconds:.1}s]\n"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Frame {
    /// The first request of a session; the worker answers with a `Reply` listing [`VERBS`].
    Verbs {
        n: u64,
    },
    /// The fixed reply shape: `ok`, the request number and a list of return values.
    Reply {
        ok: bool,
        n: u64,
        result: Vec<serde_json::Value>,
    },
    Spec {
        version: u32,
        job: String,
        environment: String,
        timeout_seconds: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        inputs: Vec<Input>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        artifacts: Vec<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        lua: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        base: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache: Option<crate::server::core::jobs::Cache>,
    },
    Secrets,
    Context,
    Source,
    Base,
    Input,
    Cancel,
    Log,
    /// A `step.group` boundary; `millis` is the group's duration when it closes.
    Event {
        name: String,
        phase: Phase,
        #[serde(default)]
        millis: u64,
    },
    Output {
        key: String,
    },
    Emit {
        event: String,
    },
    Artifact {
        name: String,
    },
    Result {
        code: Option<i32>,
        error: Option<String>,
    },
}

/// One artifact of a needed job; `artifact` is `None` for the job's declared files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub job: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
}

impl Input {
    pub fn directory(&self) -> Result<std::path::PathBuf> {
        crate::server::core::repo_config::validate_recipe_name(&self.job)?;
        let mut path = std::path::Path::new(".muros/needs").join(&self.job);
        if let Some(name) = &self.artifact {
            crate::server::core::artifacts::validate_name(name)?;
            path.push(name);
        }
        Ok(path)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Need {
    pub status: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub outputs: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LuaJob {
    pub source: String,
    pub context: crate::server::core::recipes::RunContext,
    pub digest: String,
    pub system: String,
    #[serde(default)]
    pub limits: crate::server::core::recipes::Limits,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub needs: BTreeMap<String, Need>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub recipes: BTreeMap<String, serde_json::Value>,
}

pub fn validate_event(event: &str) -> Result<()> {
    ensure!(
        !event.is_empty()
            && event.len() <= 64
            && event.bytes().all(|byte| byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || b".-".contains(&byte)),
        "emit kind must match [a-z0-9.-]{{1,64}}"
    );
    Ok(())
}

pub fn validate_output(key: &str) -> Result<()> {
    crate::server::core::repo_config::validate_recipe_name(key)
        .with_context(|| format!("invalid output name {key:?}"))
}

pub fn json_payload(value: &impl Serialize, what: &str) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(bytes.len() <= PAYLOAD_LIMIT, "{what} exceeds 1 MiB");
    Ok(bytes)
}

pub async fn write(
    writer: &mut (impl AsyncWrite + Unpin),
    frame: &Frame,
    payload: &[u8],
) -> Result<()> {
    let header = serde_json::to_vec(frame)?;
    ensure!(
        header.len() <= HEADER_LIMIT,
        "job frame header exceeds 64 KiB"
    );
    ensure!(
        payload.len() <= PAYLOAD_LIMIT,
        "job frame payload exceeds 1 MiB"
    );
    writer.write_u32(header.len() as u32).await?;
    writer.write_all(&header).await?;
    writer.write_u32(payload.len() as u32).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read(reader: &mut (impl AsyncRead + Unpin)) -> Result<Option<(Frame, Vec<u8>)>> {
    Reader::new(reader).next().await
}

/// Reads frames without reading past the current one. A `next` dropped part way,
/// as a losing `select!` branch, keeps the bytes it read for the following call.
pub struct Reader<R> {
    inner: R,
    buffer: Vec<u8>,
}

impl<R: AsyncRead + Unpin> Reader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            buffer: Vec::new(),
        }
    }

    pub async fn next(&mut self) -> Result<Option<(Frame, Vec<u8>)>> {
        loop {
            let missing = self.missing()?;
            if missing == 0 {
                return self.take().map(Some);
            }
            let mut chunk = vec![0; missing.min(64 * 1024)];
            let count = self.inner.read(&mut chunk).await?;
            if count == 0 {
                ensure!(self.buffer.is_empty(), "truncated job frame");
                return Ok(None);
            }
            self.buffer.extend_from_slice(&chunk[..count]);
        }
    }

    /// Bytes still needed to complete the buffered frame.
    fn missing(&self) -> Result<usize> {
        let have = self.buffer.len();
        let Some(header) = length(&self.buffer, 0) else {
            return Ok(4 - have);
        };
        ensure!(header <= HEADER_LIMIT, "job frame header exceeds 64 KiB");
        let Some(payload) = length(&self.buffer, 4 + header) else {
            return Ok(8 + header - have);
        };
        ensure!(payload <= PAYLOAD_LIMIT, "job frame payload exceeds 1 MiB");
        Ok(8 + header + payload - have)
    }

    fn take(&mut self) -> Result<(Frame, Vec<u8>)> {
        let header = length(&self.buffer, 0).unwrap_or_default();
        let frame = serde_json::from_slice(&self.buffer[4..4 + header])
            .context("invalid job frame header")?;
        let payload = self.buffer.split_off(8 + header);
        self.buffer.clear();
        Ok((frame, payload))
    }
}

/// The big-endian length at `at`, once those four bytes are buffered.
fn length(buffer: &[u8], at: usize) -> Option<usize> {
    let bytes: [u8; 4] = buffer.get(at..at + 4)?.try_into().ok()?;
    Some(u32::from_be_bytes(bytes) as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_read_dropped_mid_frame_loses_no_bytes() -> Result<()> {
        let (mut client, server) = tokio::io::duplex(1024);
        let payload: Vec<u8> = (0..300_000u32).map(|index| index as u8).collect();
        let sent = payload.clone();
        let writer = tokio::spawn(async move {
            for _ in 0..3 {
                write(&mut client, &Frame::Log, &sent).await?;
            }
            anyhow::Ok(())
        });
        let mut reader = Reader::new(server);
        let (mut frames, mut dropped) = (0, 0);
        while frames < 3 {
            tokio::select! {
                frame = reader.next() => {
                    let (frame, bytes) = frame?.context("closed early")?;
                    assert!(matches!(frame, Frame::Log) && bytes == payload);
                    frames += 1;
                }
                () = tokio::task::yield_now() => dropped += 1,
            }
        }
        writer.await??;
        assert!(dropped > 100, "{dropped}");
        assert_eq!(reader.next().await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn frames_roundtrip_and_reject_oversized_parts() -> Result<()> {
        let (mut client, mut server) = tokio::io::duplex(4 * 1024 * 1024);
        let spec = Frame::Spec {
            version: VERSION,
            job: "test".into(),
            environment: "/nix/store/00000000000000000000000000000000-muros-env-test".into(),
            timeout_seconds: 60,
            inputs: Vec::new(),
            artifacts: Vec::new(),
            lua: false,
            base: false,
            cache: None,
        };
        write(&mut client, &spec, b"").await?;
        write(&mut client, &Frame::Log, b"bytes").await?;
        assert!(
            write(&mut client, &Frame::Log, &vec![0; PAYLOAD_LIMIT + 1])
                .await
                .is_err()
        );
        drop(client);
        assert_eq!(read(&mut server).await?, Some((spec, Vec::new())));
        assert_eq!(
            read(&mut server).await?,
            Some((Frame::Log, b"bytes".to_vec()))
        );
        assert_eq!(read(&mut server).await?, None);
        let (mut client, mut server) = tokio::io::duplex(1024);
        client.write_u32(HEADER_LIMIT as u32 + 1).await?;
        assert!(read(&mut server).await.is_err());
        Ok(())
    }
}
