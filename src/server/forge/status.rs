use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::server::forge::{
    cast::{Cast, Page, Repo, bounded},
    config::{Config, Instance, Kind, token},
};

const OWNERS: usize = 10_000;
const ATTEMPTS: u32 = 8;

pub enum Outcome {
    Accepted(Value),
    Retry { error: String, delay: Duration },
    Rejected(String),
}

pub fn delay(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let retry = headers
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            value
                .parse::<u64>()
                .ok()
                .map(Duration::from_secs)
                .or_else(|| {
                    httpdate::parse_http_date(value)
                        .ok()?
                        .duration_since(SystemTime::now())
                        .ok()
                })
        })
        .map(|duration| duration.min(Duration::from_secs(86400)));
    let reset = (headers
        .get("x-ratelimit-remaining")
        .is_some_and(|value| value == "0"))
    .then(|| {
        headers
            .get("x-ratelimit-reset")?
            .to_str()
            .ok()?
            .parse::<u64>()
            .ok()
    })
    .flatten()
    .map(|seconds| {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        Duration::from_secs(seconds.saturating_sub(now).clamp(1, 86400))
    });
    retry.into_iter().chain(reset).max()
}

struct Store {
    directory: PathBuf,
    cursor: i64,
    owners: HashMap<String, String>,
    order: VecDeque<String>,
    /// Unix milliseconds before which no forge request is sent, after a rate limit.
    paused_until: std::sync::atomic::AtomicI64,
    /// Forge instances whose statuses have been brought up to date.
    instances: std::collections::BTreeSet<String>,
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |time| {
            i64::try_from(time.as_millis()).unwrap_or(i64::MAX)
        })
}

fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    let directory = path.parent().context("state path has no directory")?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    std::io::Write::write_all(&mut file, bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

impl Store {
    fn open(directory: &Path) -> Result<Self> {
        std::fs::create_dir_all(directory)?;
        let cursor = match std::fs::read_to_string(directory.join("cursor")) {
            Ok(text) => text.trim().parse().context("invalid stored cursor")?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error.into()),
        };
        let order: VecDeque<(String, String)> = match std::fs::read(directory.join("owners.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("invalid stored owners")?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => VecDeque::new(),
            Err(error) => return Err(error.into()),
        };
        let paused_until = match std::fs::read_to_string(directory.join("paused-until")) {
            Ok(text) => text.trim().parse().context("invalid stored pause")?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error.into()),
        };
        let instances = match std::fs::read(directory.join("instances.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("invalid stored instances")?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            directory: directory.into(),
            cursor,
            owners: order.iter().cloned().collect(),
            order: order.into_iter().map(|(commit, _)| commit).collect(),
            paused_until: std::sync::atomic::AtomicI64::new(paused_until),
            instances,
        })
    }

    /// Holds forge requests until `until` (Unix milliseconds), across restarts.
    fn pause(&self, until: i64) -> Result<()> {
        if until > self.paused_until.load(std::sync::atomic::Ordering::SeqCst) {
            self.paused_until
                .store(until, std::sync::atomic::Ordering::SeqCst);
            write_atomically(
                &self.directory.join("paused-until"),
                until.to_string().as_bytes(),
            )?;
        }
        Ok(())
    }

    fn own(&mut self, commit: &str, run: &str) {
        if self.owners.insert(commit.into(), run.into()).is_none() {
            self.order.push_back(commit.into());
            while self.order.len() > OWNERS {
                if let Some(oldest) = self.order.pop_front() {
                    self.owners.remove(&oldest);
                }
            }
        }
    }

    fn save(&self) -> Result<()> {
        let owners: Vec<(&String, &String)> = self
            .order
            .iter()
            .filter_map(|commit| Some((commit, self.owners.get(commit)?)))
            .collect();
        write_atomically(
            &self.directory.join("owners.json"),
            &serde_json::to_vec(&owners)?,
        )?;
        write_atomically(
            &self.directory.join("instances.json"),
            &serde_json::to_vec(&self.instances)?,
        )?;
        write_atomically(
            &self.directory.join("cursor"),
            self.cursor.to_string().as_bytes(),
        )
    }
}

pub struct Follower {
    config: Arc<Config>,
    cast: Cast,
    client: reqwest::Client,
    store: Store,
    repos: HashMap<String, Repo>,
    retry_cap: Duration,
}

struct Target<'a> {
    instance: &'a Instance,
    owner: String,
    name: String,
}

struct ExternalAssetLink {
    name: String,
    url: String,
    sha256: Option<String>,
}

fn validate_external_link(
    name: &str,
    raw_url: &str,
    sha256: Option<&str>,
) -> Result<ExternalAssetLink> {
    let name = name.trim();
    ensure!(
        !name.is_empty()
            && name.len() <= 255
            && !name.contains('/')
            && !name.chars().any(char::is_control),
        "invalid external asset name {name:?}"
    );
    let parsed = url::Url::parse(raw_url)
        .with_context(|| format!("invalid external asset URL for {name:?}"))?;
    ensure!(
        matches!(parsed.scheme(), "http" | "https")
            && parsed.host_str().is_some()
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && !raw_url.chars().any(char::is_control),
        "external asset URL must be HTTP(S) without embedded credentials"
    );
    let sha256 = match sha256 {
        Some(raw) => {
            let trimmed = raw.trim();
            ensure!(
                !trimmed.is_empty()
                    && trimmed.len() <= 128
                    && trimmed.bytes().all(|b| b.is_ascii_graphic()),
                "invalid sha256 checksum for external asset {name:?}"
            );
            Some(trimmed.to_owned())
        }
        None => None,
    };
    Ok(ExternalAssetLink {
        name: name.to_owned(),
        url: parsed.into(),
        sha256,
    })
}

fn external_links(
    event: &Value,
    link_only: bool,
    artifact_names: &[String],
    public_url: &url::Url,
) -> Result<Vec<ExternalAssetLink>> {
    let data = &event["data"];
    let mut links = Vec::new();
    for key in ["external_assets", "links"] {
        if let Some(entries) = data[key].as_array() {
            for entry in entries {
                let name = entry["name"]
                    .as_str()
                    .context("external asset entry needs name")?;
                let raw_url = entry["url"]
                    .as_str()
                    .or_else(|| entry["external_url"].as_str())
                    .context("external asset entry needs url or external_url")?;
                let sha256 = entry["sha256"].as_str();
                links.push(validate_external_link(name, raw_url, sha256)?);
            }
        }
    }
    if links.is_empty() && link_only && !artifact_names.is_empty() {
        let base_override = match data["assets_base_url"].as_str() {
            Some(raw) => {
                let mut u = url::Url::parse(raw).context("invalid data.assets_base_url")?;
                if !u.path().ends_with('/') {
                    u.set_path(&format!("{}/", u.path()));
                }
                Some(u)
            }
            None => None,
        };
        let job = text(event, "job_id");
        for name in artifact_names {
            let file = crate::server::core::artifacts::file_name(name);
            let url = match &base_override {
                Some(base) => base.join(&file)?,
                None => {
                    ensure!(
                        !job.is_empty(),
                        "the emit has no job_id for its external asset links"
                    );
                    public_url.join(&format!("api/v1/jobs/{job}/artifacts/{name}"))?
                }
            };
            links.push(validate_external_link(&file, url.as_str(), None)?);
        }
    }
    Ok(links)
}

fn append_asset_links(base_body: &str, links: &[ExternalAssetLink]) -> String {
    if links.is_empty() {
        return base_body.to_owned();
    }
    let mut out = base_body.trim_end().to_owned();
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str("### Assets\n");
    for link in links {
        match &link.sha256 {
            Some(sha) => out.push_str(&format!(
                "- [{}]({}) (`sha256: {}`)\n",
                link.name, link.url, sha
            )),
            None => out.push_str(&format!("- [{}]({})\n", link.name, link.url)),
        }
    }
    out
}

/// The artifact names a release emit attaches: all with `artifacts = true`, or the listed ones.
fn assets(event: &Value) -> Result<Vec<String>> {
    let available: Vec<&Value> = event["artifacts"]
        .as_array()
        .map(|artifacts| artifacts.iter().collect())
        .unwrap_or_default();
    let find = |name: &str| available.iter().find(|artifact| artifact["name"] == name);
    let names: Vec<String> = match &event["data"]["artifacts"] {
        Value::Null | Value::Bool(false) => Vec::new(),
        Value::Bool(true) => available
            .iter()
            .filter_map(|artifact| artifact["name"].as_str().map(str::to_owned))
            .collect(),
        Value::Array(wanted) => wanted
            .iter()
            .map(|name| {
                let name = name
                    .as_str()
                    .context("data.artifacts lists artifact names")?;
                ensure!(
                    find(name).is_some(),
                    "release asset {name} is not an artifact of job {}",
                    text(event, "job")
                );
                Ok(name.to_owned())
            })
            .collect::<Result<_>>()?,
        _ => anyhow::bail!("data.artifacts must be true or a list of artifact names"),
    };
    if event["data"]["nix_linked"] != json!(true) {
        for name in &names {
            if let Some(file) = find(name).and_then(|artifact| artifact["nix_linked"][0].as_str()) {
                anyhow::bail!(
                    "artifact {name} has files that need /nix/store on the target host, such as {file}; set nix_linked = true in the release emit to attach it anyway"
                );
            }
        }
    }
    Ok(names)
}

fn text(event: &Value, key: &str) -> String {
    event[key].as_str().unwrap_or_default().to_owned()
}

fn describe(text: &str) -> String {
    let mut text: String = text
        .chars()
        .filter(|character| !character.is_control())
        .collect();
    if text.chars().count() > 140 {
        text = text.chars().take(137).collect::<String>() + "...";
    }
    text
}

impl Follower {
    pub fn new(config: Arc<Config>, cast: Cast) -> Result<Self> {
        let store = Store::open(&config.state_directory)?;
        Ok(Self {
            config,
            cast,
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(600))
                .user_agent(concat!("cast-forge/", env!("CARGO_PKG_VERSION")))
                .build()?,
            store,
            repos: HashMap::new(),
            retry_cap: Duration::from_secs(600),
        })
    }

    pub fn with_retry_cap(mut self, cap: Duration) -> Self {
        self.retry_cap = cap;
        self
    }

    pub fn cursor(&self) -> i64 {
        self.store.cursor
    }

    pub async fn run(mut self, mut stopped: watch::Receiver<bool>) {
        loop {
            tokio::select! {
                _ = stopped.changed() => break,
                result = self.step(Duration::from_secs(30)) => {
                    if let Err(error) = result {
                        tracing::warn!(%error, "following the cast feed");
                        tokio::select! {
                            _ = stopped.changed() => break,
                            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                        }
                    }
                }
            }
        }
    }

    pub async fn step(&mut self, wait: Duration) -> Result<usize> {
        let configured: std::collections::BTreeSet<String> =
            self.config.forges.keys().cloned().collect();
        if configured != self.store.instances {
            let added: std::collections::BTreeSet<String> = configured
                .difference(&self.store.instances)
                .cloned()
                .collect();
            if !added.is_empty() && self.store.cursor > 0 {
                tracing::info!(?added, "new forge instances; posting the current statuses");
                self.resync(Some(&added)).await?;
            }
            self.store.instances = configured;
            self.store.save()?;
        }
        let (events, cursor) = match self.cast.feed(self.store.cursor, wait).await? {
            Page::Gone { cursor } => {
                tracing::warn!(
                    expired = self.store.cursor,
                    resume = cursor,
                    "feed cursor expired; resynchronising from the runs list"
                );
                self.resync(None).await?;
                self.store.cursor = cursor;
                self.store.save()?;
                return Ok(0);
            }
            Page::Events { events, cursor } => (events, cursor),
        };
        if !events.is_empty() {
            self.repos.clear();
        }
        for event in &events {
            if let Err(error) = self.handle(event).await {
                tracing::warn!(seq = %event["seq"], %error, "handling a feed event");
            }
            if let Some(seq) = event["seq"].as_i64() {
                self.store.cursor = seq;
                self.store.save()?;
            }
        }
        self.store.cursor = self.store.cursor.max(cursor);
        self.store.save()?;
        Ok(events.len())
    }

    /// Posts the aggregate status of the newest run of each commit of every repository
    /// this adapter serves, for the events an expired cursor skipped.
    async fn resync(&mut self, only: Option<&std::collections::BTreeSet<String>>) -> Result<()> {
        let config = self.config.clone();
        self.repos.clear();
        for repo in self.cast.repos().await? {
            let Some(target) = Self::target(&config, &repo)? else {
                continue;
            };
            if let Some(only) = only
                && !config.forges.iter().any(|(name, instance)| {
                    only.contains(name) && std::ptr::eq(instance, target.instance)
                })
            {
                continue;
            }
            let mut seen = std::collections::HashSet::new();
            for run in self.cast.runs(&repo.owner, &repo.name).await? {
                let (id, commit) = (text(&run, "id"), text(&run, "commit"));
                if crate::server::core::git::validate_object_id(&commit).is_err()
                    || !seen.insert(commit.clone())
                {
                    continue;
                }
                self.store.own(&commit, &id);
                let (state, description) = match text(&run, "status").as_str() {
                    "queued" => ("pending", "Build is queued"),
                    "evaluating" | "building" => ("pending", "Build is running"),
                    "succeeded" => ("success", "All jobs succeeded or were cached"),
                    "cancelled" => ("failure", "Build cancelled"),
                    _ => ("failure", "Build failed"),
                };
                let payload = json!({
                    "state": state,
                    "description": description,
                    "context": target.instance.status_context,
                    "target_url": self.config.public_url().join(&format!("runs/{id}"))?,
                });
                let path = format!("repos/{}/{}/statuses/{commit}", target.owner, target.name);
                self.deliver(target.instance, &path, &payload).await?;
            }
        }
        Ok(())
    }

    async fn repository(&mut self, name: &str) -> Result<Option<Repo>> {
        if !self.repos.contains_key(name) {
            self.repos = self
                .cast
                .repos()
                .await?
                .into_iter()
                .map(|repo| (format!("{}/{}", repo.owner, repo.name), repo))
                .collect();
        }
        Ok(self.repos.get(name).cloned())
    }

    fn target<'a>(config: &'a Config, repo: &Repo) -> Result<Option<Target<'a>>> {
        let mut selected = None;
        for instance in config.forges.values() {
            if let Some((owner, name)) = instance.repository(&repo.url) {
                ensure!(
                    selected.is_none(),
                    "repository {}/{} matches several forge instances",
                    repo.owner,
                    repo.name
                );
                selected = Some(Target {
                    instance,
                    owner,
                    name,
                });
            }
        }
        Ok(selected)
    }

    async fn handle(&mut self, event: &Value) -> Result<()> {
        let kind = text(event, "kind");
        let (run, commit) = (text(event, "run"), text(event, "commit"));
        crate::server::core::git::validate_object_id(&commit)?;
        let Some(repo) = self.repository(&text(event, "repo")).await? else {
            return Ok(());
        };
        let config = self.config.clone();
        let Some(target) = Self::target(&config, &repo)? else {
            return Ok(());
        };
        if kind == "emit" {
            return self.emit(&target, event).await;
        }
        if kind == "run.created" {
            self.store.own(&commit, &run);
        } else if self
            .store
            .owners
            .get(&commit)
            .is_some_and(|owner| owner != &run)
        {
            return Ok(());
        } else {
            self.store.own(&commit, &run);
        }
        for (context, state, description) in statuses(target.instance, event) {
            let payload = json!({
                "state": state,
                "description": describe(&description),
                "context": context,
                "target_url": self.config.public_url().join(&format!("runs/{run}"))?,
            });
            let path = format!("repos/{}/{}/statuses/{commit}", target.owner, target.name);
            self.deliver(target.instance, &path, &payload).await?;
        }
        Ok(())
    }

    async fn deliver(&self, instance: &Instance, path: &str, payload: &Value) -> Result<Value> {
        let mut attempt = 0;
        loop {
            let held = self
                .store
                .paused_until
                .load(std::sync::atomic::Ordering::SeqCst)
                - now_millis();
            if held > 0 {
                let held = Duration::from_millis(held.unsigned_abs()).min(self.retry_cap);
                tracing::info!(?held, "forge rate limit; waiting before the next request");
                tokio::time::sleep(held).await;
            }
            let outcome = self
                .send(instance, |client, url| client.post(url).json(payload), path)
                .await;
            let (error, wait) = match outcome {
                Ok(Outcome::Accepted(body)) => return Ok(body),
                Ok(Outcome::Rejected(error)) => bail!(error),
                Ok(Outcome::Retry { error, delay }) => (error, delay),
                Err(error) => (format!("{error:#}"), Duration::ZERO),
            };
            attempt = (attempt + 1).min(ATTEMPTS);
            if !wait.is_zero() {
                let requested = i64::try_from(wait.min(self.retry_cap).as_millis()).unwrap_or(0);
                self.store.pause(now_millis() + requested)?;
            }
            let wait = wait
                .max(Duration::from_secs(1 << attempt.min(8)))
                .min(self.retry_cap);
            tracing::warn!(%error, ?wait, "forge request failed; retrying");
            if self
                .store
                .paused_until
                .load(std::sync::atomic::Ordering::SeqCst)
                <= now_millis()
            {
                tokio::time::sleep(wait).await;
            }
        }
    }

    async fn send(
        &self,
        instance: &Instance,
        build: impl FnOnce(&reqwest::Client, url::Url) -> reqwest::RequestBuilder,
        path: &str,
    ) -> Result<Outcome> {
        let url = instance.api_endpoint.join(path)?;
        let request = self.authorize(instance, build(&self.client, url)).await?;
        let response = request.send().await.map_err(|error| {
            anyhow::anyhow!(
                "forge HTTP {}",
                if error.is_timeout() {
                    "request timed out"
                } else if error.is_connect() {
                    "connection failed"
                } else {
                    "transport failed"
                }
            )
        })?;
        let code = response.status();
        if code.is_success() {
            let body = bounded(response, 1024 * 1024).await?;
            return Ok(Outcome::Accepted(
                serde_json::from_slice(&body).unwrap_or(Value::Null),
            ));
        }
        let requested = delay(response.headers());
        let error = format!("forge returned HTTP {}", code.as_u16());
        let retry = code == reqwest::StatusCode::TOO_MANY_REQUESTS
            || code.is_server_error()
            || requested.is_some();
        Ok(if retry {
            Outcome::Retry {
                error,
                delay: requested.unwrap_or_default(),
            }
        } else {
            Outcome::Rejected(error)
        })
    }

    async fn authorize(
        &self,
        instance: &Instance,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder> {
        let path = instance
            .token_file
            .as_ref()
            .context("this forge instance has no token-file")?;
        let token = token(path).await?;
        let prefix = if instance.kind == Kind::Github {
            "Bearer"
        } else {
            "token"
        };
        let mut authorization =
            reqwest::header::HeaderValue::from_str(&format!("{prefix} {token}"))?;
        authorization.set_sensitive(true);
        let mut request = request.header(reqwest::header::AUTHORIZATION, authorization);
        if instance.kind == Kind::Github {
            request = request
                .header("accept", "application/vnd.github+json")
                .header("x-github-api-version", "2022-11-28");
        }
        Ok(request)
    }

    async fn emit(&self, target: &Target<'_>, event: &Value) -> Result<()> {
        if event["trusted"] == json!(false) {
            tracing::warn!(job = %event["job"], "refusing an emit from an untrusted run");
            return Ok(());
        }
        match event["event"].as_str() {
            Some("release") => self.release(target, event).await,
            Some("comment") => self.comment(target, event).await,
            Some(other) => {
                tracing::debug!(event = other, "ignoring an emit cast-forge does not handle");
                Ok(())
            }
            None => Ok(()),
        }
    }

    async fn comment(&self, target: &Target<'_>, event: &Value) -> Result<()> {
        let body = event["data"]["body"]
            .as_str()
            .context("a comment emit needs data.body")?;
        ensure!(
            !body.trim().is_empty() && body.len() <= 64 * 1024,
            "comment bodies are 1 byte to 64 KiB"
        );
        let Some(change) = event["change"]["id"].as_str() else {
            tracing::debug!(job = %event["job"], "ignoring a comment emit outside a change");
            return Ok(());
        };
        ensure!(
            change.bytes().all(|byte| byte.is_ascii_digit()),
            "comments need a numeric change id"
        );
        let path = format!(
            "repos/{}/{}/issues/{change}/comments",
            target.owner, target.name
        );
        self.deliver(target.instance, &path, &json!({ "body": body }))
            .await?;
        Ok(())
    }

    async fn release(&self, target: &Target<'_>, event: &Value) -> Result<()> {
        let data = &event["data"];
        let tag = data["tag"]
            .as_str()
            .context("a release emit needs data.tag")?;
        ensure!(
            !tag.is_empty() && tag.len() <= 255 && !tag.chars().any(char::is_control),
            "invalid release tag"
        );
        let link_only = data["link_only"]
            .as_bool()
            .unwrap_or(target.instance.release_link_only);
        let assets = assets(event)?;
        let links = external_links(event, link_only, &assets, self.config.public_url())?;
        let release_body = append_asset_links(data["body"].as_str().unwrap_or_default(), &links);
        let body = json!({
            "tag_name": tag,
            "name": data["name"].as_str().unwrap_or(tag),
            "body": release_body,
            "target_commitish": text(event, "commit"),
            "draft": data["draft"].as_bool().unwrap_or(false),
            "prerelease": data["prerelease"].as_bool().unwrap_or(false),
        });
        let path = format!("repos/{}/{}/releases", target.owner, target.name);
        let created = self.deliver(target.instance, &path, &body).await?;
        if target.instance.kind == Kind::Gitea {
            for link in &links {
                self.register_external_asset(target, &created, link).await?;
            }
        }
        if link_only || assets.is_empty() {
            return Ok(());
        }
        let job = text(event, "job_id");
        ensure!(!job.is_empty(), "the emit has no job_id for its assets");
        let directory = tempfile::tempdir()?;
        for name in assets {
            let archive = directory
                .path()
                .join(crate::server::core::artifacts::file_name(&name));
            let size = self.cast.artifact(&job, &name, &archive).await?;
            let file = crate::server::core::artifacts::file_name(&name);
            self.upload(target, &created, &archive, size, &file).await?;
        }
        Ok(())
    }

    async fn register_external_asset(
        &self,
        target: &Target<'_>,
        release: &Value,
        link: &ExternalAssetLink,
    ) -> Result<()> {
        let id = release["id"]
            .as_i64()
            .context("release response without id")?;
        let mut url = target.instance.api_endpoint.join(&format!(
            "repos/{}/{}/releases/{id}/assets",
            target.owner, target.name
        ))?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("name", &link.name);
            pairs.append_pair("external_url", &link.url);
            if let Some(ref sha256) = link.sha256 {
                pairs.append_pair("sha256", sha256);
            }
        }
        let response = self
            .authorize(target.instance, self.client.post(url))
            .await?
            .send()
            .await
            .context("registering external release asset link")?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        if matches!(
            status,
            reqwest::StatusCode::BAD_REQUEST
                | reqwest::StatusCode::NOT_FOUND
                | reqwest::StatusCode::METHOD_NOT_ALLOWED
                | reqwest::StatusCode::UNPROCESSABLE_ENTITY
        ) {
            tracing::warn!(
                asset = %link.name,
                status = status.as_u16(),
                "forge rejected external_url asset registration; links remain in release body"
            );
            return Ok(());
        }
        bail!(
            "registering external release asset link returned HTTP {}",
            status.as_u16()
        );
    }

    async fn upload(
        &self,
        target: &Target<'_>,
        release: &Value,
        archive: &Path,
        size: u64,
        file: &str,
    ) -> Result<()> {
        use futures_util::StreamExt;
        let id = release["id"]
            .as_i64()
            .context("release response without id")?;
        let request = match target.instance.kind {
            Kind::Gitea => {
                let boundary = format!("cast-{id}-{size}");
                let head = format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"attachment\"; filename=\"{file}\"\r\nContent-Type: application/x-tar\r\n\r\n"
                );
                let tail = format!("\r\n--{boundary}--\r\n");
                let length = head.len() as u64 + size + tail.len() as u64;
                let stream = futures_util::stream::once(async move {
                    Ok::<_, std::io::Error>(bytes::Bytes::from(head))
                })
                .chain(tokio_util::io::ReaderStream::new(
                    tokio::fs::File::open(archive).await?,
                ))
                .chain(futures_util::stream::once(async move {
                    Ok(bytes::Bytes::from(tail))
                }));
                let mut url = target.instance.api_endpoint.join(&format!(
                    "repos/{}/{}/releases/{id}/assets",
                    target.owner, target.name
                ))?;
                url.query_pairs_mut().append_pair("name", file);
                self.client
                    .post(url)
                    .header(
                        reqwest::header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .header(reqwest::header::CONTENT_LENGTH, length)
                    .body(reqwest::Body::wrap_stream(stream))
            }
            Kind::Github => {
                let template = release["upload_url"]
                    .as_str()
                    .context("release response without upload_url")?;
                let mut url: url::Url = template.split('{').next().unwrap_or_default().parse()?;
                ensure!(url.scheme() == "https", "upload_url must use HTTPS");
                url.query_pairs_mut().append_pair("name", file);
                self.client
                    .post(url)
                    .header(reqwest::header::CONTENT_TYPE, "application/x-tar")
                    .header(reqwest::header::CONTENT_LENGTH, size)
                    .body(reqwest::Body::wrap_stream(
                        tokio_util::io::ReaderStream::new(tokio::fs::File::open(archive).await?),
                    ))
            }
        };
        let response = self
            .authorize(target.instance, request)
            .await?
            .send()
            .await
            .context("uploading a release asset")?;
        ensure!(
            response.status().is_success(),
            "uploading a release asset returned HTTP {}",
            response.status().as_u16()
        );
        Ok(())
    }
}

pub fn statuses(instance: &Instance, event: &Value) -> Vec<(String, &'static str, String)> {
    let context = instance.status_context.clone();
    let job = |name: &str| format!("{context}/{name}");
    let status = text(event, "status");
    match event["kind"].as_str().unwrap_or_default() {
        "run.created" => vec![(context, "pending", "Build is queued".into())],
        "run.planned" => {
            let mut statuses = vec![(context.clone(), "pending", "Build is running".into())];
            if instance.job_statuses {
                let jobs = event["jobs"].as_array().into_iter().flatten();
                let recipes = event["recipes"].as_array().into_iter().flatten();
                for name in jobs
                    .filter_map(|planned| planned["name"].as_str())
                    .chain(recipes.filter_map(Value::as_str))
                {
                    statuses.push((job(name), "pending", "Waiting".into()));
                }
            }
            statuses
        }
        "job.started" if instance.job_statuses => {
            let worker = text(event, "worker");
            let description = if worker.is_empty() {
                "Running".to_owned()
            } else {
                format!("Running on {worker}")
            };
            vec![(job(&text(event, "job")), "pending", description)]
        }
        "job.finished" if instance.job_statuses => {
            let error = text(event, "error");
            let or = |fallback: &str| {
                if error.is_empty() {
                    fallback.to_owned()
                } else {
                    error.clone()
                }
            };
            let (state, description) = match (status.as_str(), text(event, "result").as_str()) {
                ("unneeded", _) => ("success", "Not needed".to_owned()),
                (_, "success") | ("succeeded" | "cached", _) => ("success", "Succeeded".into()),
                (_, "cancelled") | ("cancelled", _) => ("error", or("Cancelled")),
                (_, "interrupted") | ("interrupted", _) => ("error", or("Interrupted")),
                (_, "skipped") | ("skipped", _) => ("error", or("Skipped")),
                _ => ("failure", or("Failed")),
            };
            vec![(job(&text(event, "job")), state, description)]
        }
        "run.finished" => {
            let (state, description) = match status.as_str() {
                "succeeded" => ("success", "All jobs succeeded or were cached"),
                "cancelled" => ("failure", "Build cancelled"),
                _ => ("failure", "Build failed"),
            };
            vec![(context, state, description.into())]
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_delays_accept_dates_and_rate_resets_and_have_a_finite_cap() -> Result<()> {
        let mut headers = reqwest::header::HeaderMap::new();
        assert_eq!(delay(&headers), None);
        headers.insert("retry-after", "120".parse()?);
        assert_eq!(delay(&headers), Some(Duration::from_secs(120)));
        headers.insert("retry-after", "18446744073709551615".parse()?);
        assert_eq!(delay(&headers), Some(Duration::from_secs(86400)));
        let future = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(60));
        headers.insert("retry-after", future.parse()?);
        assert!((58..=60).contains(&delay(&headers).unwrap().as_secs()));
        headers.insert("retry-after", "invalid".parse()?);
        assert_eq!(delay(&headers), None);
        headers.insert("x-ratelimit-remaining", "0".parse()?);
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_secs();
        headers.insert("x-ratelimit-reset", (now + 90).to_string().parse()?);
        assert!((88..=90).contains(&delay(&headers).unwrap().as_secs()));
        Ok(())
    }

    #[test]
    fn owners_are_bounded_and_survive_a_reload() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut store = Store::open(directory.path())?;
        for index in 0..OWNERS + 5 {
            store.own(&format!("{index:040}"), "run");
        }
        store.cursor = 42;
        store.save()?;
        let store = Store::open(directory.path())?;
        assert_eq!(store.cursor, 42);
        assert_eq!(store.owners.len(), OWNERS);
        assert!(!store.owners.contains_key(&format!("{:040}", 0)));
        Ok(())
    }
}
