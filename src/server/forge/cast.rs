use std::{path::PathBuf, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::Value;
use url::Url;

const BODY_LIMIT: usize = 16 * 1024 * 1024;
const ARTIFACT_LIMIT: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize)]
pub struct Repo {
    pub owner: String,
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub enabled: bool,
}

pub enum Page {
    /// The cursor expired; resynchronise, then continue from `cursor`.
    Gone {
        cursor: i64,
    },
    Events {
        events: Vec<Value>,
        cursor: i64,
    },
}

#[derive(Clone)]
pub struct Cast {
    base: Url,
    token_file: PathBuf,
    client: reqwest::Client,
}

pub async fn bounded(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.context("reading a response body")? {
        ensure!(
            body.len() + chunk.len() <= limit,
            "response exceeds {limit} bytes"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn encode_owner(owner: &str) -> String {
    owner.replace('/', "%2F")
}

impl Cast {
    pub fn new(base: Url, token_file: PathBuf) -> Result<Self> {
        Ok(Self {
            base,
            token_file,
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(120))
                .user_agent(concat!("cast-forge/", env!("CARGO_PKG_VERSION")))
                .build()?,
        })
    }

    fn url(&self, path: &str) -> Result<Url> {
        Ok(self.base.join(&format!("api/v1/{path}"))?)
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
    ) -> Result<reqwest::RequestBuilder> {
        let token = crate::server::forge::config::token(&self.token_file).await?;
        let mut authorization = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))?;
        authorization.set_sensitive(true);
        Ok(self
            .client
            .request(method, self.url(path)?)
            .header(reqwest::header::AUTHORIZATION, authorization))
    }

    async fn json(&self, request: reqwest::RequestBuilder) -> Result<(u16, Value)> {
        let response = request.send().await.context("contacting cast")?;
        let status = response.status().as_u16();
        let body = bounded(response, BODY_LIMIT).await?;
        let value = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).context("cast returned invalid JSON")?
        };
        Ok((status, value))
    }

    pub async fn repos(&self) -> Result<Vec<Repo>> {
        let (status, value) = self
            .json(self.request(reqwest::Method::GET, "repos").await?)
            .await?;
        ensure!(status == 200, "listing repositories returned HTTP {status}");
        Ok(serde_json::from_value(value)?)
    }

    /// The newest runs of a repository, newest first.
    pub async fn runs(&self, owner: &str, name: &str) -> Result<Vec<Value>> {
        let path = format!("repos/{}/{name}/runs", encode_owner(owner));
        let (status, value) = self
            .json(self.request(reqwest::Method::GET, &path).await?)
            .await?;
        ensure!(status == 200, "listing runs returned HTTP {status}");
        Ok(serde_json::from_value(value)?)
    }

    pub async fn trigger(&self, owner: &str, name: &str, body: &Value) -> Result<(u16, Value)> {
        let path = format!("repos/{}/{name}/triggers", encode_owner(owner));
        self.json(self.request(reqwest::Method::POST, &path).await?.json(body))
            .await
    }

    pub async fn feed(&self, after: i64, wait: Duration) -> Result<Page> {
        let path = format!("feed?after={after}&limit=100&wait={}s", wait.as_secs());
        let (status, value) = self
            .json(self.request(reqwest::Method::GET, &path).await?)
            .await?;
        match status {
            200 => Ok(Page::Events {
                events: serde_json::from_value(value["events"].clone())?,
                cursor: value["cursor"].as_i64().context("feed cursor")?,
            }),
            410 => Ok(Page::Gone {
                cursor: value["cursor"].as_i64().context("feed resync cursor")?,
            }),
            status => bail!("reading the feed returned HTTP {status}"),
        }
    }

    pub async fn artifact(&self, job: &str, name: &str, target: &std::path::Path) -> Result<u64> {
        use tokio::io::AsyncWriteExt;
        crate::server::core::repo_config::validate_recipe_name(name)?;
        let path = format!("jobs/{job}/artifacts/{name}");
        let mut response = self
            .request(reqwest::Method::GET, &path)
            .await?
            .send()
            .await
            .context("downloading an artifact")?;
        ensure!(
            response.status() == reqwest::StatusCode::OK,
            "downloading the artifact of job {job} returned HTTP {}",
            response.status().as_u16()
        );
        let mut file = tokio::fs::File::create(target).await?;
        let mut size = 0u64;
        while let Some(chunk) = response.chunk().await? {
            size += chunk.len() as u64;
            ensure!(size <= ARTIFACT_LIMIT, "artifact exceeds 2 GiB");
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        Ok(size)
    }
}
