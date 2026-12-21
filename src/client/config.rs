use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
pub use oath::client::{ClientApp, ClientConfig as Config, ServerProfile as Server};

pub const APP: ClientApp = ClientApp::new("cast", "CAST");
pub const SSH_NAMESPACE: &str = "servworks-login:cast";

pub fn default_path() -> Result<PathBuf> {
    APP.default_config_path()
}

pub fn ensure_transport(url: &url::Url, insecure: bool) -> Result<()> {
    oath::client::validate_server_url(url, insecure)
}

pub fn validate_url(url: &mut url::Url) -> Result<()> {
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
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    Ok(())
}

pub fn validate_token(token: &str) -> Result<()> {
    ensure!(
        !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic()),
        "token must be nonempty printable ASCII without whitespace"
    );
    Ok(())
}

pub fn new_server(mut url: url::Url, token: Option<String>, insecure_http: bool) -> Result<Server> {
    validate_url(&mut url)?;
    if let Some(ref tok) = token {
        validate_token(tok)?;
    }
    Server::new(url, token, insecure_http)
}

pub fn resolve_server(config: &Config, name: Option<&str>) -> Result<Server> {
    let (profile_name, mut profile) = config.selected_with_overrides(APP, name, None, None)?;
    validate_url(&mut profile.url)?;
    let token = profile.resolved_token_for(Some(APP), Some(&profile_name))?;
    if let Some(ref tok) = token {
        validate_token(tok)?;
    }
    profile.token = token;
    Ok(profile)
}

const MAX_SECRET_STDIN_BYTES: usize = 64 * 1024;

pub fn read_token(mut input: impl std::io::BufRead) -> Result<String> {
    let mut token = String::new();
    input.read_line(&mut token)?;
    let token = token.trim_end_matches(['\r', '\n']).to_owned();
    ensure!(!token.is_empty(), "no token on stdin");
    Ok(token)
}

pub fn read_secret_stdin(input: impl std::io::Read) -> Result<String> {
    use std::io::Read;
    let mut buf = Vec::new();
    input
        .take((MAX_SECRET_STDIN_BYTES + 2) as u64)
        .read_to_end(&mut buf)?;
    if buf.ends_with(b"\n") {
        buf.pop();
    }
    ensure!(
        buf.len() <= MAX_SECRET_STDIN_BYTES,
        "secret value exceeds {MAX_SECRET_STDIN_BYTES} bytes"
    );
    let value = String::from_utf8(buf).context("secret value on stdin must be valid UTF-8")?;
    ensure!(!value.is_empty(), "no value on stdin");
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_save_never_serializes_tokens_and_uses_private_permissions() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir()?;
        let path = root.path().join("config.toml");
        let mut config = Config::default();
        config.servers.insert(
            "test".into(),
            new_server(
                "https://example.org/cast".parse()?,
                Some("secret".into()),
                false,
            )?,
        );
        config.default_server = Some("test".into());
        assert!(
            config.save(&path).is_err(),
            "save without an explicit app must refuse inline tokens"
        );
        assert!(
            !toml::to_string(&config)?.contains("secret"),
            "client config must never serialize tokens"
        );
        config.servers.get_mut("test").unwrap().token = None;
        config.save(&path)?;
        let raw = std::fs::read_to_string(&path)?;
        assert!(
            !raw.contains("secret"),
            "client config must never persist tokens"
        );
        let loaded = Config::load(&path)?;
        let selected = resolve_server(&loaded, None)?;
        assert_eq!(selected.url.as_str(), "https://example.org/cast/");
        assert!(selected.token.is_none());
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
        let pem = "-----BEGIN PRIVATE KEY-----\nabc\n-----END PRIVATE KEY-----";
        assert_eq!(read_secret_stdin(format!("{pem}\n").as_bytes())?, pem);
        assert_eq!(
            read_secret_stdin(format!("{pem}\n\n").as_bytes())?,
            format!("{pem}\n")
        );
        let max_valid = format!("{}\n", "x".repeat(MAX_SECRET_STDIN_BYTES));
        assert_eq!(
            read_secret_stdin(max_valid.as_bytes())?.len(),
            MAX_SECRET_STDIN_BYTES
        );
        let too_large = "x".repeat(MAX_SECRET_STDIN_BYTES + 1);
        assert!(read_secret_stdin(too_large.as_bytes()).is_err());

        let mut cfg = Config {
            default_server: Some("plain".into()),
            ..Default::default()
        };
        cfg.servers.insert(
            "plain".into(),
            Server {
                url: "http://ci.example.org/".parse()?,
                token: Some("tok".into()),
                token_file: None,
                issuer: None,
                credential_helper: None,
                credential_key: None,
                insecure_http: false,
            },
        );
        assert!(resolve_server(&cfg, None).is_err());
        cfg.servers.get_mut("plain").unwrap().insecure_http = true;
        assert!(resolve_server(&cfg, None)?.insecure_http);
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
