use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const VERSION: u32 = 2;
pub const HEADER_LIMIT: usize = 64 * 1024;
pub const PAYLOAD_LIMIT: usize = 1024 * 1024;
pub const OUTPUT_BYTES: usize = 64 * 1024;
pub const EMIT_BYTES: usize = 64 * 1024;
pub const EMIT_COUNT: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Frame {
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
        cache: Option<crate::jobs::Cache>,
    },
    Secrets,
    Context,
    Source,
    Base,
    Input,
    Cancel,
    Log,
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
        crate::repo_config::validate_recipe_name(&self.job)?;
        let mut path = std::path::Path::new(".muros/needs").join(&self.job);
        if let Some(name) = &self.artifact {
            crate::artifacts::validate_name(name)?;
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
    pub context: crate::recipes::RunContext,
    pub digest: String,
    pub system: String,
    #[serde(default)]
    pub limits: crate::recipes::Limits,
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
    crate::repo_config::validate_recipe_name(key)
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
    let length = match reader.read_u32().await {
        Ok(length) => length as usize,
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(length <= HEADER_LIMIT, "job frame header exceeds 64 KiB");
    let mut header = vec![0; length];
    reader
        .read_exact(&mut header)
        .await
        .context("truncated job frame header")?;
    let frame = serde_json::from_slice(&header).context("invalid job frame header")?;
    let length = reader.read_u32().await.context("truncated job frame")? as usize;
    ensure!(length <= PAYLOAD_LIMIT, "job frame payload exceeds 1 MiB");
    let mut payload = vec![0; length];
    reader
        .read_exact(&mut payload)
        .await
        .context("truncated job frame payload")?;
    Ok(Some((frame, payload)))
}

#[cfg(test)]
mod tests {
    use super::*;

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
