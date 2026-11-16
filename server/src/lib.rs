pub mod access;
pub mod api;
pub mod attempts;
pub mod builders;
pub mod ci;
pub mod config;
pub mod database;
pub mod feed;
pub mod forge;
pub mod import_state;
pub mod locks;
pub mod logs;
pub mod manifests;
pub mod pipeline;
pub mod publishing;
pub mod recipes;
pub mod retention;
pub mod reuse;
pub mod roots;
pub mod rules;
pub mod scheduler;
pub mod schedules;
pub mod secrets;
pub mod triggers;
mod ui;
pub mod workers;

use std::sync::Arc;

use anyhow::Result;
use sea_orm::DatabaseConnection;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<config::Config>,
    pub db: DatabaseConnection,
    pub token_key: Option<muros_token::TokenKey>,
    pub(crate) builders_lock: Arc<tokio::sync::Mutex<()>>,
    pub logs: Arc<logs::Hub>,
    pub(crate) roots_lock: Arc<tokio::sync::Mutex<()>>,
    pub(crate) run_control: Arc<tokio::sync::Mutex<()>>,
    pub(crate) dispatch: Arc<tokio::sync::Notify>,
    pub(crate) evaluating: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    pub(crate) oidc_limit: Arc<tokio::sync::Semaphore>,
    pub(crate) oidc: Arc<access::oidc::OidcState>,
    pub(crate) hook_limit: Arc<tokio::sync::Semaphore>,
    pub(crate) hook_bodies: Arc<tokio::sync::Semaphore>,
    pub(crate) log_streams: Arc<tokio::sync::Semaphore>,
    pub(crate) admin_log_streams: Arc<tokio::sync::Semaphore>,
    pub(crate) source_locks: Arc<pipeline::SourceLocks>,
    pub(crate) status_dispatch: Arc<tokio::sync::Mutex<()>>,
    pub(crate) forge_client: reqwest::Client,
    pub(crate) feed: Arc<feed::Feed>,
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
        for directory in ["worktrees", "logs", "gcroots"] {
            tokio::fs::create_dir_all(config.state.path.join(directory)).await?;
        }
        let token_key = config.token_key()?;
        let db = database::connect(&config.database.url).await?;
        let streams = (config.api.max_log_streams, config.api.admin_log_streams);
        let state = Self {
            config: Arc::new(config),
            db,
            token_key,
            builders_lock: Arc::new(tokio::sync::Mutex::new(())),
            logs: Arc::new(logs::Hub::default()),
            roots_lock: Arc::new(tokio::sync::Mutex::new(())),
            run_control: Arc::new(tokio::sync::Mutex::new(())),
            dispatch: Arc::default(),
            evaluating: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
            oidc_limit: Arc::new(tokio::sync::Semaphore::new(8)),
            oidc: Arc::default(),
            hook_limit: Arc::new(tokio::sync::Semaphore::new(8)),
            hook_bodies: Arc::new(tokio::sync::Semaphore::new(64)),
            log_streams: Arc::new(tokio::sync::Semaphore::new(streams.0)),
            admin_log_streams: Arc::new(tokio::sync::Semaphore::new(streams.1)),
            source_locks: Arc::default(),
            status_dispatch: Arc::default(),
            feed: Arc::default(),
            forge_client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(std::time::Duration::from_secs(5))
                .timeout(std::time::Duration::from_secs(20))
                .user_agent(concat!("muros/", env!("CARGO_PKG_VERSION")))
                .build()?,
        };
        Ok(state)
    }
}
