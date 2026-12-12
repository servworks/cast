//! Generic S3-compatible object storage client backed by `oath::s3::S3Client`.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use oath::s3::{S3Client as OathS3Client, S3Config as OathS3Config};

use crate::server::config::S3Storage;

/// Lightweight S3 SigV4 HTTP client supporting static key files and ephemeral credential exchange.
pub struct S3Client {
    inner: OathS3Client,
}

impl S3Client {
    pub fn new(config: S3Storage) -> Result<Self> {
        let oath_cfg = OathS3Config {
            endpoint: config.endpoint.to_string(),
            bucket: config.bucket,
            prefix: config.prefix,
            region: config.region,
            force_path_style: config.force_path_style,
            access_key_file: config.access_key_file,
            secret_key_file: config.secret_key_file,
            credentials_url: config.credentials_url.map(|u| u.to_string()),
            token_file: config.token_file,
            encryption_key_file: None,
            retention_count: None,
        };
        let inner = OathS3Client::with_timeout(oath_cfg, Duration::from_secs(300))?;
        Ok(Self { inner })
    }

    pub fn full_key(&self, key: &str) -> String {
        self.inner.config().resolve_key(key)
    }

    pub async fn put_object(&self, key: &str, body: Vec<u8>, content_type: &str) -> Result<()> {
        let _ = self.inner.put_object(key, body, content_type).await?;
        Ok(())
    }

    pub async fn put_file(&self, key: &str, path: &Path, content_type: &str) -> Result<()> {
        let bytes = tokio::fs::read(path)
            .await
            .with_context(|| format!("reading {} for S3 upload", path.display()))?;
        self.put_object(key, bytes, content_type).await
    }

    pub async fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.inner.get_object(key).await
    }

    pub async fn head_object(&self, key: &str) -> Result<bool> {
        self.inner.head_object(key).await
    }

    pub async fn delete_object(&self, key: &str) -> Result<()> {
        self.inner.delete_object(key).await
    }
}
