use std::{
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use url::Url;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    pub api_endpoint: Url,
    pub allowed_hosts: Vec<String>,
    pub database: Database,
    pub state: State,
    pub eval: Eval,
    pub lua: crate::server::core::recipes::Limits,
    pub build: Build,
    pub polling: Polling,
    pub publish: Publish,
    pub auth: Auth,
    pub token: Token,
    pub forges: Option<toml::Value>,
    pub api: Api,
    pub retention: Retention,
    pub ui: Ui,
    pub secrets: Secrets,
    pub artifacts: Artifacts,
    pub jobs: Jobs,
}

/// CI job runtime settings.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Jobs {
    /// `muros-step` executables for worker systems other than murosd's own.
    pub muros_step: std::collections::BTreeMap<String, PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: "[::]:8090".parse().unwrap(),
            api_endpoint: Url::parse("http://localhost:8090/").unwrap(),
            allowed_hosts: vec!["localhost".into(), "127.0.0.1".into(), "[::1]".into()],
            database: Database::default(),
            state: State::default(),
            eval: Eval::default(),
            lua: crate::server::core::recipes::Limits::default(),
            build: Build::default(),
            polling: Polling::default(),
            publish: Publish::default(),
            auth: Auth::default(),
            token: Token::default(),
            forges: None,
            api: Api::default(),
            retention: Retention::default(),
            ui: Ui::default(),
            secrets: Secrets::default(),
            artifacts: Artifacts::default(),
            jobs: Jobs::default(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Secrets {
    pub key_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Ui {
    pub public_infrastructure: bool,
}
impl Default for Ui {
    fn default() -> Self {
        Self {
            public_infrastructure: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Retention {
    #[serde(with = "humantime_serde")]
    pub run_age: Duration,
    pub runs_per_repo: usize,
    pub orphans: bool,
    #[serde(with = "humantime_serde")]
    pub interval: Duration,
    #[serde(with = "humantime_serde")]
    pub feed_age: Duration,
    #[serde(with = "humantime_serde")]
    pub artifact_age: Duration,
}
impl Default for Retention {
    fn default() -> Self {
        Self {
            run_age: Duration::from_secs(90 * 86400),
            runs_per_repo: 50,
            orphans: true,
            interval: Duration::from_secs(3600),
            feed_age: Duration::from_secs(14 * 86400),
            artifact_age: Duration::from_secs(30 * 86400),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Artifacts {
    pub max_size: String,
    pub max_run_size: String,
}
impl Default for Artifacts {
    fn default() -> Self {
        Self {
            max_size: "2GiB".into(),
            max_run_size: "10GiB".into(),
        }
    }
}
impl Artifacts {
    pub fn max_bytes(&self) -> Result<u64> {
        bytes(&self.max_size).context("artifacts.max-size")
    }

    pub fn max_run_bytes(&self) -> Result<u64> {
        bytes(&self.max_run_size).context("artifacts.max-run-size")
    }
}

/// Parses a size such as `512KiB`, `64MiB` or `2GiB`; a bare number is bytes.
pub fn bytes(text: &str) -> Result<u64> {
    let text = text.trim();
    let (number, scale) = [
        ("TiB", 1u64 << 40),
        ("GiB", 1 << 30),
        ("MiB", 1 << 20),
        ("KiB", 1 << 10),
        ("B", 1),
    ]
    .into_iter()
    .find_map(|(suffix, scale)| Some((text.strip_suffix(suffix)?, scale)))
    .unwrap_or((text, 1));
    number
        .trim()
        .parse::<u64>()
        .with_context(|| format!("invalid size {text:?}"))?
        .checked_mul(scale)
        .context("size overflow")
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Api {
    pub max_log_streams: usize,
    pub admin_log_streams: usize,
}
impl Default for Api {
    fn default() -> Self {
        Self {
            max_log_streams: 32,
            admin_log_streams: 4,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Database {
    pub url: String,
}
impl Default for Database {
    fn default() -> Self {
        Self {
            url: "sqlite:///var/lib/murosd/server.db?mode=rwc".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct State {
    pub path: PathBuf,
}
impl Default for State {
    fn default() -> Self {
        Self {
            path: "/var/lib/murosd".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Eval {
    pub workers: usize,
    pub max_memory_size: u64,
    pub memory_limit: u64,
    pub sandbox: bool,
    pub procfs: crate::server::core::eval::ProcfsMode,
    #[serde(with = "humantime_serde")]
    pub timeout: Duration,
    pub max_jobs: usize,
    pub concurrency: usize,
}
impl Default for Eval {
    fn default() -> Self {
        Self {
            workers: 4,
            max_memory_size: 3072,
            memory_limit: 12884901888,
            sandbox: true,
            procfs: crate::server::core::eval::ProcfsMode::Private,
            timeout: Duration::from_secs(3600),
            max_jobs: 20_000,
            concurrency: 1,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Build {
    pub gc_roots: PathBuf,
    pub max_concurrent: usize,
    #[serde(with = "humantime_serde")]
    pub timeout: Duration,
    #[serde(with = "humantime_serde")]
    pub max_silent_time: Duration,
    pub log_cap: String,
    pub cancel_running: bool,
    pub ssh_key_file: Option<PathBuf>,
    pub ssh_key_runtime_dir: PathBuf,
    pub extra_substituters: Vec<String>,
    pub probe_expression: Option<PathBuf>,
    #[serde(with = "humantime_serde")]
    pub probe_timeout: Duration,
    pub post_build: Vec<Vec<String>>,
    #[serde(with = "humantime_serde")]
    pub shutdown_grace: Duration,
    pub default_nixpkgs: String,
}
impl Default for Build {
    fn default() -> Self {
        Self {
            gc_roots: "/nix/var/nix/gcroots/per-user/muros".into(),
            max_concurrent: 8,
            timeout: Duration::from_secs(10800),
            max_silent_time: Duration::from_secs(1200),
            log_cap: "64MiB".into(),
            cancel_running: false,
            ssh_key_file: None,
            ssh_key_runtime_dir: "/run/murosd".into(),
            extra_substituters: vec![],
            probe_expression: None,
            probe_timeout: Duration::from_secs(300),
            post_build: vec![],
            shutdown_grace: Duration::ZERO,
            default_nixpkgs: "github:NixOS/nixpkgs/nixos-unstable".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Polling {
    #[serde(with = "humantime_serde")]
    pub default_interval: Duration,
    #[serde(with = "humantime_serde")]
    pub spread: Duration,
}
impl Default for Polling {
    fn default() -> Self {
        Self {
            default_interval: Duration::from_secs(60),
            spread: Duration::from_secs(30),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Publish {
    pub attic_endpoint: Option<Url>,
    pub direct_endpoint: Option<Url>,
    pub pin_endpoint: Option<Url>,
    pub upstream: Url,
    pub default_cache: String,
    pub attic_token_file: Option<PathBuf>,
    pub pin_token_file: Option<PathBuf>,
    pub max_attempts: i32,
    pub concurrency: usize,
}
impl Default for Publish {
    fn default() -> Self {
        Self {
            attic_endpoint: None,
            direct_endpoint: None,
            pin_endpoint: None,
            upstream: Url::parse("https://cache.nixos.org/").unwrap(),
            default_cache: "packages".into(),
            attic_token_file: None,
            pin_token_file: None,
            max_attempts: 10,
            concurrency: 4,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Auth {
    pub oidc: Option<Oidc>,
    pub proxy: Option<Proxy>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Oidc {
    pub issuer: String,
    pub client_id: String,
    pub client_secret_file: PathBuf,
    #[serde(default = "admin_claim")]
    pub admin_claim: String,
    #[serde(default = "admin_value")]
    pub admin_value: String,
    /// Reverse proxies whose `X-Forwarded-For` names the browser for login limits.
    #[serde(default)]
    pub trusted_proxies: Vec<IpAddr>,
}
fn admin_claim() -> String {
    "build_role".into()
}
fn admin_value() -> String {
    "admin".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Proxy {
    pub header: String,
    pub groups_header: String,
    pub trusted_proxies: Vec<IpAddr>,
    #[serde(default = "admin_value")]
    pub admin_group: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Token {
    pub hs256_secret_file: Option<PathBuf>,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let config: Self = toml::from_str(&text).context("parsing server config")?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        self.lua.validate()?;
        ensure!(
            (1..=100).contains(&self.publish.max_attempts),
            "publish.max-attempts must be between 1 and 100"
        );
        ensure!(
            (1..=64).contains(&self.publish.concurrency),
            "publish.concurrency must be between 1 and 64"
        );
        ensure!(
            (1..=16).contains(&self.eval.concurrency),
            "eval.concurrency must be between 1 and 16"
        );
        ensure!(
            self.retention.interval >= Duration::from_secs(60),
            "retention.interval must be at least one minute"
        );
        if self.publish.attic_endpoint.is_some() && self.publish.direct_endpoint.is_none() {
            tracing::warn!(
                "publish.attic-endpoint is set without publish.direct-endpoint; NARs over 95 MB will fail to publish"
            );
        }
        ensure!(
            self.forges.is_none(),
            "[forges.*] moved to muros-forge; configure webhooks and statuses there"
        );
        ensure!(self.state.path.is_absolute(), "state.path must be absolute");
        ensure!(
            self.build
                .probe_expression
                .as_ref()
                .is_none_or(|path| path.is_absolute()),
            "build.probe-expression must be absolute"
        );
        ensure!(
            (Duration::from_secs(1)..=Duration::from_secs(3600))
                .contains(&self.build.probe_timeout),
            "build.probe-timeout must be between 1 second and 1 hour"
        );
        ensure!(
            self.build.gc_roots.is_absolute(),
            "build.gc-roots must be absolute"
        );
        ensure!(
            self.build.ssh_key_runtime_dir.is_absolute()
                && !self.build.ssh_key_runtime_dir.starts_with("/nix/store"),
            "SSH key runtime directory must be absolute and outside the Nix store"
        );
        ensure!(
            self.database.url.starts_with("sqlite:")
                || self.database.url.starts_with("postgresql:")
                || self.database.url.starts_with("postgres:"),
            "only SQLite and PostgreSQL are supported"
        );
        ensure!(
            self.eval.workers > 0
                && self.eval.max_memory_size > 0
                && self.eval.memory_limit > 0
                && !self.eval.timeout.is_zero(),
            "eval limits must be positive"
        );
        ensure!(
            self.build.max_concurrent > 0
                && !self.build.timeout.is_zero()
                && !self.build.max_silent_time.is_zero(),
            "build limits must be positive"
        );
        ensure!(
            !self.polling.default_interval.is_zero(),
            "polling interval must be positive"
        );
        ensure!(
            self.build.post_build.iter().all(|command| command
                .first()
                .is_some_and(|executable| !executable.is_empty())
                && command.iter().all(|argument| !argument.contains('\0'))),
            "post-build commands must have an executable and no NUL bytes"
        );
        ensure!(
            self.auth.oidc.is_none() || self.auth.proxy.is_none(),
            "choose either OIDC or proxy auth"
        );
        if self.auth.proxy.is_some() || self.auth.oidc.is_some() {
            let loopback = match self.api_endpoint.host() {
                Some(url::Host::Domain("localhost")) => true,
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                _ => false,
            };
            ensure!(
                self.api_endpoint.scheme() == "https" || loopback,
                "browser authentication requires HTTPS except on loopback"
            );
            ensure!(
                self.api_endpoint.path() == "/",
                "browser authentication requires a root api-endpoint"
            );
        }
        if let Some(proxy) = &self.auth.proxy {
            use axum::http::HeaderName;
            ensure!(
                !proxy.trusted_proxies.is_empty(),
                "proxy auth requires trusted-proxies"
            );
            let username = HeaderName::from_bytes(proxy.header.as_bytes())
                .context("invalid proxy username header")?;
            let groups = HeaderName::from_bytes(proxy.groups_header.as_bytes())
                .context("invalid proxy groups header")?;
            ensure!(
                username != groups,
                "proxy username and groups headers must differ"
            );
            for header in [username, groups] {
                ensure!(
                    !matches!(
                        header.as_str(),
                        "authorization"
                            | "proxy-authorization"
                            | "cookie"
                            | "host"
                            | "origin"
                            | "referer"
                            | "content-type"
                            | "content-length"
                            | "forwarded"
                            | "x-forwarded-for"
                            | "x-csrf-token"
                            | "connection"
                            | "transfer-encoding"
                    ),
                    "proxy identity must use dedicated headers"
                );
            }
            ensure!(
                !proxy.admin_group.is_empty()
                    && proxy.admin_group.len() <= 256
                    && proxy.admin_group.trim() == proxy.admin_group
                    && !proxy
                        .admin_group
                        .chars()
                        .any(|c| c == ',' || c.is_control()),
                "proxy admin-group must be one nonempty group"
            );
        }
        if let Some(oidc) = &self.auth.oidc {
            let issuer = Url::parse(&oidc.issuer).context("invalid OIDC issuer")?;
            validate_auth_url(&issuer)?;
            ensure!(
                issuer.query().is_none(),
                "OIDC issuer must not contain a query"
            );
            for (name, value) in [
                ("client-id", &oidc.client_id),
                ("admin-claim", &oidc.admin_claim),
                ("admin-value", &oidc.admin_value),
            ] {
                ensure!(
                    !value.is_empty()
                        && value.len() <= 512
                        && value.trim() == value
                        && !value.chars().any(char::is_control),
                    "invalid OIDC {name}"
                );
            }
        }
        ensure!(
            !self.allowed_hosts.is_empty(),
            "allowed-hosts must not be empty"
        );
        crate::server::core::publish::validate_cache_name(&self.publish.default_cache)?;
        for url in [&self.api_endpoint, &self.publish.upstream]
            .into_iter()
            .chain(self.publish.attic_endpoint.iter())
            .chain(self.publish.direct_endpoint.iter())
            .chain(self.publish.pin_endpoint.iter())
        {
            ensure!(
                matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
                "endpoints must be HTTP URLs"
            );
            ensure!(
                url.username().is_empty() && url.password().is_none(),
                "endpoint credentials must be supplied through files"
            );
            ensure!(
                url.query().is_none() && url.fragment().is_none(),
                "endpoints must not contain queries or fragments"
            );
        }
        for path in self
            .token
            .hs256_secret_file
            .iter()
            .chain(self.publish.attic_token_file.iter())
            .chain(self.publish.pin_token_file.iter())
            .chain(self.auth.oidc.iter().map(|oidc| &oidc.client_secret_file))
            .chain(self.build.ssh_key_file.iter())
        {
            ensure!(
                path.is_absolute() && !path.starts_with("/nix/store"),
                "secret files must be absolute paths outside the Nix store"
            );
        }
        self.log_cap_bytes()?;
        ensure!(
            self.artifacts.max_bytes()? >= 1024 && self.artifacts.max_run_bytes()? >= 1024,
            "artifact limits must be at least 1 KiB"
        );
        for (system, path) in &self.jobs.muros_step {
            crate::server::core::builder::validate_word(system)
                .context("jobs.muros-step system")?;
            ensure!(
                path.starts_with("/nix/store/") && path.ends_with("bin/muros"),
                "jobs.muros-step.{system} must be a Nix store path ending in bin/muros"
            );
        }
        Ok(())
    }

    pub fn log_cap_bytes(&self) -> Result<u64> {
        let bytes = bytes(&self.build.log_cap).context("build.log-cap")?;
        ensure!(bytes >= 1024, "log cap must be at least 1 KiB");
        Ok(bytes)
    }

    pub fn token_key(&self) -> Result<Option<crate::server::token::TokenKey>> {
        self.token
            .hs256_secret_file
            .as_ref()
            .map(|path| {
                let secret = std::fs::read(path).context("reading token secret")?;
                crate::server::token::TokenKey::new(&secret, self.api_endpoint.as_str())
            })
            .transpose()
    }
}

pub(crate) fn validate_auth_url(url: &Url) -> Result<()> {
    let loopback = match url.host() {
        Some(url::Host::Domain("localhost")) => true,
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback),
        "OIDC endpoints require HTTPS except on loopback"
    );
    ensure!(
        url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "invalid OIDC endpoint"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn documented_template_parses() -> Result<()> {
        let config: Config = toml::from_str(include_str!("config-template.toml"))?;
        config.validate()?;
        assert_eq!(config.build.timeout, Duration::from_secs(10800));
        assert_eq!(config.log_cap_bytes()?, 64 * 1024 * 1024);
        assert_eq!(config.auth.oidc.unwrap().admin_value, "admin");
        assert_eq!(config.artifacts.max_bytes()?, 2 << 30);
        assert_eq!(config.artifacts.max_run_bytes()?, 10 << 30);
        assert_eq!(
            config.retention.artifact_age,
            Duration::from_secs(30 * 86400)
        );
        Ok(())
    }

    #[test]
    fn sizes_take_binary_suffixes() -> Result<()> {
        assert_eq!(bytes("512")?, 512);
        assert_eq!(bytes("1 KiB")?, 1024);
        assert_eq!(bytes("3MiB")?, 3 << 20);
        assert_eq!(bytes("2GiB")?, 2 << 30);
        assert_eq!(bytes("1TiB")?, 1 << 40);
        for bad in ["", "GiB", "1.5GiB", "-1", "1GB", "99999999999TiB"] {
            assert!(bytes(bad).is_err(), "{bad}");
        }
        let config: Config = toml::from_str("[artifacts]\nmax-size = '512B'")?;
        assert!(config.validate().is_err());
        Ok(())
    }

    #[test]
    fn job_step_paths_name_a_system_and_a_store_executable() -> Result<()> {
        let config: Config = toml::from_str(
            "[jobs.muros-step]\naarch64-linux = '/nix/store/abc-muros-static/bin/muros'",
        )?;
        config.validate()?;
        for bad in [
            "aarch64-linux = '/usr/bin/muros'",
            "aarch64-linux = '/nix/store/abc-muros/bin/murosd'",
            "'bad system' = '/nix/store/abc-muros/bin/muros'",
        ] {
            let config: Config = toml::from_str(&format!("[jobs.muros-step]\n{bad}"))?;
            assert!(config.validate().is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn proxy_auth_requires_safe_endpoints_headers_and_groups() -> Result<()> {
        let config: Config = toml::from_str(
            "[auth.proxy]\nheader='X-User'\ngroups-header='X-Groups'\ntrusted-proxies=['127.0.0.1']",
        )?;
        config.validate()?;
        for endpoint in [
            "http://example.org/",
            "https://example.org/nested/",
            "http://localhost.example.org/",
            "http://[::]/",
        ] {
            let mut bad = config.clone();
            bad.api_endpoint = endpoint.parse()?;
            assert!(bad.validate().is_err(), "{endpoint}");
        }
        for endpoint in ["https://example.org/", "http://127.0.0.1/", "http://[::1]/"] {
            let mut valid = config.clone();
            valid.api_endpoint = endpoint.parse()?;
            valid.validate()?;
        }
        for header in [
            "",
            "Bad Header",
            "Host",
            "Authorization",
            "Cookie",
            "Origin",
            "X-Forwarded-For",
            "X-Groups",
        ] {
            let mut bad = config.clone();
            bad.auth.proxy.as_mut().unwrap().header = header.into();
            assert!(bad.validate().is_err(), "{header}");
        }
        for group in ["", " ", "admin,users", "admin\n", " admin"] {
            let mut bad = config.clone();
            bad.auth.proxy.as_mut().unwrap().admin_group = group.into();
            assert!(bad.validate().is_err(), "{group}");
        }
        let mut bad = config.clone();
        bad.auth.proxy.as_mut().unwrap().trusted_proxies.clear();
        assert!(bad.validate().is_err());
        Ok(())
    }

    #[test]
    fn oidc_issuer_is_exact_and_endpoints_are_secure() -> Result<()> {
        let mut config = Config::default();
        config.auth.oidc = Some(Oidc {
            issuer: "https://id.example".into(),
            client_id: "muros".into(),
            client_secret_file: "/run/secret".into(),
            admin_claim: "build_role".into(),
            admin_value: "admin".into(),
            trusted_proxies: Vec::new(),
        });
        config.validate()?;
        assert_eq!(
            config.auth.oidc.as_ref().unwrap().issuer,
            "https://id.example"
        );
        for issuer in [
            "http://id.example",
            "https://id.example?query=1",
            "https://user:pass@id.example",
            "https://id.example/#fragment",
            "not-a-url",
        ] {
            config.auth.oidc.as_mut().unwrap().issuer = issuer.into();
            assert!(config.validate().is_err(), "{issuer}");
        }
        assert!(validate_auth_url(&"https://id.example/keys?version=1".parse()?).is_ok());
        Ok(())
    }

    #[test]
    fn parent_proc_requires_explicit_server_configuration() -> Result<()> {
        use crate::server::core::eval::ProcfsMode;
        assert_eq!(Config::default().eval.procfs, ProcfsMode::Private);
        let config: Config = toml::from_str("[eval]\nprocfs = 'parent-read-only'")?;
        config.validate()?;
        assert_eq!(config.eval.procfs, ProcfsMode::ParentReadOnly);
        assert!(toml::from_str::<Config>("[eval]\nprocfs = 'auto'").is_err());
        assert!(toml::from_str::<Config>("[eval]\nprocfs = 'host'").is_err());
        Ok(())
    }

    #[test]
    fn rejects_bad_settings() {
        for content in [
            "[build]\nmax-concurrent = 0",
            "[polling]\ndefault-interval = '0s'",
            "[token]\nhs256-secret-file = '/nix/store/secret'",
            "[build]\nlog-cap = '18446744073709551615MiB'",
        ] {
            assert!(
                toml::from_str::<Config>(content)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
        assert!(toml::from_str::<Config>("[build]\ntimeot = '3h'").is_err());
    }
}
