use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs,
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use sea_orm::{
    ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder, Set, TransactionTrait,
    sea_query::{Expr, OnConflict},
};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use tokio::sync::mpsc;

use crate::server::{
    AppState,
    database::{
        self,
        entities::{adhoc_run, cas_blob},
    },
};

pub const MAX_MANIFEST_ENTRIES: usize = 100_000;
pub const MAX_PATH_LEN: usize = 512;
pub const DEFAULT_MAX_BLOB_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_TREE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const MAX_SYMLINK_HOPS: usize = 40;
const DB_BATCH_SIZE: usize = 500;
const GC_GRACE_MS: i64 = 15 * 60 * 1000;
const GC_GRACE_DURATION: Duration = Duration::from_secs(15 * 60);

/// Single regular file entry in a content-addressed workspace manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFile {
    pub path: String,
    pub blake3: String,
    pub size: u64,
    #[serde(default = "default_file_mode")]
    pub mode: u32,
}

fn default_file_mode() -> u32 {
    0o644
}

/// Single symbolic link entry in a content-addressed workspace manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestSymlink {
    pub path: String,
    pub target: String,
}

/// Canonical, content-addressed description of a local working tree.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeManifest {
    #[serde(default)]
    pub files: Vec<ManifestFile>,
    #[serde(default)]
    pub symlinks: Vec<ManifestSymlink>,
}

/// Validates a 64-character lowercase hex BLAKE3 digest.
pub fn validate_hash(hash: &str) -> Result<()> {
    ensure!(
        hash.len() == 64
            && hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid BLAKE3 digest {hash:?}"
    );
    Ok(())
}

/// Validates a relative normalized workspace path (no leading `/`, `..`, `.git`, or control chars).
pub fn validate_rel_path(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty() && path.len() <= MAX_PATH_LEN && !path.chars().any(char::is_control),
        "invalid manifest path {path:?}"
    );
    ensure!(
        !path.starts_with('/') && !path.ends_with('/'),
        "manifest path must be relative: {path:?}"
    );
    let mut parts = 0usize;
    for component in Path::new(path).components() {
        match component {
            Component::Normal(part) => {
                let s = part.to_str().context("non-UTF-8 manifest path")?;
                ensure!(
                    s != ".git" && !s.is_empty(),
                    "manifest path may not enter .git: {path:?}"
                );
                parts += 1;
            }
            _ => bail!("manifest path must be normalized and relative: {path:?}"),
        }
    }
    ensure!(parts > 0, "empty manifest path");
    Ok(())
}

/// Ensures a relative symlink target stays within the workspace root and never enters `.git`.
pub fn validate_rel_symlink_target(link_path: &str, target: &str) -> Result<()> {
    let mut stack: Vec<String> = Path::new(link_path)
        .parent()
        .map(|p| {
            p.components()
                .filter_map(|c| match c {
                    Component::Normal(s) => s.to_str().map(str::to_owned),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    for component in Path::new(target).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                ensure!(
                    stack.pop().is_some(),
                    "symlink target escapes workspace root: {link_path:?} -> {target:?}"
                );
            }
            Component::Normal(part) => {
                let s = part.to_str().context("non-UTF-8 symlink target")?;
                ensure!(
                    s != ".git",
                    "symlink target may not enter .git: {link_path:?} -> {target:?}"
                );
                stack.push(s.to_owned());
            }
            _ => bail!("invalid symlink target for {link_path:?}: {target:?}"),
        }
    }
    Ok(())
}

fn push_target_components(
    link_path: &str,
    target: &str,
    pending: &mut VecDeque<String>,
    front: bool,
) -> Result<()> {
    let mut parts = Vec::new();
    for component in Path::new(target).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => parts.push("..".to_owned()),
            Component::Normal(part) => {
                let s = part.to_str().context("non-UTF-8 symlink target")?;
                parts.push(s.to_owned());
            }
            _ => bail!("invalid symlink target for {link_path:?}: {target:?}"),
        }
    }
    if front {
        for part in parts.into_iter().rev() {
            pending.push_front(part);
        }
    } else {
        pending.extend(parts);
    }
    Ok(())
}

/// Resolves a manifest symlink target hop-by-hop across intermediate manifest symlinks.
fn validate_manifest_symlink_chain(
    link_path: &str,
    target: &str,
    symlinks: &HashMap<&str, &str>,
) -> Result<()> {
    let mut stack: Vec<String> = Path::new(link_path)
        .parent()
        .map(|p| {
            p.components()
                .filter_map(|c| match c {
                    Component::Normal(s) => s.to_str().map(str::to_owned),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let mut pending = VecDeque::new();
    push_target_components(link_path, target, &mut pending, false)?;

    let mut hops = 0usize;
    while let Some(part) = pending.pop_front() {
        if part == ".." {
            ensure!(
                stack.pop().is_some(),
                "symlink target escapes workspace root: {link_path:?} -> {target:?}"
            );
            continue;
        }
        ensure!(
            part != ".git",
            "symlink target may not enter .git: {link_path:?} -> {target:?}"
        );
        stack.push(part);
        let candidate = stack.join("/");
        if let Some(&next_target) = symlinks.get(candidate.as_str()) {
            hops += 1;
            ensure!(
                hops <= MAX_SYMLINK_HOPS,
                "symlink cycle or hop limit exceeded for {link_path:?} -> {target:?}"
            );
            stack.pop();
            push_target_components(link_path, next_target, &mut pending, true)?;
        }
    }
    Ok(())
}

impl TreeManifest {
    /// Sorts entries canonically and rejects invalid paths, hashes, duplicates, collisions, or symlink escapes.
    pub fn normalize_and_validate(&mut self) -> Result<()> {
        let total = self.files.len() + self.symlinks.len();
        ensure!(
            total <= MAX_MANIFEST_ENTRIES,
            "manifest exceeds {MAX_MANIFEST_ENTRIES} entries"
        );
        self.files.sort_by(|a, b| a.path.cmp(&b.path));
        self.symlinks.sort_by(|a, b| a.path.cmp(&b.path));

        let mut seen = HashSet::with_capacity(total);
        for file in &mut self.files {
            validate_rel_path(&file.path)?;
            validate_hash(&file.blake3)?;
            ensure!(
                seen.insert(file.path.clone()),
                "duplicate manifest path {:?}",
                file.path
            );
            file.mode = if file.mode & 0o111 != 0 { 0o755 } else { 0o644 };
        }
        for link in &self.symlinks {
            validate_rel_path(&link.path)?;
            ensure!(
                !link.target.is_empty()
                    && link.target.len() <= MAX_PATH_LEN
                    && !link.target.chars().any(char::is_control)
                    && !link.target.starts_with('/'),
                "invalid symlink target for {:?}",
                link.path
            );
            validate_rel_symlink_target(&link.path, &link.target)?;
            ensure!(
                seen.insert(link.path.clone()),
                "duplicate manifest path {:?}",
                link.path
            );
        }

        for path in &seen {
            let mut cur = path.as_str();
            while let Some((parent, _)) = cur.rsplit_once('/') {
                ensure!(
                    !seen.contains(parent),
                    "manifest path collision: {parent:?} is an ancestor of {path:?}"
                );
                cur = parent;
            }
        }

        let symlink_map: HashMap<&str, &str> = self
            .symlinks
            .iter()
            .map(|l| (l.path.as_str(), l.target.as_str()))
            .collect();
        for link in &self.symlinks {
            validate_manifest_symlink_chain(&link.path, &link.target, &symlink_map)?;
        }
        Ok(())
    }

    /// Returns a canonical subset containing only entries matching `patterns`.
    pub fn filter_inputs(&self, patterns: &[String]) -> Result<TreeManifest> {
        let compiled: Vec<glob::Pattern> = patterns
            .iter()
            .map(|p| glob::Pattern::new(p).with_context(|| format!("invalid glob {p:?}")))
            .collect::<Result<_>>()?;
        let opts = glob::MatchOptions {
            case_sensitive: true,
            require_literal_separator: false,
            require_literal_leading_dot: false,
        };
        let files = self
            .files
            .iter()
            .filter(|file| compiled.iter().any(|p| p.matches_with(&file.path, opts)))
            .cloned()
            .collect();
        let symlinks = self
            .symlinks
            .iter()
            .filter(|link| compiled.iter().any(|p| p.matches_with(&link.path, opts)))
            .cloned()
            .collect();
        Ok(TreeManifest { files, symlinks })
    }

    /// Deterministic BLAKE3 hex digest over the canonical manifest.
    pub fn manifest_hash(&self) -> Result<String> {
        let mut canonical = self.clone();
        canonical.normalize_and_validate()?;
        let bytes = serde_json::to_vec(&canonical)?;
        Ok(blake3::hash(&bytes).to_hex().to_string())
    }

    /// Computes a deterministic BLAKE3 digest over the subset of manifest entries matching `patterns`.
    pub fn subset_hash(&self, patterns: &[String]) -> Result<String> {
        let compiled: Vec<glob::Pattern> = patterns
            .iter()
            .map(|p| glob::Pattern::new(p).with_context(|| format!("invalid glob {p:?}")))
            .collect::<Result<_>>()?;
        let opts = glob::MatchOptions {
            case_sensitive: true,
            require_literal_separator: false,
            require_literal_leading_dot: false,
        };
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"cast-inputs-v1\0");
        for file in &self.files {
            if compiled.iter().any(|p| p.matches_with(&file.path, opts)) {
                hasher.update(b"F\0");
                hasher.update(file.path.as_bytes());
                hasher.update(b"\0");
                hasher.update(file.blake3.as_bytes());
                hasher.update(&file.mode.to_le_bytes());
            }
        }
        for link in &self.symlinks {
            if compiled.iter().any(|p| p.matches_with(&link.path, opts)) {
                hasher.update(b"L\0");
                hasher.update(link.path.as_bytes());
                hasher.update(b"\0");
                hasher.update(link.target.as_bytes());
            }
        }
        Ok(hasher.finalize().to_hex().to_string())
    }
}

pub fn cas_root(state_path: &Path) -> PathBuf {
    state_path.join("cas")
}

pub fn blob_path(state_path: &Path, hash: &str) -> PathBuf {
    cas_root(state_path).join(&hash[..2]).join(hash)
}

pub fn adhoc_dir(state_path: &Path, run_id: &str) -> PathBuf {
    state_path.join("adhoc").join(run_id)
}

async fn lookup_present_blobs(
    db: &DatabaseConnection,
    state_path: &Path,
    s3: Option<&crate::server::s3::S3Client>,
    hashes: &[String],
) -> Result<(Vec<String>, HashMap<String, i64>)> {
    let mut unique = Vec::with_capacity(hashes.len());
    let mut seen = HashSet::with_capacity(hashes.len());
    for hash in hashes {
        validate_hash(hash)?;
        if seen.insert(hash.as_str()) {
            unique.push(hash.clone());
        }
    }
    if unique.is_empty() {
        return Ok((unique, HashMap::new()));
    }

    let check_root = state_path.to_path_buf();
    let check_hashes = unique.clone();
    let mut on_disk: Vec<String> = tokio::task::spawn_blocking(move || {
        check_hashes
            .into_iter()
            .filter(|hash| blob_path(&check_root, hash).is_file())
            .collect()
    })
    .await?;

    let mut hydrated: Vec<(String, i64)> = Vec::new();
    if let Some(s3_client) = s3 {
        let on_disk_set: HashSet<&str> = on_disk.iter().map(String::as_str).collect();
        let missing_local: Vec<String> = unique
            .iter()
            .filter(|h| !on_disk_set.contains(h.as_str()))
            .cloned()
            .collect();
        for hash in missing_local {
            if let Some(size) = hydrate_blob_raw(state_path, s3_client, &hash).await? {
                on_disk.push(hash.clone());
                hydrated.push((hash, i64::try_from(size)?));
            }
        }
    }

    let mut present = HashMap::with_capacity(on_disk.len());
    if !on_disk.is_empty() {
        let now = database::now();
        let tx = db.begin().await?;
        for (hash, size) in &hydrated {
            cas_blob::Entity::insert(cas_blob::ActiveModel {
                id: Set(hash.clone()),
                size: Set(*size),
                created_at: Set(now),
                last_used_at: Set(now),
            })
            .on_conflict(
                OnConflict::column(cas_blob::Column::Id)
                    .update_column(cas_blob::Column::LastUsedAt)
                    .to_owned(),
            )
            .exec(&tx)
            .await?;
        }
        for chunk in on_disk.chunks(DB_BATCH_SIZE) {
            let rows = cas_blob::Entity::find()
                .filter(cas_blob::Column::Id.is_in(chunk.iter().cloned()))
                .all(&tx)
                .await?;
            let mut found_ids = Vec::with_capacity(rows.len());
            for row in rows {
                found_ids.push(row.id.clone());
                present.insert(row.id, row.size);
            }
            if !found_ids.is_empty() {
                cas_blob::Entity::update_many()
                    .col_expr(cas_blob::Column::LastUsedAt, Expr::value(now))
                    .filter(cas_blob::Column::Id.is_in(found_ids))
                    .exec(&tx)
                    .await?;
            }
        }
        tx.commit().await?;
    }

    Ok((unique, present))
}

/// Checks which requested BLAKE3 digests are absent from the coordinator CAS store.
pub async fn find_missing(
    db: &DatabaseConnection,
    state_path: &Path,
    hashes: &[String],
) -> Result<Vec<String>> {
    find_missing_with_s3(db, state_path, None, hashes).await
}

/// Checks which requested BLAKE3 digests are absent, hydrating missing local blobs from S3 when configured.
pub async fn find_missing_with_s3(
    db: &DatabaseConnection,
    state_path: &Path,
    s3: Option<&crate::server::s3::S3Client>,
    hashes: &[String],
) -> Result<Vec<String>> {
    let (unique, present) = lookup_present_blobs(db, state_path, s3, hashes).await?;
    Ok(unique
        .into_iter()
        .filter(|hash| !present.contains_key(hash))
        .collect())
}

/// Encodes a batch of raw blobs into a zstd-compressed `[u32 len][bytes]...` frame stream.
pub fn encode_blob_batch(blobs: &[Vec<u8>]) -> Result<Vec<u8>> {
    let mut framed = Vec::new();
    for blob in blobs {
        let len = u32::try_from(blob.len()).context("blob exceeds u32 length")?;
        framed.extend_from_slice(&len.to_le_bytes());
        framed.extend_from_slice(blob);
    }
    zstd::stream::encode_all(framed.as_slice(), 3).context("compressing CAS upload batch")
}

/// Decodes a zstd-compressed batch, verifies BLAKE3 hashes, and persists each blob atomically.
pub async fn store_batch(state: &AppState, compressed: Bytes) -> Result<(usize, u64)> {
    let max_blob = state.config.cas.max_blob_bytes()?;
    let max_upload = state.config.cas.max_upload_bytes()?;
    ensure!(
        compressed.len() as u64 <= max_upload,
        "CAS upload exceeds cas.max-upload-size"
    );

    let max_decompressed = max_upload.saturating_mul(4);
    let state_path = state.config.state.path.clone();
    let stored: Vec<(String, u64)> = tokio::task::spawn_blocking(move || -> Result<_> {
        let decoder = zstd::stream::Decoder::new(compressed.as_ref())?;
        let mut limited = decoder.take(max_decompressed.saturating_add(1));
        let mut total_uncompressed = 0u64;
        let mut saved = Vec::new();
        let mut len_buf = [0u8; 4];
        loop {
            let mut filled = 0usize;
            while filled < 4 {
                let n = limited.read(&mut len_buf[filled..])?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled == 0 {
                break;
            }
            ensure!(filled == 4, "truncated CAS frame header");
            ensure!(
                saved.len() < MAX_MANIFEST_ENTRIES,
                "CAS batch exceeds {MAX_MANIFEST_ENTRIES} frames"
            );

            let len = u32::from_le_bytes(len_buf) as u64;
            ensure!(len <= max_blob, "blob exceeds cas.max-blob-size");
            total_uncompressed = total_uncompressed
                .checked_add(4)
                .and_then(|v| v.checked_add(len))
                .context("CAS upload size overflow")?;
            ensure!(
                total_uncompressed <= max_decompressed,
                "decompressed CAS batch exceeds safety bound"
            );

            let mut data = Vec::with_capacity((len as usize).min(65_536));
            let copied = (&mut limited).take(len).read_to_end(&mut data)?;
            ensure!(copied as u64 == len, "truncated CAS blob payload");

            let hash = blake3::hash(&data).to_hex().to_string();
            let target = blob_path(&state_path, &hash);
            if !target.is_file() {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                let mut tmp = NamedTempFile::new_in(target.parent().unwrap())?;
                tmp.write_all(&data)?;
                tmp.as_file()
                    .set_permissions(fs::Permissions::from_mode(0o444))?;
                tmp.as_file().sync_all()?;
                match tmp.persist_noclobber(&target) {
                    Ok(_) => {}
                    Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(err.error.into()),
                }
            }
            saved.push((hash, len));
        }
        Ok(saved)
    })
    .await??;

    let mut unique = BTreeMap::<String, u64>::new();
    for (hash, size) in stored {
        unique.entry(hash).or_insert(size);
    }

    let now = database::now();
    let mut total_bytes = 0u64;
    let tx = state.db.begin().await?;
    for (hash, size) in &unique {
        total_bytes = total_bytes.saturating_add(*size);
        cas_blob::Entity::insert(cas_blob::ActiveModel {
            id: Set(hash.clone()),
            size: Set(i64::try_from(*size)?),
            created_at: Set(now),
            last_used_at: Set(now),
        })
        .on_conflict(
            OnConflict::column(cas_blob::Column::Id)
                .update_column(cas_blob::Column::LastUsedAt)
                .to_owned(),
        )
        .exec(&tx)
        .await?;
    }
    tx.commit().await?;

    if let Some(s3) = &state.s3 {
        for hash in unique.keys() {
            let local = blob_path(&state.config.state.path, hash);
            let key = format!("cas/{}/{hash}", &hash[..2]);
            if let Err(error) = s3.put_file(&key, &local, "application/octet-stream").await {
                tracing::warn!(key = %key, %error, "mirroring CAS blob to S3 failed");
            }
        }
    }

    Ok((unique.len(), total_bytes))
}

async fn hydrate_blob_raw(
    state_path: &Path,
    s3: &crate::server::s3::S3Client,
    hash: &str,
) -> Result<Option<u64>> {
    validate_hash(hash)?;
    let target = blob_path(state_path, hash);
    if let Ok(meta) = tokio::fs::metadata(&target).await
        && meta.is_file()
    {
        return Ok(Some(meta.len()));
    }
    let key = format!("cas/{}/{hash}", &hash[..2]);
    let Some(data) = s3.get_object(&key).await? else {
        return Ok(None);
    };
    let actual = blake3::hash(&data).to_hex().to_string();
    ensure!(
        actual == hash,
        "S3 CAS blob {key} hash mismatch: expected {hash}, got {actual}"
    );
    let len = data.len() as u64;
    let target_clone = target.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        if let Some(parent) = target_clone.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut tmp = NamedTempFile::new_in(target_clone.parent().unwrap())?;
        tmp.write_all(&data)?;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o444))?;
        tmp.as_file().sync_all()?;
        match tmp.persist_noclobber(&target_clone) {
            Ok(_) => Ok(()),
            Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(err) => Err(err.error.into()),
        }
    })
    .await??;
    Ok(Some(len))
}

/// Fetches a missing CAS blob from S3 (when configured), verifies its BLAKE3 digest,
/// and persists it atomically to local CAS storage.
pub async fn hydrate_blob_from_s3(state: &AppState, hash: &str) -> Result<bool> {
    validate_hash(hash)?;
    let target = blob_path(&state.config.state.path, hash);
    if target.is_file() {
        return Ok(true);
    }
    let Some(s3) = &state.s3 else {
        return Ok(false);
    };
    Ok(hydrate_blob_raw(&state.config.state.path, s3, hash)
        .await?
        .is_some())
}

/// Ensures every blob referenced by `manifest` is present on local disk, hydrating missing blobs from S3 when configured.
pub async fn hydrate_manifest_from_s3(state: &AppState, manifest: &TreeManifest) -> Result<()> {
    let Some(s3) = &state.s3 else {
        return Ok(());
    };
    let mut seen = HashSet::with_capacity(manifest.files.len());
    for file in &manifest.files {
        if seen.insert(file.blake3.as_str()) {
            let _ = hydrate_blob_raw(&state.config.state.path, s3, &file.blake3).await?;
        }
    }
    Ok(())
}

/// Verifies every blob referenced by `manifest` is present, matches stored size, and stays within `MAX_TREE_BYTES`.
pub async fn verify_manifest_blobs(
    db: &DatabaseConnection,
    state_path: &Path,
    manifest: &TreeManifest,
) -> Result<()> {
    verify_manifest_blobs_with_s3(db, state_path, None, manifest).await
}

/// Verifies every blob referenced by `manifest` is present (hydrating missing local blobs from S3 when configured).
pub async fn verify_manifest_blobs_with_s3(
    db: &DatabaseConnection,
    state_path: &Path,
    s3: Option<&crate::server::s3::S3Client>,
    manifest: &TreeManifest,
) -> Result<()> {
    let hashes: Vec<String> = manifest.files.iter().map(|f| f.blake3.clone()).collect();
    let (unique, present) = lookup_present_blobs(db, state_path, s3, &hashes).await?;
    let missing_count = unique
        .iter()
        .filter(|hash| !present.contains_key(hash.as_str()))
        .count();
    ensure!(
        missing_count == 0,
        "manifest references {missing_count} missing CAS blob(s); upload via /api/v1/cas/upload first"
    );

    let mut total_tree_bytes = 0u64;
    for file in &manifest.files {
        let stored_size = present
            .get(&file.blake3)
            .copied()
            .and_then(|s| u64::try_from(s).ok())
            .with_context(|| format!("missing or invalid CAS blob size for {}", file.blake3))?;
        ensure!(
            file.size == stored_size,
            "manifest file {:?} declares {} bytes but CAS blob {} is {} bytes",
            file.path,
            file.size,
            file.blake3,
            stored_size
        );
        total_tree_bytes = total_tree_bytes
            .checked_add(stored_size)
            .context("manifest materialized tree size overflow")?;
        ensure!(
            total_tree_bytes <= MAX_TREE_BYTES,
            "manifest materialized tree size exceeds {MAX_TREE_BYTES} bytes"
        );
    }
    Ok(())
}

/// Materializes a manifest into `dest_dir` using hardlinks (falling back to copy) and initializes
/// a minimal single-commit git repository so flake evaluation and `cast.files.*` work identically.
pub async fn materialize_worktree(
    state_path: PathBuf,
    manifest: TreeManifest,
    dest_dir: PathBuf,
) -> Result<String> {
    tokio::task::spawn_blocking(move || -> Result<String> {
        if dest_dir.exists() {
            fs::remove_dir_all(&dest_dir)?;
        }
        fs::create_dir_all(&dest_dir)?;

        for file in &manifest.files {
            let src = blob_path(&state_path, &file.blake3);
            let dst = dest_dir.join(&file.path);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            let is_exec = file.mode & 0o111 != 0;
            if is_exec {
                fs::copy(&src, &dst).with_context(|| format!("materializing {}", file.path))?;
                fs::set_permissions(&dst, fs::Permissions::from_mode(0o755))?;
            } else if fs::hard_link(&src, &dst).is_err() {
                fs::copy(&src, &dst).with_context(|| format!("materializing {}", file.path))?;
                fs::set_permissions(&dst, fs::Permissions::from_mode(0o644))?;
            }
        }

        for link in &manifest.symlinks {
            let dst = dest_dir.join(&link.path);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            std::os::unix::fs::symlink(&link.target, &dst)
                .with_context(|| format!("creating symlink {}", link.path))?;
        }

        // Minimal synthetic git repo so Nix `git+file://` and `cast.files.*` work seamlessly.
        let run_git = |args: &[&str]| -> Result<String> {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(&dest_dir)
                .arg("-c")
                .arg("core.hooksPath=/dev/null")
                .arg("-c")
                .arg("commit.gpgsign=false")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "cast")
                .env("GIT_AUTHOR_EMAIL", "cast@localhost")
                .env("GIT_COMMITTER_NAME", "cast")
                .env("GIT_COMMITTER_EMAIL", "cast@localhost")
                .env("GIT_AUTHOR_DATE", "1700000000 +0000")
                .env("GIT_COMMITTER_DATE", "1700000000 +0000")
                .args(args)
                .output()
                .with_context(|| format!("running git {}", args.join(" ")))?;
            ensure!(
                output.status.success(),
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            );
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
        };

        run_git(&["init", "-q", "-b", "adhoc"])?;
        run_git(&["add", "-A"])?;
        run_git(&["commit", "-q", "--allow-empty", "-m", "adhoc snapshot"])?;
        run_git(&["rev-parse", "HEAD"])
    })
    .await?
}

struct ChunkChannelWriter {
    tx: mpsc::Sender<Result<Vec<u8>>>,
    buf: Vec<u8>,
    chunk_size: usize,
}

impl ChunkChannelWriter {
    fn new(tx: mpsc::Sender<Result<Vec<u8>>>, chunk_size: usize) -> Self {
        Self {
            tx,
            buf: Vec::with_capacity(chunk_size),
            chunk_size,
        }
    }

    fn flush_buf(&mut self) -> std::io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(self.chunk_size));
        self.tx
            .blocking_send(Ok(chunk))
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "receiver closed"))
    }
}

impl Write for ChunkChannelWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let mut remaining = data;
        while !remaining.is_empty() {
            let space = self.chunk_size.saturating_sub(self.buf.len());
            if space == 0 {
                self.flush_buf()?;
                continue;
            }
            let take = remaining.len().min(space);
            self.buf.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];
            if self.buf.len() >= self.chunk_size {
                self.flush_buf()?;
            }
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.flush_buf()
    }
}

/// Streams a reproducible tar archive from CAS blobs over a bounded channel for `Frame::Source`.
pub fn stream_source_tar(
    state_path: PathBuf,
    manifest: TreeManifest,
    chunk_size: usize,
) -> mpsc::Receiver<Result<Vec<u8>>> {
    let (tx, rx) = mpsc::channel::<Result<Vec<u8>>>(4);
    tokio::task::spawn_blocking(move || {
        let result = (|| -> Result<()> {
            let mut builder = tar::Builder::new(ChunkChannelWriter::new(tx.clone(), chunk_size));
            for file in &manifest.files {
                let src = blob_path(&state_path, &file.blake3);
                let mut f = fs::File::open(&src)
                    .with_context(|| format!("opening CAS blob {}", file.blake3))?;
                let len = f.metadata()?.len();
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Regular);
                header.set_size(len);
                header.set_mode(file.mode);
                header.set_mtime(0);
                header.set_uid(0);
                header.set_gid(0);
                header.set_cksum();
                builder.append_data(&mut header, &file.path, (&mut f).take(len))?;
            }
            for link in &manifest.symlinks {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_size(0);
                header.set_mode(0o777);
                header.set_mtime(0);
                header.set_uid(0);
                header.set_gid(0);
                builder.append_link(&mut header, &link.path, &link.target)?;
            }
            builder.finish()?;
            let mut writer = builder.into_inner()?;
            writer.flush()?;
            Ok(())
        })();
        if let Err(err) = result {
            let _ = tx.blocking_send(Err(err));
        }
    });
    rx
}

/// Persists an ad-hoc run's manifest JSON under `<state>/adhoc/<run_id>/manifest.json`.
pub fn save_run_manifest(state_path: &Path, run_id: &str, manifest: &TreeManifest) -> Result<()> {
    let dir = adhoc_dir(state_path, run_id);
    fs::create_dir_all(&dir)?;
    let mut tmp = NamedTempFile::new_in(&dir)?;
    tmp.write_all(&serde_json::to_vec(manifest)?)?;
    tmp.persist(dir.join("manifest.json"))?;
    Ok(())
}

/// Loads an ad-hoc run's manifest JSON if present.
pub fn load_run_manifest(state_path: &Path, run_id: &str) -> Result<TreeManifest> {
    let bytes = fs::read(adhoc_dir(state_path, run_id).join("manifest.json"))?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Evicts least-recently-used CAS blobs when total stored bytes exceed `max_bytes`
/// and sweeps orphaned CAS files older than the grace window.
pub async fn gc_lru(db: &DatabaseConnection, state_path: &Path, max_bytes: u64) -> Result<usize> {
    let now = database::now();
    let rows = cas_blob::Entity::find()
        .order_by_asc(cas_blob::Column::LastUsedAt)
        .all(db)
        .await?;
    let mut known: HashSet<String> = rows.iter().map(|r| r.id.clone()).collect();
    let mut total: u64 = rows.iter().map(|r| r.size.max(0) as u64).sum();
    let mut removed = 0usize;

    if total > max_bytes {
        let mut pinned = HashSet::new();
        for active in adhoc_run::Entity::find().all(db).await? {
            if let Ok(manifest) = load_run_manifest(state_path, &active.id) {
                for f in manifest.files {
                    pinned.insert(f.blake3);
                }
            }
        }

        for row in rows {
            if total <= max_bytes {
                break;
            }
            if pinned.contains(&row.id) || now.saturating_sub(row.last_used_at) < GC_GRACE_MS {
                continue;
            }
            let path = blob_path(state_path, &row.id);
            let _ = fs::remove_file(path);
            cas_blob::Entity::delete_by_id(&row.id).exec(db).await?;
            known.remove(&row.id);
            total = total.saturating_sub(row.size.max(0) as u64);
            removed += 1;
        }
    }

    let root = cas_root(state_path);
    removed += tokio::task::spawn_blocking(move || sweep_orphaned_cas_files(&root, &known))
        .await
        .unwrap_or(0);
    Ok(removed)
}

fn sweep_orphaned_cas_files(root: &Path, known: &HashSet<String>) -> usize {
    let mut swept = 0usize;
    let Ok(prefixes) = fs::read_dir(root) else {
        return 0;
    };
    for prefix_entry in prefixes.flatten() {
        let prefix_path = prefix_entry.path();
        let Ok(meta) = fs::symlink_metadata(&prefix_path) else {
            continue;
        };
        if !meta.is_dir() {
            let old = meta
                .modified()
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|e| e >= GC_GRACE_DURATION);
            if old && fs::remove_file(&prefix_path).is_ok() {
                swept += 1;
            }
            continue;
        }
        let Ok(files) = fs::read_dir(&prefix_path) else {
            continue;
        };
        for file_entry in files.flatten() {
            let file_path = file_entry.path();
            let name = file_entry.file_name().to_string_lossy().into_owned();
            if known.contains(&name) {
                continue;
            }
            let Ok(fmeta) = fs::symlink_metadata(&file_path) else {
                continue;
            };
            let old = fmeta
                .modified()
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|e| e >= GC_GRACE_DURATION);
            if fmeta.is_file() && old && fs::remove_file(&file_path).is_ok() {
                swept += 1;
            }
        }
    }
    swept
}

/// Walks a local workspace directory (Git or non-Git) and builds a canonical `TreeManifest`
/// alongside an in-memory map of `blake3 -> path` for uploading missing blobs.
pub fn scan_local_workspace(root: &Path) -> Result<(TreeManifest, BTreeMap<String, PathBuf>)> {
    let rel_paths = collect_workspace_paths(root)?;
    let mut files = Vec::new();
    let mut symlinks = Vec::new();
    let mut by_hash = BTreeMap::new();

    for rel in rel_paths {
        let full = root.join(&rel);
        let Ok(meta) = fs::symlink_metadata(&full) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&full)?;
            let target_str = target.to_string_lossy().into_owned();
            if !target_str.starts_with('/')
                && validate_rel_symlink_target(&rel, &target_str).is_ok()
            {
                symlinks.push(ManifestSymlink {
                    path: rel,
                    target: target_str,
                });
            }
        } else if meta.is_file() {
            ensure!(
                meta.len() <= DEFAULT_MAX_BLOB_BYTES,
                "workspace file {rel:?} ({} bytes) exceeds {} byte limit; add it to .castignore",
                meta.len(),
                DEFAULT_MAX_BLOB_BYTES
            );
            let mut f = fs::File::open(&full).with_context(|| format!("opening {rel}"))?;
            let mut hasher = blake3::Hasher::new();
            let size =
                std::io::copy(&mut f, &mut hasher).with_context(|| format!("reading {rel}"))?;
            ensure!(
                size <= DEFAULT_MAX_BLOB_BYTES,
                "workspace file {rel:?} exceeds {} byte limit",
                DEFAULT_MAX_BLOB_BYTES
            );
            let hash = hasher.finalize().to_hex().to_string();
            let mode = if meta.permissions().mode() & 0o111 != 0 {
                0o755
            } else {
                0o644
            };
            by_hash.entry(hash.clone()).or_insert(full);
            files.push(ManifestFile {
                path: rel,
                blake3: hash,
                size,
                mode,
            });
        }
    }

    let mut manifest = TreeManifest { files, symlinks };
    manifest.normalize_and_validate()?;
    Ok((manifest, by_hash))
}

fn collect_workspace_paths(root: &Path) -> Result<Vec<String>> {
    if root.join(".git").exists() {
        let castignore = load_ignore_file(&root.join(".castignore"));
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ])
            .output()
            .context("listing git workspace files")?;
        if output.status.success() {
            let mut paths = Vec::new();
            for raw in output.stdout.split(|b| *b == 0) {
                if raw.is_empty() {
                    continue;
                }
                let s = String::from_utf8(raw.to_vec())
                    .context("workspace contains non-UTF-8 filename")?;
                if s == ".cast-exec" || s.starts_with(".cast-exec/") {
                    continue;
                }
                let name = Path::new(&s)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&s);
                if !castignore.is_empty() && is_ignored(&s, name, &castignore) {
                    continue;
                }
                paths.push(s);
            }
            return Ok(paths);
        }
    }

    // Non-Git fallback: walk recursively, honoring `.castignore` / `.gitignore` patterns.
    let mut ignore_patterns = load_ignore_patterns(root);
    for default_skip in [".git", ".cast-exec", "target", "node_modules", "result"] {
        ignore_patterns.push(default_skip.to_owned());
    }
    let mut paths = Vec::new();
    walk_plain(root, root, &ignore_patterns, &mut paths)?;
    Ok(paths)
}

fn load_ignore_file(path: &Path) -> Vec<String> {
    let mut patterns = Vec::new();
    if let Ok(text) = fs::read_to_string(path) {
        for line in text.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('#') && !trimmed.starts_with('!') {
                patterns.push(trimmed.trim_end_matches('/').to_owned());
            }
        }
    }
    patterns
}

fn load_ignore_patterns(root: &Path) -> Vec<String> {
    let mut patterns = load_ignore_file(&root.join(".castignore"));
    patterns.extend(load_ignore_file(&root.join(".gitignore")));
    patterns
}

fn is_ignored(rel: &str, name: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|pat| {
        if pat == name || pat == rel {
            return true;
        }
        glob::Pattern::new(pat).is_ok_and(|g| g.matches(rel) || g.matches(name))
    })
}

fn walk_plain(root: &Path, dir: &Path, ignore: &[String], out: &mut Vec<String>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        if is_ignored(&rel, &name, ignore) {
            continue;
        }
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_dir() {
            walk_plain(root, &path, ignore, out)?;
        } else if meta.is_file() || meta.file_type().is_symlink() {
            out.push(rel);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_rejects_traversal_and_git_paths() {
        for bad in ["../escape", "/abs/path", ".git/config", "a/../b", ""] {
            assert!(validate_rel_path(bad).is_err(), "should reject {bad:?}");
        }
        assert!(validate_rel_path("src/main.rs").is_ok());
    }

    #[test]
    fn manifest_hash_is_order_independent_and_subset_sensitive() {
        let h1 = blake3::hash(b"hello").to_hex().to_string();
        let h2 = blake3::hash(b"world").to_hex().to_string();
        let mut a = TreeManifest {
            files: vec![
                ManifestFile {
                    path: "b.txt".into(),
                    blake3: h2.clone(),
                    size: 5,
                    mode: 0o644,
                },
                ManifestFile {
                    path: "a.rs".into(),
                    blake3: h1.clone(),
                    size: 5,
                    mode: 0o644,
                },
            ],
            symlinks: vec![],
        };
        let mut b = TreeManifest {
            files: vec![
                ManifestFile {
                    path: "a.rs".into(),
                    blake3: h1,
                    size: 5,
                    mode: 0o644,
                },
                ManifestFile {
                    path: "b.txt".into(),
                    blake3: h2,
                    size: 5,
                    mode: 0o644,
                },
            ],
            symlinks: vec![],
        };
        assert_eq!(a.manifest_hash().unwrap(), b.manifest_hash().unwrap());

        a.normalize_and_validate().unwrap();
        let sub1 = a.subset_hash(&["*.rs".into()]).unwrap();
        b.files[1].blake3 = blake3::hash(b"changed-txt").to_hex().to_string();
        b.normalize_and_validate().unwrap();
        let sub2 = b.subset_hash(&["*.rs".into()]).unwrap();
        assert_eq!(sub1, sub2, "unrelated file edit must not alter subset hash");
    }

    #[test]
    fn blob_batch_roundtrip() {
        let blobs = vec![b"alpha".to_vec(), b"beta-12345".to_vec()];
        let encoded = encode_blob_batch(&blobs).unwrap();
        let decoded = zstd::stream::decode_all(encoded.as_slice()).unwrap();
        assert!(decoded.len() > 10);
    }

    #[test]
    fn manifest_rejects_escaping_or_git_symlinks_and_filters_inputs() -> Result<()> {
        let mut bad_escape = TreeManifest {
            files: vec![],
            symlinks: vec![ManifestSymlink {
                path: "a/link".into(),
                target: "../../etc/passwd".into(),
            }],
        };
        assert!(bad_escape.normalize_and_validate().is_err());

        let mut bad_git = TreeManifest {
            files: vec![],
            symlinks: vec![ManifestSymlink {
                path: "link".into(),
                target: ".git/config".into(),
            }],
        };
        assert!(bad_git.normalize_and_validate().is_err());

        let mut good = TreeManifest {
            files: vec![
                ManifestFile {
                    path: "src/main.rs".into(),
                    blake3: blake3::hash(b"fn main(){}").to_hex().to_string(),
                    size: 11,
                    mode: 0o644,
                },
                ManifestFile {
                    path: "secret.txt".into(),
                    blake3: blake3::hash(b"nope").to_hex().to_string(),
                    size: 4,
                    mode: 0o644,
                },
            ],
            symlinks: vec![ManifestSymlink {
                path: "src/alias".into(),
                target: "main.rs".into(),
            }],
        };
        good.normalize_and_validate()?;
        let filtered = good.filter_inputs(&["src/**".into()])?;
        assert_eq!(filtered.files.len(), 1);
        assert_eq!(filtered.files[0].path, "src/main.rs");
        assert_eq!(filtered.symlinks.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn store_batch_blocks_zstd_bomb_truncated_header_and_keeps_blobs_readonly() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        let mut config = crate::server::config::Config::default();
        config.state.path = root.path().join("state");
        config.build.gc_roots = root.path().join("roots");
        config.database.url = "sqlite::memory:".into();
        config.cas.max_upload_size = "4KiB".into();
        config.cas.max_blob_size = "2KiB".into();
        let state = AppState::new(config).await?;

        // Many zero-length frames compress tiny but exceed 4 * max_upload uncompressed.
        let mut many_frames = Vec::new();
        for _ in 0..5000 {
            many_frames.extend_from_slice(&0u32.to_le_bytes());
        }
        let zstd_bomb = zstd::stream::encode_all(many_frames.as_slice(), 3)?;
        assert!(zstd_bomb.len() < 4096);
        assert!(store_batch(&state, Bytes::from(zstd_bomb)).await.is_err());

        // Truncated blob claiming max_blob length must fail cleanly without OOM.
        let mut truncated = Vec::new();
        truncated.extend_from_slice(&2048u32.to_le_bytes());
        truncated.extend_from_slice(b"tiny");
        let zstd_trunc = zstd::stream::encode_all(truncated.as_slice(), 3)?;
        assert!(store_batch(&state, Bytes::from(zstd_trunc)).await.is_err());

        // Stored blobs are 0o444 and materialize_worktree does not chmod hardlinked CAS blobs.
        let payload = b"#!/bin/sh\necho hi\n".to_vec();
        let hash = blake3::hash(&payload).to_hex().to_string();
        let batch = encode_blob_batch(std::slice::from_ref(&payload))?;
        let (count, bytes) = store_batch(&state, Bytes::from(batch)).await?;
        assert_eq!((count, bytes), (1, payload.len() as u64));

        let cas_file = blob_path(&state.config.state.path, &hash);
        assert_eq!(fs::metadata(&cas_file)?.permissions().mode() & 0o777, 0o444);

        let manifest = TreeManifest {
            files: vec![ManifestFile {
                path: "run.sh".into(),
                blake3: hash.clone(),
                size: payload.len() as u64,
                mode: 0o755,
            }],
            symlinks: vec![],
        };
        let dest = root.path().join("wt");
        materialize_worktree(state.config.state.path.clone(), manifest, dest.clone()).await?;
        assert_eq!(
            fs::metadata(dest.join("run.sh"))?.permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(&cas_file)?.permissions().mode() & 0o777,
            0o444,
            "CAS blob inode permissions must remain read-only"
        );

        // Fresh blob within 15m grace window is not evicted even when max_bytes == 0.
        assert_eq!(gc_lru(&state.db, &state.config.state.path, 0).await?, 0);
        assert!(cas_file.is_file());

        // Aging last_used_at past 15m allows eviction.
        cas_blob::Entity::update_many()
            .col_expr(
                cas_blob::Column::LastUsedAt,
                Expr::value(database::now() - GC_GRACE_MS - 1000),
            )
            .filter(cas_blob::Column::Id.eq(&hash))
            .exec(&state.db)
            .await?;
        assert_eq!(gc_lru(&state.db, &state.config.state.path, 0).await?, 1);
        assert!(!cas_file.exists());
        Ok(())
    }

    #[test]
    fn castignore_applies_inside_git_workspaces() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["init", "-q", "-b", "main"])
            .status()?;
        assert!(status.success());
        fs::write(dir.path().join(".castignore"), "skip.bin\n")?;
        fs::write(dir.path().join("skip.bin"), b"secret")?;
        fs::write(dir.path().join("keep.txt"), b"ok")?;
        let (manifest, _) = scan_local_workspace(dir.path())?;
        assert!(manifest.files.iter().any(|f| f.path == "keep.txt"));
        assert!(manifest.files.iter().all(|f| f.path != "skip.bin"));
        Ok(())
    }

    #[test]
    fn manifest_rejects_chained_symlink_escape_cycles_and_prefix_collisions() {
        let mut chained = TreeManifest {
            files: vec![],
            symlinks: vec![
                ManifestSymlink {
                    path: "a/b/c/d".into(),
                    target: "../../..".into(),
                },
                ManifestSymlink {
                    path: "escape".into(),
                    target: "a/b/c/d/../../../../etc/passwd".into(),
                },
            ],
        };
        assert!(chained.normalize_and_validate().is_err());

        let mut cycle = TreeManifest {
            files: vec![],
            symlinks: vec![
                ManifestSymlink {
                    path: "x".into(),
                    target: "y".into(),
                },
                ManifestSymlink {
                    path: "y".into(),
                    target: "x".into(),
                },
            ],
        };
        assert!(cycle.normalize_and_validate().is_err());

        let mut collision = TreeManifest {
            files: vec![
                ManifestFile {
                    path: "dir".into(),
                    blake3: blake3::hash(b"a").to_hex().to_string(),
                    size: 1,
                    mode: 0o644,
                },
                ManifestFile {
                    path: "dir/file.txt".into(),
                    blake3: blake3::hash(b"b").to_hex().to_string(),
                    size: 1,
                    mode: 0o644,
                },
            ],
            symlinks: vec![],
        };
        assert!(collision.normalize_and_validate().is_err());

        let mut safe_chain = TreeManifest {
            files: vec![ManifestFile {
                path: "target.txt".into(),
                blake3: blake3::hash(b"ok").to_hex().to_string(),
                size: 2,
                mode: 0o644,
            }],
            symlinks: vec![
                ManifestSymlink {
                    path: "a/b/up".into(),
                    target: "../..".into(),
                },
                ManifestSymlink {
                    path: "alias".into(),
                    target: "a/b/up/target.txt".into(),
                },
            ],
        };
        assert!(safe_chain.normalize_and_validate().is_ok());
    }

    #[tokio::test]
    async fn verify_manifest_blobs_rejects_size_mismatch_and_amplification_bomb() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut config = crate::server::config::Config::default();
        config.state.path = root.path().join("state");
        config.build.gc_roots = root.path().join("roots");
        config.database.url = "sqlite::memory:".into();
        let state = AppState::new(config).await?;

        let blob = vec![b'x'; 1024 * 1024];
        let hash = blake3::hash(&blob).to_hex().to_string();
        let batch = encode_blob_batch(std::slice::from_ref(&blob))?;
        store_batch(&state, Bytes::from(batch)).await?;

        let mismatched = TreeManifest {
            files: vec![ManifestFile {
                path: "f.bin".into(),
                blake3: hash.clone(),
                size: 1,
                mode: 0o644,
            }],
            symlinks: vec![],
        };
        assert!(
            verify_manifest_blobs(&state.db, &state.config.state.path, &mismatched)
                .await
                .is_err()
        );

        let amplified = TreeManifest {
            files: (0..2049)
                .map(|i| ManifestFile {
                    path: format!("dup/{i}.bin"),
                    blake3: hash.clone(),
                    size: blob.len() as u64,
                    mode: 0o644,
                })
                .collect(),
            symlinks: vec![],
        };
        assert!(
            verify_manifest_blobs(&state.db, &state.config.state.path, &amplified)
                .await
                .is_err()
        );

        let small = TreeManifest {
            files: vec![ManifestFile {
                path: "ok.bin".into(),
                blake3: hash,
                size: blob.len() as u64,
                mode: 0o644,
            }],
            symlinks: vec![],
        };
        verify_manifest_blobs(&state.db, &state.config.state.path, &small).await?;

        let mut rx = stream_source_tar(state.config.state.path.clone(), small, 64 * 1024);
        let mut tar_bytes = Vec::new();
        while let Some(chunk) = rx.recv().await {
            tar_bytes.extend_from_slice(&chunk?);
        }
        let mut archive = tar::Archive::new(tar_bytes.as_slice());
        let entries: Vec<_> = archive.entries()?.collect::<std::io::Result<_>>()?;
        assert_eq!(entries.len(), 1);
        Ok(())
    }
}
