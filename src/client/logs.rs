use std::io::Write;

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::Method;
use serde::Deserialize;

use crate::client::http::{Api, component};

/// Options controlling `cast log` retrieval and streaming.
#[derive(Default)]
pub struct LogOptions {
    pub follow: bool,
    pub eval: bool,
    pub tail: Option<usize>,
    pub head: Option<usize>,
    pub grep: Option<String>,
    pub timestamps: bool,
    pub download: Option<std::path::PathBuf>,
}

pub async fn execute(api: &Api, id: &str, opts: LogOptions) -> Result<()> {
    let path = format!(
        "{}/{}/log{}",
        if opts.eval { "runs" } else { "jobs" },
        component(id)?,
        if opts.follow { "/stream" } else { "" }
    );
    let mut query: Vec<(String, String)> = Vec::new();
    if !opts.follow {
        if let Some(tail) = opts.tail {
            query.push(("tail".into(), tail.to_string()));
        }
        if let Some(head) = opts.head {
            query.push(("head".into(), head.to_string()));
        }
        if let Some(ref q) = opts.grep {
            query.push(("q".into(), q.clone()));
        }
        if opts.timestamps {
            query.push(("timestamps".into(), "true".into()));
        }
        if opts.download.is_some() {
            query.push(("download".into(), "1".into()));
        }
    }
    let query_refs: Vec<(&str, &str)> = query
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let mut response = api
        .response(Method::GET, &path, &query_refs, None, true)
        .await?;
    if !opts.follow {
        let mut sink: Box<dyn Write> = match &opts.download {
            Some(file_path) => Box::new(std::fs::File::create(file_path)?),
            None => Box::new(std::io::stdout().lock()),
        };
        while let Some(chunk) = response.chunk().await? {
            sink.write_all(&chunk)?;
            sink.flush()?;
        }
        return Ok(());
    }
    let mut stdout = std::io::stdout().lock();
    stream_response(response, &mut stdout).await
}

pub async fn stream_job(api: &Api, id: &str, to_stderr: bool) -> Result<()> {
    let path = format!("jobs/{}/log/stream", component(id)?);
    let response = api.response(Method::GET, &path, &[], None, true).await?;
    if to_stderr {
        let mut stderr = std::io::stderr();
        stream_response(response, &mut stderr).await
    } else {
        let mut stdout = std::io::stdout();
        stream_response(response, &mut stdout).await
    }
}

async fn stream_response(mut response: reqwest::Response, output: &mut impl Write) -> Result<()> {
    ensure!(
        response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.split(';').next() == Some("text/event-stream")),
        "server did not return an event stream"
    );
    let mut decoder = Decoder::default();
    let mut cursor = Cursor::default();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("log stream disconnected; retrieve the stored log")?
    {
        for byte in chunk {
            if let Some(event) = decoder.push(byte)? {
                if cursor.event(event, output)? {
                    return Ok(());
                }
                output.flush()?;
            }
        }
    }
    anyhow::bail!("log stream ended before completion; retrieve the stored log")
}

#[derive(Default)]
struct Event {
    kind: String,
    data: String,
    id: Option<String>,
}

#[derive(Default)]
struct Decoder {
    line: Vec<u8>,
    event: Event,
    cr: bool,
    started: bool,
    bytes: usize,
}

impl Decoder {
    fn push(&mut self, byte: u8) -> Result<Option<Event>> {
        const LIMIT: usize = 1024 * 1024;
        let previous_cr = std::mem::replace(&mut self.cr, byte == b'\r');
        if previous_cr && byte == b'\n' {
            return Ok(None);
        }
        self.bytes += 1;
        ensure!(self.bytes <= LIMIT, "log event exceeds 1 MiB");
        if byte != b'\r' && byte != b'\n' {
            ensure!(
                self.line.len() + self.event.data.len() < LIMIT,
                "log event exceeds 1 MiB"
            );
            self.line.push(byte);
            return Ok(None);
        }
        let line = std::mem::take(&mut self.line);
        let line = std::str::from_utf8(&line).context("invalid event stream UTF-8")?;
        let line = if !std::mem::replace(&mut self.started, true) {
            line.trim_start_matches('\u{feff}')
        } else {
            line
        };
        if line.is_empty() {
            self.bytes = 0;
            let mut event = std::mem::take(&mut self.event);
            if event.data.is_empty() {
                return Ok(None);
            }
            event.data.pop();
            return Ok(Some(event));
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => self.event.kind = value.into(),
            "data" => {
                self.event.data.push_str(value);
                self.event.data.push('\n');
            }
            "id" if !value.contains('\0') => self.event.id = Some(value.into()),
            _ => {}
        }
        Ok(None)
    }
}

#[derive(Deserialize)]
struct Reset {
    offset: u64,
    truncated: bool,
}

struct Snapshot {
    end: u64,
    received: u64,
    truncated: bool,
}

#[derive(Default)]
struct Cursor {
    position: u64,
    initialized: bool,
    snapshot: Option<Snapshot>,
}

impl Cursor {
    fn finish_snapshot(&mut self) -> Result<()> {
        if let Some(snapshot) = self.snapshot.take() {
            ensure!(
                snapshot.truncated || snapshot.received == snapshot.end,
                "incomplete log snapshot"
            );
            self.position = snapshot.end;
        }
        Ok(())
    }

    fn event(&mut self, event: Event, output: &mut impl Write) -> Result<bool> {
        match event.kind.as_str() {
            "reset" => {
                let reset: Reset = serde_json::from_str(&event.data)?;
                ensure!(
                    !self.initialized || !reset.truncated,
                    "log retention gap during follow; retrieve the stored log"
                );
                ensure!(
                    reset.offset >= self.position,
                    "log was replaced during follow"
                );
                if reset.truncated {
                    eprintln!("cast: stored log is truncated");
                }
                self.initialized = true;
                self.snapshot = Some(Snapshot {
                    end: reset.offset,
                    received: 0,
                    truncated: reset.truncated,
                });
            }
            "data" => {
                ensure!(self.initialized, "log data arrived before reset");
                let bytes = STANDARD.decode(event.data)?;
                if let Some(id) = event.id {
                    self.finish_snapshot()?;
                    let end: u64 = id.parse().context("invalid log byte offset")?;
                    let start = end
                        .checked_sub(bytes.len() as u64)
                        .context("invalid log byte range")?;
                    self.write(start, end, &bytes, output)?;
                } else {
                    let snapshot = self
                        .snapshot
                        .as_mut()
                        .context("log data is missing its offset")?;
                    let start = snapshot.received;
                    snapshot.received = start
                        .checked_add(bytes.len() as u64)
                        .context("log byte offset overflow")?;
                    if snapshot.truncated {
                        output.write_all(&bytes)?;
                    } else {
                        let end = snapshot.received;
                        ensure!(end <= snapshot.end, "log snapshot exceeds its byte range");
                        self.write(start, end, &bytes, output)?;
                    }
                }
            }
            "error" => anyhow::bail!("log stream ended incompletely: {}", event.data),
            "done" => {
                ensure!(self.initialized, "log completed without a snapshot");
                self.finish_snapshot()?;
                output.flush()?;
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }

    fn write(&mut self, start: u64, end: u64, bytes: &[u8], output: &mut impl Write) -> Result<()> {
        ensure!(start <= self.position, "log byte gap during follow");
        if end > self.position {
            output.write_all(&bytes[(self.position - start) as usize..])?;
            self.position = end;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(bytes: &[u8], cursor: &mut Cursor, output: &mut Vec<u8>) -> Result<bool> {
        let mut decoder = Decoder::default();
        let mut done = false;
        for byte in bytes {
            if let Some(event) = decoder.push(*byte)? {
                done |= cursor.event(event, output)?;
            }
        }
        Ok(done)
    }

    #[test]
    fn fragmented_events_preserve_bytes_and_deduplicate_reset_snapshots() -> Result<()> {
        let mut cursor = Cursor::default();
        let mut output = Vec::new();
        assert!(decode(b"\xef\xbb\xbf: hi\r\nevent: reset\r\ndata: {\"offset\":2,\"truncated\":false}\r\n\r\nevent: data\rdata: AP8=\r\revent: reset\ndata: {\"offset\":3,\"truncated\":false}\n\nevent: data\ndata: AP94\n\nevent: data\nid: 4\ndata: eQ==\n\nevent: done\ndata: {}\n\n", &mut cursor, &mut output)?);
        assert_eq!(output, b"\0\xffxy");
        Ok(())
    }

    #[test]
    fn incomplete_gapped_and_truncated_resets_never_report_success() -> Result<()> {
        for wire in [
            "event: data\ndata: YQ==\n\n",
            "event: reset\ndata: {\"offset\":1,\"truncated\":false}\n\nevent: done\ndata: {}\n\n",
            "event: reset\ndata: {\"offset\":0,\"truncated\":false}\n\nevent: data\nid: 2\ndata: YQ==\n\n",
            "event: reset\ndata: {\"offset\":0,\"truncated\":false}\n\nevent: reset\ndata: {\"offset\":9,\"truncated\":true}\n\n",
            "event: reset\ndata: {\"offset\":0,\"truncated\":false}\n\nevent: error\ndata: {\"error\":\"lost\"}\n\n",
        ] {
            assert!(decode(wire.as_bytes(), &mut Cursor::default(), &mut Vec::new()).is_err());
        }
        let mut decoder = Decoder::default();
        for _ in 0..1024 * 1024 {
            decoder.push(b'x')?;
        }
        assert!(decoder.push(b'x').is_err());
        Ok(())
    }
}
