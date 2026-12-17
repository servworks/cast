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
    pub cas: Cas,
    pub exec: Exec,
    pub storage: Storage,
    pub webhooks: Webhooks,
}

/// Outbound webhook delivery settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Webhooks {
    #[serde(alias = "allow_private_urls")]
    pub allow_private_urls: bool,
    #[serde(default = "default_webhook_timeout_secs", alias = "timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_webhook_max_attempts", alias = "max_attempts")]
    pub max_attempts: u32,
}

fn default_webhook_timeout_secs() -> u64 {
    10
}

fn default_webhook_max_attempts() -> u32 {
    3
}

impl Default for Webhooks {
    fn default() -> Self {
        Self {
            allow_private_urls: false,
            timeout_secs: default_webhook_timeout_secs(),
            max_attempts: default_webhook_max_attempts(),
        }
    }
}

/// Optional external object storage settings.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Storage {
    pub s3: Option<S3Storage>,
}

/// Generic S3-compatible object storage configuration (optional; local disk is default).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct S3Storage {
    pub endpoint: Url,
    pub bucket: String,
    #[serde(default)]
    pub prefix: String,
    #[serde(default = "default_s3_region")]
    pub region: String,
    #[serde(default = "default_true", alias = "force_path_style")]
    pub force_path_style: bool,
    #[serde(default, alias = "access_key_file")]
    pub access_key_file: Option<PathBuf>,
    #[serde(default, alias = "secret_key_file")]
    pub secret_key_file: Option<PathBuf>,
    #[serde(default, alias = "credentials_url")]
    pub credentials_url: Option<Url>,
    #[serde(default, alias = "token_file")]
    pub token_file: Option<PathBuf>,
}

fn default_s3_region() -> String {
    "us-east-1".into()
}

fn default_true() -> bool {
    true
}

/// Content-addressed blob store settings for ad-hoc remote builds.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Cas {
    pub max_size: String,
    pub max_blob_size: String,
    pub max_upload_size: String,
}

impl Default for Cas {
    fn default() -> Self {
        Self {
            max_size: "50GiB".into(),
            max_blob_size: "128MiB".into(),
            max_upload_size: "256MiB".into(),
        }
    }
}

impl Cas {
    pub fn max_bytes(&self) -> Result<u64> {
        bytes(&self.max_size).context("cas.max-size")
    }

    pub fn max_blob_bytes(&self) -> Result<u64> {
        bytes(&self.max_blob_size).context("cas.max-blob-size")
    }

    pub fn max_upload_bytes(&self) -> Result<u64> {
        bytes(&self.max_upload_size).context("cas.max-upload-size")
    }
}

/// Ad-hoc remote `cast exec` and action cache settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Exec {
    pub enabled: bool,
    pub max_concurrent: usize,
    pub priority: i32,
    #[serde(with = "humantime_serde")]
    pub adhoc_age: Duration,
    #[serde(with = "humantime_serde")]
    pub action_cache_age: Duration,
    pub action_cache_max_size: String,
}

impl Default for Exec {
    fn default() -> Self {
        Self {
            enabled: true,
            max_concurrent: 4,
            priority: 10,
            adhoc_age: Duration::from_secs(24 * 3600),
            action_cache_age: Duration::from_secs(30 * 86400),
            action_cache_max_size: "50GiB".into(),
        }
    }
}

impl Exec {
    pub fn action_cache_max_bytes(&self) -> Result<u64> {
        bytes(&self.action_cache_max_size).context("exec.action-cache-max-size")
    }
}

/// CI job runtime settings.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Jobs {
    /// `cast-step` executables for worker systems other than cast's own.
    pub cast_step: std::collections::BTreeMap<String, PathBuf>,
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
            cas: Cas::default(),
            exec: Exec::default(),
            storage: Storage::default(),
            webhooks: Webhooks::default(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Secrets {
    pub key_file: Option<PathBuf>,
    #[serde(default)]
    pub previous_key_files: Vec<PathBuf>,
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
            url: "sqlite:///var/lib/cast/server.db?mode=rwc".into(),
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
            path: "/var/lib/cast".into(),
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
    #[serde(
        default = "default_health_check_interval_secs",
        alias = "health_check_interval_secs"
    )]
    pub health_check_interval_secs: u64,
}

fn default_health_check_interval_secs() -> u64 {
    300
}

impl Default for Build {
    fn default() -> Self {
        Self {
            gc_roots: "/nix/var/nix/gcroots/per-user/cast".into(),
            max_concurrent: 8,
            timeout: Duration::from_secs(10800),
            max_silent_time: Duration::from_secs(1200),
            log_cap: "64MiB".into(),
            cancel_running: false,
            ssh_key_file: None,
            ssh_key_runtime_dir: "/run/cast".into(),
            extra_substituters: vec![],
            probe_expression: None,
            probe_timeout: Duration::from_secs(300),
            post_build: vec![],
            shutdown_grace: Duration::ZERO,
            default_nixpkgs: "github:NixOS/nixpkgs/nixos-unstable".into(),
            health_check_interval_secs: default_health_check_interval_secs(),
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
    pub bank_endpoint: Option<Url>,
    pub direct_endpoint: Option<Url>,
    pub pin_endpoint: Option<Url>,
    pub upstream: Url,
    pub default_cache: String,
    pub bank_token_file: Option<PathBuf>,
    pub pin_token_file: Option<PathBuf>,
    #[serde(alias = "token_exchange_url")]
    pub token_exchange_url: Option<Url>,
    #[serde(alias = "subject_token_file")]
    pub subject_token_file: Option<PathBuf>,
    #[serde(alias = "bank_audience")]
    pub bank_audience: Option<String>,
    #[serde(alias = "pin_audience")]
    pub pin_audience: Option<String>,
    #[serde(alias = "token_exchange_ttl_secs")]
    pub token_exchange_ttl_secs: Option<u64>,
    pub max_attempts: i32,
    pub concurrency: usize,
}
impl Default for Publish {
    fn default() -> Self {
        Self {
            bank_endpoint: None,
            direct_endpoint: None,
            pin_endpoint: None,
            upstream: Url::parse("https://cache.nixos.org/").unwrap(),
            default_cache: "packages".into(),
            bank_token_file: None,
            pin_token_file: None,
            token_exchange_url: None,
            subject_token_file: None,
            bank_audience: None,
            pin_audience: None,
            token_exchange_ttl_secs: None,
            max_attempts: 10,
            concurrency: 4,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Auth {
    pub oidc: Option<Oidc>,
    pub proxy: Option<Proxy>,
    pub token: Option<Token>,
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
fn default_proxy_header() -> String {
    "X-Forwarded-Preferred-Username".into()
}
fn default_proxy_groups_header() -> String {
    "X-Forwarded-Groups".into()
}

/// Normalizes IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) to their IPv4 form.
pub fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    }
}

/// Single IP address or CIDR network prefix (IPv4 or IPv6) for `trusted-proxies`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IpCidr {
    addr: IpAddr,
    prefix: u8,
}

impl IpCidr {
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (normalize_ip(self.addr), normalize_ip(ip)) {
            (IpAddr::V4(net), IpAddr::V4(target)) => {
                if self.prefix == 0 {
                    return true;
                }
                let Some(shift) = 32u32.checked_sub(u32::from(self.prefix)) else {
                    return false;
                };
                let mask = u32::MAX.checked_shl(shift).unwrap_or(0);
                (u32::from(net) & mask) == (u32::from(target) & mask)
            }
            (IpAddr::V6(net), IpAddr::V6(target)) => {
                if self.prefix == 0 {
                    return true;
                }
                let Some(shift) = 128u32.checked_sub(u32::from(self.prefix)) else {
                    return false;
                };
                let mask = u128::MAX.checked_shl(shift).unwrap_or(0);
                (u128::from(net) & mask) == (u128::from(target) & mask)
            }
            _ => false,
        }
    }
}

impl std::str::FromStr for IpCidr {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        if let Some((ip_s, pref_s)) = s.split_once('/') {
            let raw_addr: IpAddr = ip_s
                .parse()
                .with_context(|| format!("invalid IP in CIDR {s:?}"))?;
            let raw_prefix: u8 = pref_s
                .parse()
                .with_context(|| format!("invalid prefix length in CIDR {s:?}"))?;
            match raw_addr {
                IpAddr::V4(v4) => {
                    ensure!(
                        raw_prefix <= 32,
                        "CIDR prefix {raw_prefix} exceeds 32 in {s:?}"
                    );
                    Ok(Self {
                        addr: IpAddr::V4(v4),
                        prefix: raw_prefix,
                    })
                }
                IpAddr::V6(v6) => {
                    ensure!(
                        raw_prefix <= 128,
                        "CIDR prefix {raw_prefix} exceeds 128 in {s:?}"
                    );
                    if let Some(v4) = v6.to_ipv4_mapped() {
                        let v4_prefix = raw_prefix.checked_sub(96).with_context(|| {
                            format!(
                                "IPv4-mapped IPv6 CIDR prefix {raw_prefix} must be >= 96 in {s:?}"
                            )
                        })?;
                        Ok(Self {
                            addr: IpAddr::V4(v4),
                            prefix: v4_prefix,
                        })
                    } else {
                        Ok(Self {
                            addr: IpAddr::V6(v6),
                            prefix: raw_prefix,
                        })
                    }
                }
            }
        } else {
            let raw_addr: IpAddr = s.parse().with_context(|| format!("invalid IP {s:?}"))?;
            let addr = normalize_ip(raw_addr);
            let prefix = match addr {
                IpAddr::V4(_) => 32,
                IpAddr::V6(_) => 128,
            };
            Ok(Self { addr, prefix })
        }
    }
}

impl std::fmt::Display for IpCidr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

impl serde::Serialize for IpCidr {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> serde::Deserialize<'de> for IpCidr {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Proxy {
    #[serde(default = "default_proxy_header")]
    pub header: String,
    #[serde(default = "default_proxy_groups_header", alias = "groups_header")]
    pub groups_header: String,
    #[serde(default, alias = "trusted_proxies")]
    pub trusted_proxies: Vec<IpCidr>,
    #[serde(default, alias = "trusted_unix_socket")]
    pub trusted_unix_socket: bool,
    #[serde(default, alias = "proxy_secret_file")]
    pub proxy_secret_file: Option<PathBuf>,
    #[serde(default = "admin_value", alias = "admin_group")]
    pub admin_group: String,
}

impl Proxy {
    pub fn to_oath_config(&self) -> oath::config::ProxyAuthConfig {
        oath::config::ProxyAuthConfig {
            trusted_proxies: self
                .trusted_proxies
                .iter()
                .map(ToString::to_string)
                .collect(),
            trusted_unix_socket: self.trusted_unix_socket,
            proxy_secret_file: self.proxy_secret_file.clone(),
            header: self.header.clone(),
            groups_header: self.groups_header.clone(),
            admin_group: self.admin_group.clone(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Token {
    #[serde(alias = "hs512_secret_file")]
    pub hs512_secret_file: Option<PathBuf>,
    #[serde(alias = "mldsa65_secret_file")]
    pub mldsa65_secret_file: Option<PathBuf>,
    #[serde(alias = "mldsa65_pubkey_file")]
    pub mldsa65_pubkey_file: Option<PathBuf>,
    #[serde(alias = "hs256_secret_file")]
    pub hs256_secret_file: Option<PathBuf>,
    #[serde(alias = "jwks_url")]
    pub jwks_url: Option<String>,
    #[serde(default = "default_jwks_refresh_secs", alias = "jwks_refresh_secs")]
    pub jwks_refresh_secs: u64,
    #[serde(alias = "revocations_url")]
    pub revocations_url: Option<String>,
    #[serde(alias = "revocations_bearer_token_file")]
    pub revocations_bearer_token_file: Option<PathBuf>,
    #[serde(
        default = "default_revocations_poll_secs",
        alias = "revocations_poll_secs"
    )]
    pub revocations_poll_secs: u64,
    #[serde(alias = "revocation_webhook_secret_file")]
    pub revocation_webhook_secret_file: Option<PathBuf>,
    pub issuer: Option<String>,
    pub audience: Option<String>,
    #[serde(alias = "require_registered_jti")]
    pub require_registered_jti: bool,
}

fn default_jwks_refresh_secs() -> u64 {
    300
}

fn default_revocations_poll_secs() -> u64 {
    60
}

impl Default for Token {
    fn default() -> Self {
        Self {
            hs512_secret_file: None,
            mldsa65_secret_file: None,
            mldsa65_pubkey_file: None,
            hs256_secret_file: None,
            jwks_url: None,
            jwks_refresh_secs: default_jwks_refresh_secs(),
            revocations_url: None,
            revocations_bearer_token_file: None,
            revocations_poll_secs: default_revocations_poll_secs(),
            revocation_webhook_secret_file: None,
            issuer: None,
            audience: None,
            require_registered_jti: false,
        }
    }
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
        if self.publish.bank_endpoint.is_some() && self.publish.direct_endpoint.is_none() {
            tracing::warn!(
                "publish.bank-endpoint is set without publish.direct-endpoint; NARs over 95 MB will fail to publish"
            );
        }
        ensure!(
            self.forges.is_none(),
            "[forges.*] moved to cast-forge; configure webhooks and statuses there"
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
                !proxy.trusted_unix_socket,
                "auth.proxy.trusted-unix-socket is unsupported because cast serve only binds TCP; use trusted-proxies or proxy-secret-file"
            );
            ensure!(
                !proxy.trusted_proxies.is_empty() || proxy.proxy_secret_file.is_some(),
                "proxy auth requires at least one trust anchor (trusted-proxies or proxy-secret-file)"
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
            .chain(self.publish.bank_endpoint.iter())
            .chain(self.publish.direct_endpoint.iter())
            .chain(self.publish.pin_endpoint.iter())
            .chain(self.publish.token_exchange_url.iter())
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
        let effective_token = self.effective_token();
        for (name, raw_url) in [
            ("jwks-url", &effective_token.jwks_url),
            ("revocations-url", &effective_token.revocations_url),
        ] {
            if let Some(raw_url) = raw_url {
                let parsed =
                    Url::parse(raw_url).with_context(|| format!("invalid token {name}"))?;
                ensure!(
                    matches!(parsed.scheme(), "http" | "https")
                        && parsed.host_str().is_some()
                        && parsed.username().is_empty()
                        && parsed.password().is_none()
                        && parsed.fragment().is_none(),
                    "invalid token {name}"
                );
            }
        }
        for (name, value) in [
            ("issuer", &effective_token.issuer),
            ("audience", &effective_token.audience),
        ] {
            if let Some(value) = value {
                ensure!(
                    !value.is_empty()
                        && value.len() <= 512
                        && value.trim() == value
                        && !value.chars().any(char::is_control),
                    "invalid token {name}"
                );
            }
        }
        if let Some(path) = &effective_token.mldsa65_pubkey_file {
            ensure!(
                path.is_absolute(),
                "token mldsa65-pubkey-file must be an absolute path"
            );
        }
        if let Some(s3) = &self.storage.s3 {
            ensure!(
                matches!(s3.endpoint.scheme(), "http" | "https")
                    && s3.endpoint.host_str().is_some()
                    && s3.endpoint.username().is_empty()
                    && s3.endpoint.password().is_none()
                    && s3.endpoint.query().is_none()
                    && s3.endpoint.fragment().is_none(),
                "storage.s3.endpoint must be a valid HTTP(S) URL without credentials, query, or fragment"
            );
            ensure!(
                !s3.bucket.is_empty()
                    && s3.bucket.len() <= 63
                    && s3.bucket.bytes().all(|b| b.is_ascii_lowercase()
                        || b.is_ascii_digit()
                        || matches!(b, b'-' | b'.')),
                "storage.s3.bucket must be 1..=63 lowercase alphanumeric, '-', or '.' characters"
            );
            ensure!(
                !s3.region.is_empty()
                    && s3.region.len() <= 64
                    && s3.region.bytes().all(|b| b.is_ascii_graphic()),
                "storage.s3.region must be non-empty printable ASCII"
            );
            ensure!(
                !s3.prefix.chars().any(char::is_control)
                    && !s3.prefix.split('/').any(|s| s == ".."),
                "storage.s3.prefix must not contain control characters or '..'"
            );
            let has_static = s3.access_key_file.is_some() && s3.secret_key_file.is_some();
            let partial_static = s3.access_key_file.is_some() != s3.secret_key_file.is_some();
            ensure!(
                !partial_static,
                "storage.s3 requires both access-key-file and secret-key-file when using static keys"
            );
            let has_ephemeral = s3.credentials_url.is_some() && s3.token_file.is_some();
            let partial_ephemeral = s3.credentials_url.is_some() != s3.token_file.is_some();
            ensure!(
                !partial_ephemeral,
                "storage.s3 requires both credentials-url and token-file when using ephemeral credentials"
            );
            ensure!(
                has_static || has_ephemeral,
                "storage.s3 requires either (access-key-file + secret-key-file) or (credentials-url + token-file)"
            );
            if let Some(url) = &s3.credentials_url {
                ensure!(
                    matches!(url.scheme(), "http" | "https")
                        && url.host_str().is_some()
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.fragment().is_none(),
                    "storage.s3.credentials-url must be a valid HTTP(S) URL without embedded credentials"
                );
            }
        }
        for path in self
            .token
            .hs256_secret_file
            .iter()
            .chain(self.token.hs512_secret_file.iter())
            .chain(self.token.mldsa65_secret_file.iter())
            .chain(self.token.revocation_webhook_secret_file.iter())
            .chain(self.auth.token.iter().flat_map(|t| {
                t.hs256_secret_file
                    .iter()
                    .chain(t.hs512_secret_file.iter())
                    .chain(t.mldsa65_secret_file.iter())
                    .chain(t.revocation_webhook_secret_file.iter())
            }))
            .chain(
                self.auth
                    .proxy
                    .iter()
                    .flat_map(|proxy| proxy.proxy_secret_file.iter()),
            )
            .chain(self.publish.bank_token_file.iter())
            .chain(self.publish.pin_token_file.iter())
            .chain(self.publish.subject_token_file.iter())
            .chain(self.storage.s3.iter().flat_map(|s3| {
                s3.access_key_file
                    .iter()
                    .chain(s3.secret_key_file.iter())
                    .chain(s3.token_file.iter())
            }))
            .chain(self.auth.oidc.iter().map(|oidc| &oidc.client_secret_file))
            .chain(self.build.ssh_key_file.iter())
            .chain(self.secrets.key_file.iter())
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
        ensure!(
            self.cas.max_bytes()? >= 1024
                && self.cas.max_blob_bytes()? >= 1024
                && self.cas.max_upload_bytes()? >= 1024,
            "cas limits must be at least 1 KiB"
        );
        ensure!(
            self.exec.max_concurrent > 0 && self.exec.action_cache_max_bytes()? >= 1024,
            "exec limits must be positive"
        );
        for (system, path) in &self.jobs.cast_step {
            crate::server::core::builder::validate_word(system).context("jobs.cast-step system")?;
            ensure!(
                path.starts_with("/nix/store/") && path.ends_with("bin/cast"),
                "jobs.cast-step.{system} must be a Nix store path ending in bin/cast"
            );
        }
        Ok(())
    }

    pub fn log_cap_bytes(&self) -> Result<u64> {
        let bytes = bytes(&self.build.log_cap).context("build.log-cap")?;
        ensure!(bytes >= 1024, "log cap must be at least 1 KiB");
        Ok(bytes)
    }

    pub fn effective_token(&self) -> Token {
        match &self.auth.token {
            Some(auth) => Token {
                hs512_secret_file: auth
                    .hs512_secret_file
                    .clone()
                    .or_else(|| self.token.hs512_secret_file.clone()),
                mldsa65_secret_file: auth
                    .mldsa65_secret_file
                    .clone()
                    .or_else(|| self.token.mldsa65_secret_file.clone()),
                mldsa65_pubkey_file: auth
                    .mldsa65_pubkey_file
                    .clone()
                    .or_else(|| self.token.mldsa65_pubkey_file.clone()),
                hs256_secret_file: auth
                    .hs256_secret_file
                    .clone()
                    .or_else(|| self.token.hs256_secret_file.clone()),
                jwks_url: auth
                    .jwks_url
                    .clone()
                    .or_else(|| self.token.jwks_url.clone()),
                jwks_refresh_secs: if auth.jwks_url.is_some() {
                    auth.jwks_refresh_secs
                } else {
                    self.token.jwks_refresh_secs
                },
                revocations_url: auth
                    .revocations_url
                    .clone()
                    .or_else(|| self.token.revocations_url.clone()),
                revocations_bearer_token_file: auth
                    .revocations_bearer_token_file
                    .clone()
                    .or_else(|| self.token.revocations_bearer_token_file.clone()),
                revocations_poll_secs: if auth.revocations_url.is_some() {
                    auth.revocations_poll_secs
                } else {
                    self.token.revocations_poll_secs
                },
                revocation_webhook_secret_file: auth
                    .revocation_webhook_secret_file
                    .clone()
                    .or_else(|| self.token.revocation_webhook_secret_file.clone()),
                issuer: auth.issuer.clone().or_else(|| self.token.issuer.clone()),
                audience: auth
                    .audience
                    .clone()
                    .or_else(|| self.token.audience.clone()),
                require_registered_jti: auth.require_registered_jti
                    || self.token.require_registered_jti,
            },
            None => self.token.clone(),
        }
    }

    pub fn token_key(&self) -> Result<Option<crate::server::token::TokenKey>> {
        crate::server::token::TokenKey::from_config(
            &self.effective_token(),
            self.api_endpoint.as_str(),
        )
    }

    pub fn proxy_auth(&self) -> Result<Option<oath::config::LoadedProxyAuth>> {
        self.auth
            .proxy
            .as_ref()
            .map(|proxy| proxy.to_oath_config().load())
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
            "[jobs.cast-step]\naarch64-linux = '/nix/store/abc-cast-static/bin/cast'",
        )?;
        config.validate()?;
        for bad in [
            "aarch64-linux = '/usr/bin/cast'",
            "aarch64-linux = '/nix/store/abc-cast/bin/not-cast'",
            "'bad system' = '/nix/store/abc-cast/bin/cast'",
        ] {
            let config: Config = toml::from_str(&format!("[jobs.cast-step]\n{bad}"))?;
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
            client_id: "cast".into(),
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
            "[secrets]\nkey-file = '/nix/store/secrets-key'",
            "[secrets]\nkey-file = 'relative/secrets-key'",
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

    #[test]
    fn unified_auth_token_and_proxy_trust_anchors_validate() -> Result<()> {
        let config: Config = toml::from_str(
            r#"
[auth.token]
hs512-secret-file = "/run/credentials/cast.service/token-hs512"
mldsa65-secret-file = "/run/credentials/cast.service/token-mldsa65"
mldsa65-pubkey-file = "/etc/cast/token-mldsa65.pub"
issuer = "https://auth.servworks.dev/"
audience = "cast"
require-registered-jti = false

[auth.proxy]
proxy-secret-file = "/run/credentials/cast.service/proxy-secret"
"#,
        )?;
        config.validate()?;
        let effective = config.effective_token();
        assert_eq!(
            effective.issuer.as_deref(),
            Some("https://auth.servworks.dev/")
        );
        assert_eq!(effective.audience.as_deref(), Some("cast"));
        assert!(!effective.require_registered_jti);
        let proxy = config.auth.proxy.as_ref().unwrap();
        assert_eq!(proxy.header, "X-Forwarded-Preferred-Username");
        assert_eq!(proxy.groups_header, "X-Forwarded-Groups");

        let no_anchor: Config = toml::from_str("[auth.proxy]\nadmin-group = 'admin'")?;
        assert!(no_anchor.validate().is_err());

        let unix_anchor: Config = toml::from_str("[auth.proxy]\ntrusted-unix-socket = true")?;
        assert!(unix_anchor.validate().is_err());
        Ok(())
    }

    #[test]
    fn ip_cidr_normalizes_ipv4_mapped_ipv6_without_underflow() -> Result<()> {
        let mapped_host: IpCidr = "::ffff:127.0.0.1/128".parse()?;
        assert!(mapped_host.contains("127.0.0.1".parse()?));
        assert!(mapped_host.contains("::ffff:127.0.0.1".parse()?));
        assert!(!mapped_host.contains("127.0.0.2".parse()?));

        let mapped_bare: IpCidr = "::ffff:127.0.0.1".parse()?;
        assert!(mapped_bare.contains("127.0.0.1".parse()?));
        assert!(!mapped_bare.contains("127.0.0.2".parse()?));

        let mapped_net: IpCidr = "::ffff:10.0.0.0/104".parse()?;
        assert!(mapped_net.contains("10.1.2.3".parse()?));
        assert!(mapped_net.contains("::ffff:10.255.0.1".parse()?));
        assert!(!mapped_net.contains("11.0.0.1".parse()?));

        let v4_host: IpCidr = "127.0.0.1/32".parse()?;
        assert!(v4_host.contains("::ffff:127.0.0.1".parse()?));

        assert!("::ffff:10.0.0.0/64".parse::<IpCidr>().is_err());
        assert!("::ffff:10.0.0.0/95".parse::<IpCidr>().is_err());
        Ok(())
    }
}
