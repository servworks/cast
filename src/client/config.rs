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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub insecure_http: bool,
}

pub fn default_path() -> Result<PathBuf> {
    let root = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .context("set XDG_CONFIG_HOME, HOME, or --config")?;
    Ok(root.join("cast/config.toml"))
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
        use std::{io::Write, os::unix::fs::DirBuilderExt};
        let path = match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_symlink() => std::fs::canonicalize(path)
                .context("resolving the symlinked client configuration")?,
            _ => path.to_owned(),
        };
        let path = path.as_path();
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(toml::to_string(self)?.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        Ok(())
    }

    pub fn selected(&self, name: Option<&str>) -> Result<&Server> {
        let name = name
            .or(self.default_server.as_deref())
            .context("no default server; run cast login")?;
        self.servers
            .get(name)
            .with_context(|| format!("unknown server {name}"))
    }

    pub fn resolve(&self, name: Option<&str>) -> Result<Server> {
        let env_token = std::env::var("CAST_TOKEN")
            .ok()
            .filter(|value| !value.is_empty());
        if let Some(raw_url) = std::env::var("CAST_URL")
            .ok()
            .filter(|value| !value.is_empty())
        {
            let url = url::Url::parse(&raw_url).context("parsing CAST_URL")?;
            ensure_transport(&url, false)?;
            return Server::new(url, env_token);
        }
        let server = self.selected(name)?;
        ensure_transport(&server.url, server.insecure_http)?;
        let token = match env_token {
            Some(token) => Some(token),
            None => server.resolve_token()?,
        };
        let mut resolved = Server::new(server.url.clone(), token)?;
        resolved.insecure_http = server.insecure_http;
        Ok(resolved)
    }
}

pub fn ensure_transport(url: &url::Url, insecure: bool) -> Result<()> {
    let loopback = match url.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    };
    ensure!(
        url.scheme() != "http" || loopback || insecure,
        "refusing to send a token over plain HTTP to {}; use HTTPS or pass --insecure-http",
        url.host_str().unwrap_or_default()
    );
    Ok(())
}

pub fn read_token(mut input: impl std::io::BufRead) -> Result<String> {
    let mut token = String::new();
    input.read_line(&mut token)?;
    let token = token.trim_end_matches(['\r', '\n']).to_owned();
    ensure!(!token.is_empty(), "no token on stdin");
    Ok(token)
}

/// Asks for a token on the terminal without echoing it; `None` without a terminal
/// or when the answer is empty.
pub fn prompt_token() -> Result<Option<String>> {
    use std::io::{BufRead, IsTerminal, Write};
    use std::os::fd::AsFd;
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        return Ok(None);
    }
    eprint!("Token (empty for none): ");
    std::io::stderr().flush()?;
    let saved = nix::sys::termios::tcgetattr(stdin.as_fd())?;
    let mut quiet = saved.clone();
    quiet
        .local_flags
        .remove(nix::sys::termios::LocalFlags::ECHO);
    nix::sys::termios::tcsetattr(stdin.as_fd(), nix::sys::termios::SetArg::TCSANOW, &quiet)?;
    let mut line = String::new();
    let read = stdin.lock().read_line(&mut line);
    nix::sys::termios::tcsetattr(stdin.as_fd(), nix::sys::termios::SetArg::TCSANOW, &saved)?;
    eprintln!();
    read?;
    let token = line.trim_end_matches(['\r', '\n']).to_owned();
    Ok((!token.is_empty()).then_some(token))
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
        Ok(Self {
            url,
            token,
            token_file: None,
            insecure_http: false,
        })
    }

    pub fn resolve_token(&self) -> Result<Option<String>> {
        if let Some(token) = &self.token {
            return Ok(Some(token.clone()));
        }
        let Some(path) = &self.token_file else {
            return Ok(None);
        };
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading token_file {}", path.display()))?;
        let token = raw.trim_end_matches(['\r', '\n']).to_owned();
        ensure!(
            !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic()),
            "token_file must contain nonempty printable ASCII without whitespace"
        );
        Ok(Some(token))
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
            Server::new("https://example.org/cast".parse()?, Some("secret".into()))?,
        );
        config.default_server = Some("test".into());
        config.save(&path)?;
        let loaded = Config::load(&path)?;
        assert_eq!(
            loaded.selected(None)?.url.as_str(),
            "https://example.org/cast/"
        );
        assert_eq!(loaded.selected(None)?.token.as_deref(), Some("secret"));
        assert_eq!(std::fs::metadata(path)?.permissions().mode() & 0o777, 0o600);
        Ok(())
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;

    #[test]
    fn plain_http_is_loopback_only_unless_insecure_and_tokens_read_from_stdin() -> Result<()> {
        for (url, allowed) in [
            ("http://localhost:8090/", true),
            ("http://127.0.0.1:8090/", true),
            ("http://[::1]:8090/", true),
            ("https://ci.example.org/", true),
            ("http://ci.example.org/", false),
            ("http://10.0.0.2/", false),
        ] {
            let url = url::Url::parse(url)?;
            assert_eq!(ensure_transport(&url, false).is_ok(), allowed, "{url}");
            ensure_transport(&url, true)?;
        }
        assert_eq!(read_token(&b"secret-token\n"[..])?, "secret-token");
        assert!(read_token(&b"\n"[..]).is_err());

        // Stored non-loopback HTTP server requires explicit insecure_http = true on resolve.
        let mut cfg = Config {
            default_server: Some("plain".into()),
            ..Default::default()
        };
        cfg.servers.insert(
            "plain".into(),
            Server::new("http://ci.example.org/".parse()?, Some("tok".into()))?,
        );
        assert!(cfg.resolve(None).is_err());
        cfg.servers.get_mut("plain").unwrap().insecure_http = true;
        assert!(cfg.resolve(None)?.insecure_http);
        Ok(())
    }

    #[test]
    fn saving_through_a_symlink_keeps_the_link_and_private_directories() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir()?;
        let target = root.path().join("dotfiles/cast.toml");
        std::fs::create_dir_all(target.parent().unwrap())?;
        std::fs::write(&target, "")?;
        let link = root.path().join("config/cast/config.toml");
        std::fs::create_dir_all(link.parent().unwrap())?;
        std::os::unix::fs::symlink(&target, &link)?;
        let config = Config {
            default_server: Some("x".into()),
            ..Default::default()
        };
        config.save(&link)?;
        assert!(std::fs::symlink_metadata(&link)?.file_type().is_symlink());
        assert!(std::fs::read_to_string(&target)?.contains("default_server"));
        let fresh = root.path().join("fresh/nested/config.toml");
        config.save(&fresh)?;
        let mode = std::fs::metadata(fresh.parent().unwrap())?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
        Ok(())
    }
}
