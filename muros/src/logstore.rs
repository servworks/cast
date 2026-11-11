use std::{
    collections::VecDeque,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

pub const FRAME_BYTES: usize = 64 * 1024;
pub const TRUNCATION: &[u8] = b"\n[muros: log truncated; middle bytes omitted]\n";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Metadata {
    pub size: u64,
    pub cap: usize,
    pub truncated: bool,
    pub closed: bool,
}

pub struct Writer {
    path: PathBuf,
    metadata: Metadata,
    pending: Vec<u8>,
    head: usize,
    tail: VecDeque<(PathBuf, usize)>,
    tail_size: usize,
    sequence: u64,
}

pub fn seal(path: &Path) -> Result<Metadata> {
    let (mut metadata, _) = read(path)?;
    metadata.closed = true;
    atomic_write(&path.join("meta.json"), &serde_json::to_vec(&metadata)?)?;
    Ok(metadata)
}

fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path.parent().context("log path has no parent")?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(data)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path)?;
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

fn frame(path: &Path, bytes: &[u8]) -> Result<()> {
    atomic_write(path, &zstd::stream::encode_all(bytes, 3)?)
}

fn decode(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    zstd::stream::read::Decoder::new(fs::File::open(path)?)?
        .take(FRAME_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= FRAME_BYTES, "log frame exceeds limit");
    Ok(bytes)
}

impl Writer {
    pub fn create(path: &Path, cap: usize) -> Result<Self> {
        ensure!(cap >= 1024, "log cap must be at least 1 KiB");
        fs::create_dir(path)?;
        let writer = Self {
            path: path.into(),
            metadata: Metadata {
                size: 0,
                cap,
                truncated: false,
                closed: false,
            },
            pending: Vec::new(),
            head: 0,
            tail: VecDeque::new(),
            tail_size: 0,
            sequence: 0,
        };
        writer.save_metadata()?;
        Ok(writer)
    }

    pub fn metadata(&self) -> Metadata {
        let mut metadata = self.metadata.clone();
        metadata.truncated |= metadata.size > metadata.cap as u64;
        metadata
    }

    fn save_metadata(&self) -> Result<()> {
        atomic_write(
            &self.path.join("meta.json"),
            &serde_json::to_vec(&self.metadata)?,
        )
    }

    pub fn append(&mut self, mut bytes: &[u8]) -> Result<()> {
        ensure!(!self.metadata.closed, "log is closed");
        let batch = FRAME_BYTES.min(self.metadata.cap / 2);
        while !bytes.is_empty() {
            let count = bytes.len().min(batch - self.pending.len());
            self.pending.extend_from_slice(&bytes[..count]);
            self.metadata.size = self.metadata.size.saturating_add(count as u64);
            bytes = &bytes[count..];
            if self.pending.len() == batch {
                self.flush()?;
            }
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let bytes = std::mem::take(&mut self.pending);
        let head = bytes
            .len()
            .min((self.metadata.cap / 2).saturating_sub(self.head));
        if head > 0 {
            let path = self.path.join(format!("h-{:020}.zst", self.sequence));
            frame(&path, &bytes[..head])?;
            self.sequence += 1;
            self.head += head;
        }
        if head < bytes.len() {
            let path = self.path.join(format!("t-{:020}.zst", self.sequence));
            frame(&path, &bytes[head..])?;
            self.sequence += 1;
            let length = bytes.len() - head;
            self.tail.push_back((path, length));
            self.tail_size += length;
            let limit = self.metadata.cap - self.metadata.cap / 2;
            if self.tail_size > limit && !self.metadata.truncated {
                self.metadata.truncated = true;
                self.save_metadata()?;
            }
            while self.tail_size > limit {
                let excess = self.tail_size - limit;
                let (path, length) = self.tail.pop_front().context("log tail is empty")?;
                if length <= excess {
                    fs::remove_file(path)?;
                    self.tail_size -= length;
                } else {
                    let bytes = decode(&path)?;
                    frame(&path, &bytes[excess..])?;
                    self.tail.push_front((path, length - excess));
                    self.tail_size -= excess;
                }
                self.metadata.truncated = true;
            }
        }
        self.save_metadata()
    }

    pub fn snapshot(&mut self) -> Result<Vec<u8>> {
        let (_, mut bytes) = read(&self.path)?;
        bytes.extend_from_slice(&self.pending);
        if self.metadata().truncated {
            let tail = bytes.split_off(bytes.len() - (self.metadata.cap - self.metadata.cap / 2));
            bytes.truncate(self.metadata.cap / 2);
            bytes.extend_from_slice(TRUNCATION);
            bytes.extend(tail);
        }
        Ok(bytes)
    }

    pub fn close(&mut self) -> Result<Metadata> {
        self.flush()?;
        self.metadata.closed = true;
        self.save_metadata()?;
        Ok(self.metadata())
    }
}

pub fn read(path: &Path) -> Result<(Metadata, Vec<u8>)> {
    let metadata: Metadata = serde_json::from_slice(&fs::read(path.join("meta.json"))?)?;
    ensure!(metadata.cap >= 1024, "invalid log cap");
    let mut paths = fs::read_dir(path)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()?;
    paths.sort();
    let mut head = Vec::new();
    let mut tail = VecDeque::new();
    let mut dropped = metadata.truncated;
    for path in paths {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.is_ascii()
            || name.len() != 26
            || !name.ends_with(".zst")
            || !name[2..22].bytes().all(|byte| byte.is_ascii_digit())
        {
            continue;
        }
        if name.starts_with("h-") {
            let bytes = decode(&path)?;
            head.extend_from_slice(
                &bytes[..bytes
                    .len()
                    .min((metadata.cap / 2).saturating_sub(head.len()))],
            );
        } else if name.starts_with("t-") {
            tail.extend(decode(&path)?);
            let excess = tail.len().saturating_sub(metadata.cap - metadata.cap / 2);
            if excess > 0 {
                dropped = true;
                tail.drain(..excess);
            }
        }
    }
    if dropped {
        head.extend_from_slice(TRUNCATION);
    }
    head.extend(tail);
    Ok((metadata, head))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_frames_preserve_exact_head_and_tail_after_reopen() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("log");
        let mut writer = Writer::create(&path, 1024)?;
        let bytes: Vec<_> = (0..12003).map(|n| (n % 251) as u8).collect();
        for chunk in bytes.chunks(317) {
            writer.append(chunk)?;
            writer.flush()?;
        }
        let snapshot = writer.snapshot()?;
        let metadata = writer.close()?;
        assert!(metadata.truncated && metadata.closed);
        assert_eq!(metadata.size, bytes.len() as u64);
        assert_eq!(snapshot, read(&path)?.1);
        assert_eq!(&snapshot[..512], &bytes[..512]);
        assert_eq!(
            &snapshot[snapshot.len() - 512..],
            &bytes[bytes.len() - 512..]
        );
        assert_eq!(snapshot.len(), 1024 + TRUNCATION.len());
        assert!(fs::read_dir(path)?.count() < 10);
        assert!(writer.append(b"late").is_err());
        Ok(())
    }

    #[test]
    fn flush_persists_complete_independent_frames() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("log");
        let mut writer = Writer::create(&path, 4096)?;
        writer.append(b"first")?;
        writer.flush()?;
        let old = fs::read(path.join("h-00000000000000000000.zst"))?;
        writer.append(b"second")?;
        writer.flush()?;
        assert_eq!(old, fs::read(path.join("h-00000000000000000000.zst"))?);
        assert_eq!(zstd::stream::decode_all(old.as_slice())?, b"first");
        drop(writer);
        let (metadata, bytes) = read(&path)?;
        assert!(!metadata.closed);
        assert_eq!(bytes, b"firstsecond");
        assert!(seal(&path)?.closed);
        let (metadata, recovered) = read(&path)?;
        assert!(metadata.closed);
        assert_eq!(metadata.size, 11);
        assert_eq!(recovered, bytes);
        Ok(())
    }

    #[test]
    fn live_snapshots_do_not_force_disk_frames_and_still_enforce_the_cap() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("log");
        let mut writer = Writer::create(&path, 1024)?;
        writer.append(b"pending")?;
        assert_eq!(writer.snapshot()?, b"pending");
        assert_eq!(fs::read_dir(&path)?.count(), 1);
        writer.append(&vec![b'x'; 1200])?;
        let snapshot = writer.snapshot()?;
        assert!(writer.metadata().truncated);
        assert_eq!(snapshot.len(), 1024 + TRUNCATION.len());
        assert!(snapshot.starts_with(b"pending"));
        writer.close()?;
        assert_eq!(snapshot, read(&path)?.1);
        Ok(())
    }
}
