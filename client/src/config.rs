use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Default, Serialize, Deserialize)]
pub struct Config {
    pub default_server: Option<String>,
    #[serde(default)]
    pub servers: BTreeMap<String, Server>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Server {
    pub url: url::Url,
    pub token: Option<String>,
}

pub fn default_path() -> Result<PathBuf> {
    let root = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .context("set XDG_CONFIG_HOME, HOME, or --config")?;
    Ok(root.join("muros/config.toml"))
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(toml::from_str(&text).context("parsing client configuration")?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        use std::io::Write;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::create_dir_all(parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(toml::to_string(self)?.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        Ok(())
    }

    pub fn selected(&self, name: Option<&str>) -> Result<&Server> {
        let name = name
            .or(self.default_server.as_deref())
            .context("no default server; run muros login")?;
        self.servers
            .get(name)
            .with_context(|| format!("unknown server {name}"))
    }
}

impl Server {
    pub fn new(mut url: url::Url, token: Option<String>) -> Result<Self> {
        ensure!(
            matches!(url.scheme(), "http" | "https"),
            "server URL must use HTTP or HTTPS"
        );
        ensure!(
            url.host_str().is_some() && url.username().is_empty() && url.password().is_none(),
            "invalid server URL"
        );
        ensure!(
            url.query().is_none() && url.fragment().is_none(),
            "server URL cannot have a query or fragment"
        );
        ensure!(
            token.as_ref().is_none_or(
                |token| !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic())
            ),
            "token must be nonempty printable ASCII without whitespace"
        );
        if !url.path().ends_with('/') {
            url.set_path(&format!("{}/", url.path()));
        }
        Ok(Self { url, token })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_roundtrip_atomically_with_private_permissions() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir()?;
        let path = root.path().join("config.toml");
        let mut config = Config::default();
        config.servers.insert(
            "test".into(),
            Server::new("https://example.org/muros".parse()?, Some("secret".into()))?,
        );
        config.default_server = Some("test".into());
        config.save(&path)?;
        let loaded = Config::load(&path)?;
        assert_eq!(
            loaded.selected(None)?.url.as_str(),
            "https://example.org/muros/"
        );
        assert_eq!(loaded.selected(None)?.token.as_deref(), Some("secret"));
        assert_eq!(std::fs::metadata(path)?.permissions().mode() & 0o777, 0o600);
        Ok(())
    }
}
