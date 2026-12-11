use std::{
    collections::{BTreeMap, HashSet},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    task::JoinSet,
};
use tokio_util::io::ReaderStream;
use url::Url;

use crate::server::core::{eval::validate_store_path, process::Process};

const DIRECT_UPLOAD_BYTES: u64 = 95_000_000;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(1800);

#[derive(Debug)]
pub struct Permanent(anyhow::Error);

impl std::fmt::Display for Permanent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{:#}", self.0)
    }
}

impl std::error::Error for Permanent {}

pub fn permanent(error: anyhow::Error) -> anyhow::Error {
    anyhow::Error::new(Permanent(error))
}

#[derive(Debug)]
pub struct MissingStorePath(anyhow::Error);

impl std::fmt::Display for MissingStorePath {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{:#}", self.0)
    }
}

impl std::error::Error for MissingStorePath {}

pub fn missing_store_path(error: anyhow::Error) -> anyhow::Error {
    anyhow::Error::new(MissingStorePath(error))
}

pub fn is_missing_store_path(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<MissingStorePath>())
}

pub fn is_permanent(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<Permanent>())
        || error.chain().any(|cause| {
            cause
                .downcast_ref::<reqwest::Error>()
                .and_then(reqwest::Error::status)
                .is_some_and(|status| {
                    status.is_client_error()
                        && !matches!(
                            status,
                            StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
                        )
                })
        })
}

pub fn validate_cache_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 50
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_+".contains(&c)),
        "invalid bank cache name"
    );
    Ok(())
}

pub fn validate_pin_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 100
            && name != "."
            && name != ".."
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._+-".contains(&c)),
        "invalid pin name"
    );
    Ok(())
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PathInfo {
    #[serde(default)]
    pub path: String,
    pub nar_hash: String,
    pub nar_size: u64,
    pub references: Vec<String>,
    pub deriver: Option<String>,
    #[serde(default)]
    pub signatures: Vec<String>,
    pub ca: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct UploadInfo {
    cache: String,
    store_path_hash: String,
    store_path: String,
    references: Vec<String>,
    system: Option<String>,
    deriver: Option<String>,
    sigs: Vec<String>,
    ca: Option<String>,
    nar_hash: String,
    nar_size: u64,
}

impl PathInfo {
    fn upload_info(&self, cache: &str) -> Result<UploadInfo> {
        validate_cache_name(cache)?;
        let hash = path_hash(&self.path)?;
        let references = self
            .references
            .iter()
            .map(|path| {
                validate_store_path(path)?;
                Ok(path.trim_start_matches("/nix/store/").to_owned())
            })
            .collect::<Result<_>>()?;
        if let Some(deriver) = &self.deriver {
            validate_store_path(deriver)?;
        }
        ensure!(self.nar_size > 0, "empty NAR size");
        Ok(UploadInfo {
            cache: cache.into(),
            store_path_hash: hash.into(),
            store_path: self.path.clone(),
            references,
            system: None,
            deriver: self
                .deriver
                .as_ref()
                .map(|path| path.trim_start_matches("/nix/store/").to_owned()),
            sigs: self.signatures.clone(),
            ca: self.ca.clone(),
            nar_hash: sha256_hex(&self.nar_hash)?,
            nar_size: self.nar_size,
        })
    }
}

fn path_hash(path: &str) -> Result<&str> {
    validate_store_path(path)?;
    Ok(&path[11..43])
}

fn sha256_hex(hash: &str) -> Result<String> {
    if let Some(sri) = hash.strip_prefix("sha256-") {
        let bytes = STANDARD.decode(sri)?;
        ensure!(bytes.len() == 32, "invalid SHA-256 digest length");
        Ok(format!(
            "sha256:{}",
            bytes
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        ))
    } else if let Some(hex) = hash.strip_prefix("sha256:") {
        ensure!(
            hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid hexadecimal SHA-256 digest"
        );
        Ok(format!("sha256:{}", hex.to_ascii_lowercase()))
    } else {
        anyhow::bail!("unsupported NAR hash format")
    }
}

pub fn parse_path_info(bytes: &[u8]) -> Result<Vec<PathInfo>> {
    let value: serde_json::Value = serde_json::from_slice(bytes)?;
    let infos: Vec<PathInfo> = if value.is_array() {
        serde_json::from_value(value)?
    } else {
        serde_json::from_value::<BTreeMap<String, PathInfo>>(value)?
            .into_iter()
            .map(|(path, mut info)| {
                info.path = path;
                info
            })
            .collect()
    };
    let mut seen = HashSet::new();
    for info in &infos {
        info.upload_info("validation")?;
        ensure!(seen.insert(&info.path), "duplicate closure path");
    }
    Ok(infos)
}

pub async fn closure(outputs: &[String]) -> Result<Vec<PathInfo>> {
    ensure!(!outputs.is_empty(), "cannot publish empty outputs");
    for output in outputs {
        validate_store_path(output)?;
    }
    let mut command = Command::new("nix");
    command
        .args([
            "--extra-experimental-features",
            "nix-command",
            "path-info",
            "--recursive",
            "--json",
        ])
        .args(outputs)
        .env("NIX_REMOTE", "daemon");
    let result = crate::server::core::process::output(
        &mut command,
        Duration::from_secs(120),
        64 * 1024 * 1024,
    )
    .await?;
    if !result.status.success() {
        let stderr = String::from_utf8_lossy(&result.stderr);
        let error = anyhow::anyhow!("querying publish closure: {stderr}");
        if stderr.contains("is not valid") || stderr.contains("don't know how to build these paths")
        {
            return Err(missing_store_path(error));
        }
        return Err(error);
    }
    let infos = parse_path_info(&result.stdout)?;
    ensure!(
        outputs
            .iter()
            .all(|output| infos.iter().any(|info| &info.path == output)),
        "closure omits a requested output"
    );
    Ok(infos)
}

#[derive(Clone)]
pub struct Endpoints {
    pub bank: Url,
    pub direct: Option<Url>,
    pub upstream: Url,
    pub pins: Option<Url>,
}

fn base_url(mut url: Url) -> Result<Url> {
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "invalid publishing endpoint"
    );
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    Ok(url)
}

fn append_segments(base: &Url, segments: &[&str]) -> Result<Url> {
    let mut url = base.clone();
    {
        let mut path = url
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid base URL for path segments"))?;
        path.pop_if_empty();
        for segment in segments {
            ensure!(
                !segment.is_empty()
                    && *segment != "."
                    && *segment != ".."
                    && !segment.contains(['/', '\\', '%', '?', '#'])
                    && !segment.chars().any(char::is_control),
                "invalid URL path segment {segment:?}"
            );
            path.push(segment);
        }
    }
    Ok(url)
}

pub fn validate_release_tag(tag: &str) -> Result<()> {
    ensure!(
        !tag.is_empty()
            && tag.len() <= 256
            && tag != "."
            && tag != ".."
            && tag != "-"
            && !tag.contains(['/', '\\', '%', '?', '#'])
            && !tag.chars().any(char::is_control),
        "invalid release tag {tag:?}"
    );
    Ok(())
}

pub fn validate_remote_path(path: &str) -> Result<Vec<&str>> {
    ensure!(
        !path.is_empty()
            && path.len() <= 512
            && !path.starts_with('/')
            && !path.ends_with('/')
            && !path.contains(['%', '?', '#', '\\'])
            && !path.chars().any(char::is_control),
        "invalid publish remote path {path:?}"
    );
    let segments: Vec<&str> = path.split('/').collect();
    for segment in &segments {
        ensure!(
            !segment.is_empty() && *segment != "." && *segment != "..",
            "invalid publish remote path segment {segment:?}"
        );
    }
    Ok(segments)
}

pub struct Publisher {
    client: Client,
    endpoints: Endpoints,
    token: String,
}

impl Publisher {
    pub fn new(endpoints: Endpoints, token: String) -> Result<Self> {
        let configured = (|| {
            ensure!(!token.trim().is_empty(), "bank token is empty");
            Ok(Endpoints {
                bank: base_url(endpoints.bank)?,
                direct: endpoints.direct.map(base_url).transpose()?,
                upstream: base_url(endpoints.upstream)?,
                pins: endpoints.pins.map(base_url).transpose()?,
            })
        })();
        Ok(Self {
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(REQUEST_TIMEOUT)
                .build()?,
            endpoints: configured.map_err(permanent)?,
            token,
        })
    }

    pub async fn missing(&self, infos: Vec<PathInfo>, cache: &str) -> Result<Vec<PathInfo>> {
        validate_cache_name(cache).map_err(permanent)?;
        let mut checks = JoinSet::new();
        let mut pending = infos.into_iter();
        let mut own = Vec::new();
        loop {
            while checks.len() < 16 {
                let Some(info) = pending.next() else {
                    break;
                };
                let url = self
                    .endpoints
                    .upstream
                    .join(&format!("{}.narinfo", path_hash(&info.path)?))?;
                let client = self.client.clone();
                checks.spawn(async move {
                    let status = client
                        .head(url)
                        .timeout(REQUEST_TIMEOUT)
                        .send()
                        .await?
                        .status();
                    ensure!(
                        matches!(status, StatusCode::OK | StatusCode::NOT_FOUND),
                        "upstream narinfo returned {status}"
                    );
                    Ok::<_, anyhow::Error>((info, status == StatusCode::OK))
                });
            }
            let Some(result) = checks.join_next().await else {
                break;
            };
            let (info, upstream) = result??;
            if !upstream {
                own.push(info);
            }
        }
        own.sort_by(|a, b| a.path.cmp(&b.path));
        let mut missing = HashSet::new();
        for chunk in own.chunks(256) {
            let hashes = chunk
                .iter()
                .map(|info| path_hash(&info.path))
                .collect::<Result<Vec<_>>>()?;
            let response = self
                .client
                .post(self.endpoints.bank.join("_api/v1/get-missing-paths")?)
                .bearer_auth(&self.token)
                .timeout(REQUEST_TIMEOUT)
                .json(&serde_json::json!({"cache": cache, "store_path_hashes": hashes}))
                .send()
                .await?
                .error_for_status()?;
            #[derive(Deserialize)]
            struct Missing {
                missing_paths: Vec<String>,
            }
            let response: Missing =
                serde_json::from_slice(&bounded_response(response, 1024 * 1024).await?)?;
            for hash in response.missing_paths {
                ensure!(
                    hashes.contains(&hash.as_str()),
                    "bank returned an unrequested path hash"
                );
                missing.insert(hash);
            }
        }
        own.retain(|info| missing.contains(path_hash(&info.path).expect("validated path")));
        Ok(own)
    }

    fn upload_endpoint(&self, size: u64) -> Result<Url> {
        let endpoint = if size > DIRECT_UPLOAD_BYTES {
            self.endpoints
                .direct
                .as_ref()
                .context("uploads over 95 MB require publish.direct-endpoint")
                .map_err(permanent)?
        } else {
            &self.endpoints.bank
        };
        Ok(endpoint.join("_api/v1/upload-path")?)
    }

    async fn upload_body(
        &self,
        info: &PathInfo,
        cache: &str,
        body: impl AsyncRead + Unpin + Send + Sync + 'static,
    ) -> Result<()> {
        let preamble = serde_json::to_vec(&info.upload_info(cache)?)?;
        let length = (preamble.len() as u64)
            .checked_add(info.nar_size)
            .context("upload size overflow")?;
        let request = self
            .client
            .put(self.upload_endpoint(length)?)
            .bearer_auth(&self.token)
            .header("X-Bank-Nar-Info-Preamble-Size", preamble.len())
            .header(reqwest::header::CONTENT_LENGTH, length)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .timeout(UPLOAD_TIMEOUT)
            .body(reqwest::Body::wrap_stream(ReaderStream::new(
                std::io::Cursor::new(preamble).chain(body),
            )));
        let response = request.send().await?.error_for_status()?;
        bounded_response(response, 64 * 1024).await?;
        Ok(())
    }

    pub async fn upload(&self, info: &PathInfo, cache: &str) -> Result<()> {
        info.upload_info(cache)?;
        let mut command = Command::new("nix-store");
        command.args(["--dump", &info.path]);
        let mut process = Process::spawn(&mut command)?;
        let stdout = process.child.stdout.take().context("NAR dump stdout")?;
        let stderr = process.child.stderr.take().context("NAR dump stderr")?;
        let result = tokio::time::timeout(UPLOAD_TIMEOUT, async {
            tokio::try_join!(
                self.upload_body(info, cache, stdout),
                async {
                    let status = process.child.wait().await?;
                    ensure!(status.success(), "NAR dump exited with {status}");
                    Ok::<_, anyhow::Error>(())
                },
                async {
                    let mut bytes = Vec::new();
                    stderr.take(65537).read_to_end(&mut bytes).await?;
                    ensure!(bytes.len() <= 65536, "NAR diagnostics exceeded 64 KiB");
                    Ok::<_, anyhow::Error>(())
                },
            )?;
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("NAR upload timed out")?;
        if result.is_err() {
            process.kill_group();
            let _ = process.child.wait().await;
        }
        result
    }

    pub async fn publish(&self, outputs: &[String], cache: &str) -> Result<usize> {
        let paths = self.missing(closure(outputs).await?, cache).await?;
        for path in &paths {
            self.upload(path, cache).await?;
        }
        Ok(paths.len())
    }

    pub async fn pin(&self, name: &str, output: &str, token: &str) -> Result<()> {
        self.pin_in_cache(None, name, output, token).await
    }

    pub async fn pin_in_cache(
        &self,
        cache: Option<&str>,
        name: &str,
        output: &str,
        token: &str,
    ) -> Result<()> {
        (|| {
            validate_pin_name(name)?;
            validate_store_path(output)?;
            ensure!(!token.trim().is_empty(), "pin token is empty");
            Ok(())
        })()
        .map_err(permanent)?;
        let url = if let Some(external) = &self.endpoints.pins {
            external.join(&format!("-/pins/{name}"))?
        } else if let Some(cache) = cache {
            validate_cache_name(cache).map_err(permanent)?;
            self.endpoints
                .bank
                .join(&format!("{cache}/-/pins/{name}"))?
        } else {
            self.endpoints.bank.join(&format!("-/pins/{name}"))?
        };
        let response = self
            .client
            .put(url)
            .bearer_auth(token)
            .timeout(REQUEST_TIMEOUT)
            .body(output.to_owned())
            .send()
            .await?
            .error_for_status()?;
        bounded_response(response, 64 * 1024).await?;
        Ok(())
    }

    /// Uploads a non-Nix artifact or Git release asset to Bank with 0-byte CAS deduplication.
    #[allow(clippy::too_many_arguments)]
    pub async fn publish_job_artifact(
        &self,
        cache: &str,
        kind: &str,
        owner: &str,
        repo: &str,
        git_ref: &str,
        remote_path: &str,
        filename: &str,
        platform: Option<&str>,
        file_path: &std::path::Path,
        size: u64,
        sha256: &str,
        blake3: &str,
    ) -> Result<()> {
        validate_cache_name(cache).map_err(permanent)?;
        let remote_segments = validate_remote_path(remote_path).map_err(permanent)?;
        if kind == "release" {
            validate_release_tag(git_ref).map_err(permanent)?;
        } else {
            validate_remote_path(git_ref).map_err(permanent)?;
        }
        ensure!(
            !filename.is_empty()
                && filename != "."
                && filename != ".."
                && !filename.contains(['/', '\\', '%', '?', '#'])
                && !filename.chars().any(char::is_control),
            "invalid publish filename {filename:?}"
        );

        let missing_res = self
            .client
            .post(append_segments(
                &self.endpoints.bank,
                &["_api", "v1", "blobs", "missing"],
            )?)
            .bearer_auth(&self.token)
            .timeout(REQUEST_TIMEOUT)
            .json(&serde_json::json!({ "cache": cache, "sha256": [sha256] }))
            .send()
            .await;

        let already_stored = match missing_res {
            Ok(resp) if resp.status().is_success() => {
                let raw = bounded_response(resp, 64 * 1024).await.unwrap_or_default();
                serde_json::from_slice::<serde_json::Value>(&raw)
                    .ok()
                    .and_then(|v| v["missing"].as_array().map(|a| a.is_empty()))
                    .unwrap_or(false)
            }
            _ => false,
        };

        if already_stored {
            let commit_path = if kind == "release" {
                format!("releases/{owner}/{repo}/{git_ref}/{filename}")
            } else {
                remote_path.to_owned()
            };
            let commit_url = append_segments(
                &self.endpoints.bank,
                &["_api", "v1", "artifacts", cache, "commit"],
            )
            .map_err(permanent)?;
            let res = self
                .client
                .post(commit_url)
                .bearer_auth(&self.token)
                .timeout(REQUEST_TIMEOUT)
                .json(&serde_json::json!({
                    "sha256": sha256,
                    "path": commit_path,
                    "kind": kind,
                    "content_type": "application/octet-stream",
                    "repo": format!("{owner}/{repo}"),
                    "ref": git_ref,
                    "platform": platform,
                    "immutable": kind == "release",
                }))
                .send()
                .await?
                .error_for_status()?;
            bounded_response(res, 64 * 1024).await?;
            return Ok(());
        }

        let base = if size > DIRECT_UPLOAD_BYTES {
            self.endpoints
                .direct
                .as_ref()
                .context("uploads over 95 MB require publish.direct-endpoint")
                .map_err(permanent)?
        } else {
            &self.endpoints.bank
        };
        let url = if kind == "release" {
            append_segments(base, &[cache, "releases", owner, repo, git_ref, filename])
                .map_err(permanent)?
        } else {
            let mut segs = Vec::with_capacity(2 + remote_segments.len());
            segs.push(cache);
            segs.push("files");
            segs.extend(remote_segments);
            append_segments(base, &segs).map_err(permanent)?
        };

        let file = tokio::fs::File::open(file_path).await?;
        let mut req = self
            .client
            .put(url)
            .bearer_auth(&self.token)
            .timeout(UPLOAD_TIMEOUT)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .header(reqwest::header::CONTENT_LENGTH, size)
            .header("X-Bank-Sha256", sha256)
            .header("X-Bank-Blake3", blake3)
            .header("X-Bank-Repo", format!("{owner}/{repo}"))
            .header("X-Bank-Ref", git_ref)
            .header("X-Bank-Kind", kind);
        if let Some(p) = platform {
            req = req.header("X-Bank-Platform", p);
        }
        let res = req
            .body(reqwest::Body::wrap_stream(ReaderStream::new(file)))
            .send()
            .await?
            .error_for_status()?;
        bounded_response(res, 64 * 1024).await?;
        Ok(())
    }

    pub async fn set_release_latest(
        &self,
        cache: &str,
        owner: &str,
        repo: &str,
        tag: &str,
    ) -> Result<()> {
        validate_cache_name(cache).map_err(permanent)?;
        validate_release_tag(tag).map_err(permanent)?;
        let url = append_segments(
            &self.endpoints.bank,
            &[cache, "releases", owner, repo, "-", "refs", "latest"],
        )
        .map_err(permanent)?;
        let res = self
            .client
            .put(url)
            .bearer_auth(&self.token)
            .timeout(REQUEST_TIMEOUT)
            .json(&serde_json::json!({ "target": tag }))
            .send()
            .await?
            .error_for_status()?;
        bounded_response(res, 64 * 1024).await?;
        Ok(())
    }
}

async fn bounded_response(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            chunk.len() <= limit.saturating_sub(bytes.len()),
            "publishing response exceeded {limit} bytes"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        body::{Body, to_bytes},
        extract::{Path, State},
        http::HeaderMap,
        routing::{head, post, put},
    };
    use serde_json::{Value, json};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    #[derive(Default)]
    struct Mock {
        fail: AtomicUsize,
        unknown: AtomicBool,
        leaked: AtomicBool,
        active: AtomicUsize,
        peak: AtomicUsize,
        queries: Mutex<Vec<Value>>,
        uploads: Mutex<Vec<(UploadInfo, Vec<u8>)>>,
        pins: Mutex<Vec<(String, String)>>,
    }

    async fn upstream(
        State(state): State<Arc<Mock>>,
        Path(hash): Path<String>,
        headers: HeaderMap,
    ) -> StatusCode {
        state
            .leaked
            .fetch_or(headers.contains_key("authorization"), Ordering::SeqCst);
        let active = state.active.fetch_add(1, Ordering::SeqCst) + 1;
        state.peak.fetch_max(active, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(10)).await;
        state.active.fetch_sub(1, Ordering::SeqCst);
        match state.fail.load(Ordering::SeqCst) {
            1 => StatusCode::SERVICE_UNAVAILABLE,
            2 => StatusCode::TEMPORARY_REDIRECT,
            _ if hash.starts_with('0') => StatusCode::OK,
            _ => StatusCode::NOT_FOUND,
        }
    }

    async fn missing(
        State(state): State<Arc<Mock>>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        assert_eq!(headers["authorization"], "Bearer push-secret");
        state.queries.lock().unwrap().push(body.clone());
        let paths: Vec<_> = if state.unknown.load(Ordering::SeqCst) {
            vec![json!("9".repeat(32))]
        } else {
            body["store_path_hashes"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|hash| !hash.as_str().unwrap().starts_with('1'))
                .cloned()
                .collect()
        };
        Json(json!({"missing_paths": paths}))
    }

    async fn upload(State(state): State<Arc<Mock>>, headers: HeaderMap, body: Body) -> StatusCode {
        assert_eq!(headers["authorization"], "Bearer push-secret");
        let prefix: usize = headers["x-bank-nar-info-preamble-size"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let body = to_bytes(body, 1024 * 1024).await.unwrap();
        assert_eq!(body.len().to_string(), headers["content-length"]);
        let info: UploadInfo = serde_json::from_slice(&body[..prefix]).unwrap();
        assert_eq!(info.nar_size as usize, body.len() - prefix);
        state
            .uploads
            .lock()
            .unwrap()
            .push((info, body[prefix..].to_vec()));
        StatusCode::OK
    }

    async fn pin(
        State(state): State<Arc<Mock>>,
        Path(name): Path<String>,
        headers: HeaderMap,
        body: String,
    ) -> StatusCode {
        assert_eq!(headers["authorization"], "Bearer pin-secret");
        state.pins.lock().unwrap().push((name, body));
        StatusCode::NO_CONTENT
    }

    async fn fixture() -> Result<(Arc<Mock>, Publisher, tokio::task::AbortHandle)> {
        let state = Arc::new(Mock::default());
        let app = Router::new()
            .route("/upstream/{hash}", head(upstream))
            .route("/base/_api/v1/get-missing-paths", post(missing))
            .route("/base/_api/v1/upload-path", put(upload))
            .route("/pins/-/pins/{name}", put(pin))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let task = tokio::spawn(async {
            axum::serve(listener, app).await.unwrap();
        });
        let publisher = Publisher::new(
            Endpoints {
                bank: base.join("base")?,
                direct: Some(base.join("direct/")?),
                upstream: base.join("upstream")?,
                pins: Some(base.join("pins/")?),
            },
            "push-secret".into(),
        )?;
        Ok((state, publisher, task.abort_handle()))
    }

    fn info(hash: char) -> PathInfo {
        PathInfo {
            path: format!("/nix/store/{}-fixture", hash.to_string().repeat(32)),
            nar_hash: format!("sha256-{}", STANDARD.encode([0; 32])),
            nar_size: 3,
            references: vec![],
            deriver: None,
            signatures: vec![],
            ca: None,
        }
    }

    #[tokio::test]
    async fn filters_both_caches_streams_bank_wire_format_and_uses_separate_pin_auth() -> Result<()>
    {
        let (state, publisher, task) = fixture().await?;
        let mut own = info('2');
        own.references = vec![info('0').path];
        own.deriver = Some(format!("{}.drv", own.path));
        let result = publisher
            .missing(vec![info('0'), info('1'), own.clone()], "team+packages")
            .await?;
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].path, own.path);
        assert!(!state.leaked.load(Ordering::SeqCst));
        assert_eq!(
            state.queries.lock().unwrap()[0]["store_path_hashes"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        publisher
            .upload_body(&own, "team+packages", std::io::Cursor::new(b"nar".to_vec()))
            .await?;
        {
            let uploads = state.uploads.lock().unwrap();
            assert_eq!(uploads[0].0.nar_hash, format!("sha256:{}", "00".repeat(32)));
            assert_eq!(
                uploads[0].0.references,
                vec![info('0').path.trim_start_matches("/nix/store/")]
            );
            assert_eq!(uploads[0].1, b"nar");
            assert_eq!(
                uploads[0].0.deriver.as_deref(),
                Some(format!("{}.drv", own.path.trim_start_matches("/nix/store/")).as_str())
            );
        }
        publisher
            .pin("kernel+x86_64-linux", &own.path, "pin-secret")
            .await?;
        assert_eq!(
            state.pins.lock().unwrap().as_slice(),
            &[("kernel+x86_64-linux".to_owned(), own.path)]
        );
        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn head_checks_are_bounded_and_uncertain_responses_fail_closed() -> Result<()> {
        let (state, publisher, task) = fixture().await?;
        let infos: Vec<_> = (0..40)
            .map(|n| {
                let mut value = info('2');
                value.path.push_str(&n.to_string());
                value
            })
            .collect();
        assert_eq!(publisher.missing(infos, "packages").await?.len(), 40);
        assert!((2..=16).contains(&state.peak.load(Ordering::SeqCst)));
        let queries = state.queries.lock().unwrap().len();
        for status in [1, 2] {
            state.fail.store(status, Ordering::SeqCst);
            assert!(
                publisher
                    .missing(vec![info('2')], "packages")
                    .await
                    .is_err()
            );
        }
        assert_eq!(queries, state.queries.lock().unwrap().len());
        state.fail.store(0, Ordering::SeqCst);
        state.unknown.store(true, Ordering::SeqCst);
        assert!(
            publisher
                .missing(vec![info('2')], "packages")
                .await
                .is_err()
        );
        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn client_errors_and_configuration_are_permanent_but_overload_is_not() -> Result<()> {
        let status = Arc::new(AtomicUsize::new(401));
        let shared = status.clone();
        let app = Router::new().route(
            "/-/pins/{name}",
            put(move || {
                let status = shared.clone();
                async move { StatusCode::from_u16(status.load(Ordering::SeqCst) as u16).unwrap() }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let server = tokio::spawn(async { axum::serve(listener, app).await.unwrap() });
        let endpoints = |bank: Url| Endpoints {
            bank,
            direct: None,
            upstream: Url::parse("https://cache.nixos.org/").unwrap(),
            pins: None,
        };
        let publisher = Publisher::new(endpoints(base), "push-secret".into())?;
        let output = info('1').path;
        for (code, expected) in [
            (401, true),
            (404, true),
            (408, false),
            (429, false),
            (503, false),
        ] {
            status.store(code, Ordering::SeqCst);
            let error = publisher
                .pin("pkg", &output, "pin-secret")
                .await
                .unwrap_err();
            assert_eq!(is_permanent(&error), expected, "{code}");
        }
        assert!(is_permanent(
            &publisher.pin("bad/name", &output, "pin").await.unwrap_err()
        ));
        assert!(is_permanent(
            &publisher
                .upload_endpoint(DIRECT_UPLOAD_BYTES + 1)
                .unwrap_err()
        ));
        assert!(is_permanent(
            &Publisher::new(endpoints(Url::parse("http://127.0.0.1:1/")?), " ".into())
                .err()
                .unwrap()
        ));
        let refused = Publisher::new(endpoints(Url::parse("http://127.0.0.1:1/")?), "t".into())?;
        assert!(!is_permanent(
            &refused.pin("pkg", &output, "pin").await.unwrap_err()
        ));
        server.abort();
        Ok(())
    }

    #[test]
    fn path_metadata_hashes_names_and_direct_threshold_are_validated() -> Result<()> {
        let info = info('2');
        let entry =
            json!({"narHash": info.nar_hash, "narSize": 3, "references": [], "signatures": []});
        let mut map = serde_json::Map::new();
        map.insert(info.path.clone(), entry.clone());
        assert_eq!(
            parse_path_info(&serde_json::to_vec(&map)?)?[0].path,
            info.path
        );
        let mut array_entry = entry;
        array_entry["path"] = info.path.clone().into();
        assert_eq!(
            parse_path_info(&serde_json::to_vec(&vec![array_entry])?)?[0].path,
            info.path
        );
        assert!(sha256_hex("sha256-YQ==").is_err());
        assert!(validate_cache_name(".bad").is_err());
        assert!(validate_cache_name("bad.dot").is_err());
        assert!(validate_cache_name("team+ok").is_ok());
        assert!(validate_pin_name("../bad").is_err());
        assert!(base_url(Url::parse("https://secret@example.org/")?).is_err());
        let mut publisher = Publisher::new(
            Endpoints {
                bank: Url::parse("https://public.example/base")?,
                direct: Some(Url::parse("http://direct.example/")?),
                upstream: Url::parse("https://upstream.example/")?,
                pins: None,
            },
            "secret".into(),
        )?;
        assert_eq!(
            publisher.upload_endpoint(DIRECT_UPLOAD_BYTES)?.host_str(),
            Some("public.example")
        );
        assert_eq!(
            publisher
                .upload_endpoint(DIRECT_UPLOAD_BYTES + 1)?
                .host_str(),
            Some("direct.example")
        );
        publisher.endpoints.direct = None;
        assert!(publisher.upload_endpoint(DIRECT_UPLOAD_BYTES + 1).is_err());
        for bad in [
            "", "/a", "a/", "a//b", "a/./b", "a/../b", "a?b", "a#b", "a%2fb",
        ] {
            assert!(validate_remote_path(bad).is_err(), "{bad:?}");
        }
        assert_eq!(
            validate_remote_path("ci/team/app/v1.0/bin")?,
            vec!["ci", "team", "app", "v1.0", "bin"]
        );
        Ok(())
    }

    #[tokio::test]
    async fn publish_job_artifact_requires_direct_endpoint_over_95mb_and_validates_segments()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("asset.bin");
        std::fs::write(&file, b"payload")?;
        let sha256 = "00".repeat(32);
        let blake3 = "11".repeat(32);
        let publisher = Publisher::new(
            Endpoints {
                bank: Url::parse("http://127.0.0.1:1/")?,
                direct: None,
                upstream: Url::parse("https://cache.nixos.org/")?,
                pins: None,
            },
            "secret".into(),
        )?;

        // Over 95 MB without direct-endpoint must fail permanently before upload.
        let err = publisher
            .publish_job_artifact(
                "releases",
                "file",
                "team",
                "app",
                "v1.0",
                "ci/team/app/v1.0/asset.bin",
                "asset.bin",
                None,
                &file,
                DIRECT_UPLOAD_BYTES + 1,
                &sha256,
                &blake3,
            )
            .await
            .unwrap_err();
        assert!(is_permanent(&err));
        assert!(format!("{err:#}").contains("publish.direct-endpoint"));

        // Invalid path characters rejected permanently.
        let err = publisher
            .publish_job_artifact(
                "releases",
                "file",
                "team",
                "app",
                "v1.0",
                "ci/team/../evil",
                "evil",
                None,
                &file,
                7,
                &sha256,
                &blake3,
            )
            .await
            .unwrap_err();
        assert!(is_permanent(&err));

        // Slashed release tag rejected permanently before network call.
        let err = publisher
            .publish_job_artifact(
                "releases",
                "release",
                "team",
                "app",
                "pkg/v1.0",
                "releases/team/app/pkg/v1.0/asset.bin",
                "asset.bin",
                None,
                &file,
                7,
                &sha256,
                &blake3,
            )
            .await
            .unwrap_err();
        assert!(is_permanent(&err));
        Ok(())
    }
}
