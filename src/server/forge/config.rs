use std::{collections::BTreeMap, net::SocketAddr, path::PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use url::Url;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Github,
    Gitea,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Gitea => "gitea",
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Instance {
    pub kind: Kind,
    pub origin: Url,
    pub api_endpoint: Url,
    pub webhook_secret_file: Option<PathBuf>,
    pub token_file: Option<PathBuf>,
    #[serde(default = "context")]
    pub status_context: String,
    #[serde(default = "enabled")]
    pub job_statuses: bool,
    #[serde(default, alias = "release_link_only")]
    pub release_link_only: bool,
}

fn context() -> String {
    "cast".into()
}

fn enabled() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    pub cast: Url,
    pub public_url: Option<Url>,
    pub token_file: PathBuf,
    pub state_directory: PathBuf,
    #[serde(default)]
    pub forges: BTreeMap<String, Instance>,
}

pub fn validate_endpoint(url: &Url) -> Result<()> {
    let loopback = match url.host() {
        Some(url::Host::Domain("localhost")) => true,
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback),
        "endpoints require HTTPS except on loopback: {url}"
    );
    ensure!(
        url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url.query().is_none()
            && url.path().ends_with('/'),
        "endpoints must end with / and have no credentials, query or fragment: {url}"
    );
    Ok(())
}

fn runtime_file(path: &std::path::Path) -> Result<()> {
    ensure!(
        path.is_absolute() && !path.starts_with("/nix/store"),
        "credentials must be runtime files outside the Nix store: {}",
        path.display()
    );
    Ok(())
}

impl Instance {
    pub fn validate(&self) -> Result<()> {
        validate_endpoint(&self.origin)?;
        validate_endpoint(&self.api_endpoint)?;
        ensure!(
            self.webhook_secret_file.is_some() || self.token_file.is_some(),
            "a forge instance requires a webhook secret or a status token"
        );
        for path in self
            .webhook_secret_file
            .iter()
            .chain(self.token_file.iter())
        {
            runtime_file(path)?;
        }
        ensure!(
            !self.status_context.is_empty()
                && self.status_context.len() <= 64
                && self
                    .status_context
                    .bytes()
                    .all(|byte| byte.is_ascii_graphic()),
            "invalid forge status context"
        );
        Ok(())
    }

    pub fn repository(&self, remote: &str) -> Option<(String, String)> {
        let url = crate::server::core::git::remote_url(remote).ok()?;
        if url.host_str() != self.origin.host_str()
            || (url.scheme() != "ssh" && !url.username().is_empty())
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return None;
        }
        let path = match url.scheme() {
            "http" | "https" if url.origin() == self.origin.origin() => {
                url.path().strip_prefix(self.origin.path())?
            }
            "ssh" | "git" => url.path().strip_prefix('/')?,
            _ => return None,
        };
        let path = path.trim_end_matches('/');
        let path = path.strip_suffix(".git").unwrap_or(path);
        let (owner, name) = path.rsplit_once('/')?;
        crate::server::core::api::validate_repo_owner(owner).ok()?;
        crate::server::core::api::validate_repo_component(name).ok()?;
        Some((owner.into(), name.into()))
    }
}

impl Config {
    pub fn load(path: &std::path::Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let config: Self = toml::from_str(&text).context("invalid cast-forge configuration")?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        validate_endpoint(&self.cast)?;
        if let Some(url) = &self.public_url {
            validate_endpoint(url)?;
        }
        runtime_file(&self.token_file)?;
        ensure!(
            self.state_directory.is_absolute(),
            "state-directory must be absolute"
        );
        ensure!(
            !self.forges.is_empty() && self.forges.len() <= 16,
            "configure 1 to 16 forge instances"
        );
        for (name, instance) in &self.forges {
            instance
                .validate()
                .with_context(|| format!("forge instance {name}"))?;
        }
        Ok(())
    }

    pub fn public_url(&self) -> &Url {
        self.public_url.as_ref().unwrap_or(&self.cast)
    }
}

pub async fn secret(path: &std::path::Path) -> Result<Vec<u8>> {
    let resolved = oath::config::resolve_credential_path(path);
    let mut bytes = Vec::new();
    tokio::fs::File::open(&resolved)
        .await
        .with_context(|| format!("opening credential {}", resolved.display()))?
        .take(4097)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(bytes.len() <= 4096, "credential file exceeds 4096 bytes");
    while bytes
        .last()
        .is_some_and(|byte| matches!(byte, b'\r' | b'\n'))
    {
        bytes.pop();
    }
    ensure!(
        (16..=4096).contains(&bytes.len()) && !bytes.iter().any(u8::is_ascii_control),
        "invalid credential in {}",
        path.display()
    );
    Ok(bytes)
}

pub async fn token(path: &std::path::Path) -> Result<String> {
    let bytes = tokio::time::timeout(std::time::Duration::from_secs(5), secret(path))
        .await
        .context("credential read timed out")??;
    ensure!(
        bytes.iter().all(u8::is_ascii_graphic),
        "tokens must be printable ASCII without spaces"
    );
    Ok(String::from_utf8(bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instance() -> Instance {
        Instance {
            kind: Kind::Gitea,
            origin: "https://forge.example/git/".parse().unwrap(),
            api_endpoint: "https://forge.example/git/api/v1/".parse().unwrap(),
            webhook_secret_file: Some("/run/credentials/hook".into()),
            token_file: None,
            status_context: context(),
            job_statuses: true,
            release_link_only: false,
        }
    }

    #[test]
    fn repository_identity_is_bound_to_the_configured_origin() {
        let instance = instance();
        for url in [
            "https://forge.example/git/team/project.git",
            "https://forge.example/git/team/project/",
            "ssh://git@forge.example:2222/team/project.git",
            "git@forge.example:team/project.git",
        ] {
            assert_eq!(
                instance.repository(url),
                Some(("team".into(), "project".into()))
            );
        }
        assert_eq!(
            instance.repository("https://forge.example/git/team/extra/project.git"),
            Some(("team/extra".into(), "project".into()))
        );
        for url in [
            "https://other.example/git/team/project",
            "https://forge.example:8443/git/team/project",
            "http://forge.example/git/team/project",
            "https://forge.example/git/team/project?token=secret",
            "https://forge.example/git/team/project#main",
            "https://user@forge.example/git/team/project",
            "https://forge.example/git/team%2fextra/project",
            "https://forge.example/git/team/..",
            "https://forge.example/git/../team/project",
            "https://forge.example/team/project",
            "git@other.example:team/project.git",
            "git@forge.example:team/project?token=secret",
        ] {
            assert!(instance.repository(url).is_none(), "{url}");
        }
    }

    #[test]
    fn instances_reject_insecure_or_ambiguous_endpoints_and_store_secrets() -> Result<()> {
        instance().validate()?;
        for endpoint in [
            "http://forge.example/",
            "https://user@forge.example/",
            "https://forge.example/api",
            "https://forge.example/?x=1",
            "https://forge.example/#fragment",
        ] {
            let mut config = instance();
            config.api_endpoint = endpoint.parse()?;
            assert!(config.validate().is_err(), "{endpoint}");
        }
        for path in ["relative", "/nix/store/secret"] {
            let mut config = instance();
            config.webhook_secret_file = Some(path.into());
            assert!(config.validate().is_err());
        }
        let mut config = instance();
        config.webhook_secret_file = None;
        assert!(config.validate().is_err());
        config.token_file = Some("/run/token".into());
        config.validate()?;
        config.status_context = "bad\ncontext".into();
        assert!(config.validate().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn credentials_are_bounded_and_reread_for_rotation() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("secret");
        std::fs::write(&path, "first-secret-value\r\n")?;
        assert_eq!(secret(&path).await?, b"first-secret-value");
        std::fs::write(&path, "second-secret-value\n")?;
        assert_eq!(token(&path).await?, "second-secret-value");
        for bytes in [
            b"short".to_vec(),
            b"secret-with\nnewline".to_vec(),
            vec![b'x'; 4097],
            [vec![b'x'; 4096], vec![b'\n'; 1024]].concat(),
        ] {
            std::fs::write(&path, bytes)?;
            assert!(secret(&path).await.is_err());
        }
        std::fs::write(&path, "has spaces in the token")?;
        assert!(token(&path).await.is_err());
        Ok(())
    }
}
