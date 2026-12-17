pub mod access;
pub mod action_cache;
pub mod admin;
pub mod api;
pub mod attempts;
pub mod badge;
pub mod builders;
pub mod cas;
pub mod changes;
pub mod ci;
pub mod config;
pub mod core;
pub mod database;
pub mod feed;
pub mod forge;
pub mod import_state;
pub mod locks;
pub mod logs;
pub mod manifests;
pub mod pipeline;
pub mod provenance;
pub mod publishing;
pub mod recipes;
pub mod retention;
pub mod reuse;
pub mod roots;
pub mod rules;
pub mod s3;
pub mod scheduler;
pub mod schedules;
pub mod secrets;
pub mod serve;
pub mod token;
pub mod triggers;
pub mod webhooks;
pub mod workers;

use std::sync::Arc;

use anyhow::Result;
use sea_orm::DatabaseConnection;

type PublishExchangerMap =
    std::collections::HashMap<(String, String, String), Arc<oath::client::TokenExchanger>>;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<config::Config>,
    pub db: DatabaseConnection,
    /// Read-only connections for pages and listings; the same pool as `db` except on SQLite files.
    pub reader: DatabaseConnection,
    pub token_key: Option<crate::server::token::TokenKey>,
    pub mldsa65_signer: Option<Arc<fips204::ml_dsa_65::PrivateKey>>,
    pub mldsa65_verifier: Option<Arc<fips204::ml_dsa_65::PublicKey>>,
    pub s3: Option<Arc<s3::S3Client>>,
    pub(crate) proxy_auth: Option<Arc<oath::config::LoadedProxyAuth>>,
    pub(crate) publish_exchangers: Arc<tokio::sync::Mutex<PublishExchangerMap>>,
    pub(crate) auth_flows: Arc<access::flows::AuthFlows>,
    pub(crate) builders_lock: Arc<tokio::sync::Mutex<()>>,
    pub logs: Arc<logs::Hub>,
    pub(crate) roots_lock: Arc<tokio::sync::Mutex<()>>,
    pub(crate) run_control: Arc<tokio::sync::Mutex<()>>,
    pub(crate) dispatch: Arc<tokio::sync::Notify>,
    pub(crate) evaluating: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    pub(crate) oidc_limit: Arc<tokio::sync::Semaphore>,
    pub(crate) oidc: Arc<access::oidc::OidcState>,
    pub(crate) hook_limit: Arc<tokio::sync::Semaphore>,
    pub(crate) trigger_bodies: Arc<tokio::sync::Semaphore>,
    pub(crate) log_streams: Arc<tokio::sync::Semaphore>,
    pub(crate) admin_log_streams: Arc<tokio::sync::Semaphore>,
    pub(crate) cas_uploads: Arc<tokio::sync::Semaphore>,
    pub(crate) source_locks: Arc<pipeline::SourceLocks>,
    pub(crate) feed: Arc<feed::Feed>,
    pub(crate) ephemeral_secrets: Arc<
        std::sync::Mutex<
            std::collections::HashMap<String, std::collections::BTreeMap<String, String>>,
        >,
    >,
}

impl AppState {
    pub async fn new(config: config::Config) -> Result<Self> {
        let state = Self::connect(config).await?;
        builders::reconcile(&state).await?;
        Ok(state)
    }

    pub async fn connect(config: config::Config) -> Result<Self> {
        config.validate()?;
        tokio::fs::create_dir_all(&config.state.path).await?;
        for directory in [
            "worktrees",
            "logs",
            "gcroots",
            "cas",
            "adhoc",
            "action-cache",
        ] {
            tokio::fs::create_dir_all(config.state.path.join(directory)).await?;
        }
        let token_key = config.token_key()?;
        let effective_token = config.effective_token();
        let mldsa65_sk = effective_token
            .mldsa65_secret_file
            .as_deref()
            .map(|path| {
                oath::token::load_mldsa65_secret_file(&oath::config::resolve_credential_path(path))
            })
            .transpose()?;
        let mldsa65_pk = match (&mldsa65_sk, effective_token.mldsa65_pubkey_file.as_deref()) {
            (Some(sk), _) => Some(fips204::traits::Signer::get_public_key(sk)),
            (None, Some(path)) => Some(oath::token::load_mldsa65_pubkey_file(
                &oath::config::resolve_credential_path(path),
            )?),
            (None, None) => None,
        };
        let mldsa65_signer = mldsa65_sk.map(Arc::new);
        let mldsa65_verifier = mldsa65_pk.map(Arc::new);
        let s3 = config
            .storage
            .s3
            .clone()
            .map(s3::S3Client::new)
            .transpose()?
            .map(Arc::new);
        let proxy_auth = config.proxy_auth()?.map(Arc::new);
        let db = database::connect(&config.database.url).await?;
        let reader = database::reader(&config.database.url, &db).await?;
        let streams = (config.api.max_log_streams, config.api.admin_log_streams);
        let state = Self {
            config: Arc::new(config),
            db,
            reader,
            token_key,
            mldsa65_signer,
            mldsa65_verifier,
            s3,
            proxy_auth,
            publish_exchangers: Arc::default(),
            auth_flows: Arc::default(),
            builders_lock: Arc::new(tokio::sync::Mutex::new(())),
            logs: Arc::new(logs::Hub::default()),
            roots_lock: Arc::new(tokio::sync::Mutex::new(())),
            run_control: Arc::new(tokio::sync::Mutex::new(())),
            dispatch: Arc::default(),
            evaluating: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
            oidc_limit: Arc::new(tokio::sync::Semaphore::new(8)),
            oidc: Arc::default(),
            hook_limit: Arc::new(tokio::sync::Semaphore::new(8)),
            trigger_bodies: Arc::new(tokio::sync::Semaphore::new(64)),
            log_streams: Arc::new(tokio::sync::Semaphore::new(streams.0)),
            admin_log_streams: Arc::new(tokio::sync::Semaphore::new(streams.1)),
            cas_uploads: Arc::new(tokio::sync::Semaphore::new(4)),
            source_locks: Arc::default(),
            feed: Arc::default(),
            ephemeral_secrets: Arc::default(),
        };
        Ok(state)
    }
}
