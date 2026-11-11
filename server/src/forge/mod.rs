use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use url::Url;

mod badge;
pub mod hooks;
pub mod status;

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
}

fn context() -> String {
    "muros".into()
}

impl Instance {
    pub fn validate(&self) -> Result<()> {
        for url in [&self.origin, &self.api_endpoint] {
            crate::config::validate_auth_url(url)?;
            ensure!(
                url.query().is_none() && url.path().ends_with('/'),
                "forge endpoints must end with / and have no query"
            );
        }
        ensure!(
            self.webhook_secret_file.is_some() || self.token_file.is_some(),
            "forge instance requires a webhook secret or status token"
        );
        for path in self
            .webhook_secret_file
            .iter()
            .chain(self.token_file.iter())
        {
            ensure!(
                path.is_absolute() && !path.starts_with("/nix/store"),
                "forge secrets must be runtime files outside the Nix store"
            );
        }
        ensure!(
            !self.status_context.is_empty()
                && self.status_context.len() <= 100
                && self
                    .status_context
                    .bytes()
                    .all(|byte| byte.is_ascii_graphic()),
            "invalid forge status context"
        );
        Ok(())
    }

    pub fn repository(&self, remote: &str) -> Option<(String, String)> {
        let url = muros::git::remote_url(remote).ok()?;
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
        let (owner, name) = path.split_once('/')?;
        muros::api::validate_repo_component(owner).ok()?;
        muros::api::validate_repo_component(name).ok()?;
        Some((owner.into(), name.into()))
    }
}

pub(crate) async fn secret(path: &std::path::Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    tokio::fs::File::open(path)
        .await
        .context("opening forge credential")?
        .take(4097)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(
        bytes.len() <= 4096,
        "forge credential file exceeds 4096 bytes"
    );
    while bytes
        .last()
        .is_some_and(|byte| matches!(byte, b'\r' | b'\n'))
    {
        bytes.pop();
    }
    ensure!(
        (16..=4096).contains(&bytes.len()) && !bytes.iter().any(u8::is_ascii_control),
        "invalid forge credential"
    );
    Ok(bytes)
}

pub fn routes() -> axum::Router<crate::AppState> {
    hooks::routes().merge(badge::routes())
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
        }
    }

    #[test]
    fn repository_identity_is_bound_to_the_configured_origin() -> Result<()> {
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
        for url in [
            "https://other.example/git/team/project",
            "https://forge.example:8443/git/team/project",
            "http://forge.example/git/team/project",
            "https://forge.example/git/team/project?token=secret",
            "https://forge.example/git/team/project#main",
            "https://user@forge.example/git/team/project",
            "https://forge.example/git/team%2fextra/project",
            "https://forge.example/git/team/extra/project",
            "https://forge.example/git/team/..",
            "https://forge.example/git/../team/project",
            "https://forge.example/team/project",
            "git@other.example:team/project.git",
            "git@forge.example:team/project?token=secret",
        ] {
            assert!(instance.repository(url).is_none(), "{url}");
        }
        Ok(())
    }

    #[test]
    fn forge_config_rejects_insecure_or_ambiguous_endpoints_and_store_secrets() -> Result<()> {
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
    async fn credentials_are_bounded_and_reloaded_for_rotation() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("secret");
        std::fs::write(&path, "first-secret-value\r\n")?;
        assert_eq!(secret(&path).await?, b"first-secret-value");
        std::fs::write(&path, "second-secret-value\n")?;
        assert_eq!(secret(&path).await?, b"second-secret-value");
        for bytes in [
            b"short".to_vec(),
            b"secret-with\nnewline".to_vec(),
            vec![b'x'; 4097],
            [vec![b'x'; 4096], vec![b'\n'; 1024]].concat(),
        ] {
            std::fs::write(&path, bytes)?;
            assert!(secret(&path).await.is_err());
        }
        Ok(())
    }
}
