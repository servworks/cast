use std::time::Duration;

use anyhow::{Context, Result, ensure};
use oath::{cli::GlobalArgs, client::HttpApiError};
use reqwest::{Method, Response};
use serde_json::Value;

use crate::client::config::{self, APP, Server};

#[derive(Clone)]
pub struct Api {
    client: reqwest::Client,
    server: Server,
}

impl Api {
    pub fn new(server: &Server) -> Result<Self> {
        config::ensure_transport(&server.url, server.insecure_http)?;
        let resolved = config::new_server(
            server.url.clone(),
            server.resolved_token()?,
            server.insecure_http,
        )?;
        Ok(Self {
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .read_timeout(Duration::from_secs(60))
                .build()?,
            server: resolved,
        })
    }

    pub async fn from_global(global: &GlobalArgs) -> Result<Self> {
        let (name, mut prof, _) = global.load_selected(APP)?;
        config::ensure_transport(&prof.url, prof.insecure_http)?;
        config::validate_url(&mut prof.url)?;
        let token = prof.resolved_token_async(APP, &name, "cast").await?;
        if let Some(ref tok) = token {
            config::validate_token(tok)?;
        }
        prof.token = token;
        Ok(Self {
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .read_timeout(Duration::from_secs(60))
                .build()?,
            server: prof,
        })
    }

    pub async fn response(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
        stream: bool,
    ) -> Result<Response> {
        let mut request = self
            .client
            .request(method, self.server.url.join(&format!("api/v1/{path}"))?)
            .query(query);
        if let Some(token) = &self.server.token {
            request = request.bearer_auth(token);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        if !stream {
            request = request.timeout(Duration::from_secs(60));
        }
        let response = tokio::time::timeout(Duration::from_secs(60), request.send())
            .await
            .context("waiting for response headers")??;
        let status = response.status();
        if !status.is_success() {
            let body = bounded(response, 16 * 1024).await?;
            return Err(HttpApiError::from_response(
                status,
                String::from_utf8_lossy(&body).into_owned(),
            )
            .into());
        }
        Ok(response)
    }

    pub async fn request(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
        self.query(method, path, &[], body).await
    }

    pub async fn query(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<Value> {
        let response = self.response(method, path, query, body, false).await?;
        let body = bounded(response, 16 * 1024 * 1024).await?;
        if body.is_empty() {
            Ok(Value::Null)
        } else {
            Ok(serde_json::from_slice(&body).context("invalid server JSON")?)
        }
    }

    pub async fn upload_bytes(
        &self,
        path: &str,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> Result<Value> {
        let mut request = self
            .client
            .post(self.server.url.join(&format!("api/v1/{path}"))?)
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .timeout(Duration::from_secs(300))
            .body(bytes);
        if let Some(token) = &self.server.token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.context("uploading CAS batch")?;
        let status = response.status();
        if !status.is_success() {
            let body = bounded(response, 16 * 1024).await?;
            return Err(HttpApiError::from_response(
                status,
                String::from_utf8_lossy(&body).into_owned(),
            )
            .into());
        }
        let body = bounded(response, 16 * 1024 * 1024).await?;
        if body.is_empty() {
            Ok(Value::Null)
        } else {
            Ok(serde_json::from_slice(&body).context("invalid server JSON")?)
        }
    }
}

async fn bounded(mut response: Response, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            chunk.len() <= limit - bytes.len(),
            "server response exceeds {limit} bytes"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub fn component(value: &str) -> Result<&str> {
    crate::server::core::builder::validate_word(value)?;
    Ok(value)
}

pub fn repo_path(repo: &str) -> Result<String> {
    let (owner, name) = repo
        .rsplit_once('/')
        .context("repository must be owner/name")?;
    crate::server::core::api::validate_repo_owner(owner)?;
    crate::server::core::api::validate_repo_component(name)?;
    Ok(format!("repos/{}/{name}", owner.replace('/', "%2F")))
}

pub fn print_json(value: &Value) -> Result<()> {
    use std::io::Write;
    if !value.is_null() {
        let mut stdout = std::io::stdout().lock();
        serde_json::to_writer_pretty(&mut stdout, value)?;
        writeln!(stdout)?;
        stdout.flush()?;
    }
    Ok(())
}
