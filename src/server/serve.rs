use std::{net::SocketAddr, path::PathBuf};

use anyhow::Result;
use clap::ValueEnum;

use crate::server::{AppState, api, config::Config, pipeline::Pipeline};

#[derive(Clone, ValueEnum)]
pub enum Mode {
    Monolithic,
    CheckConfig,
}

pub fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "cast=info".into());
    match oath::observability::resolve_log_format("CAST") {
        oath::observability::LogFormat::Json => {
            tracing_subscriber::fmt()
                .json()
                .with_env_filter(filter)
                .init();
        }
        oath::observability::LogFormat::Pretty => {
            tracing_subscriber::fmt().with_env_filter(filter).init();
        }
    }
}

pub async fn run(config_path: PathBuf, mode: Mode) -> Result<()> {
    init_tracing();
    let config = Config::load(&config_path)?;
    if matches!(mode, Mode::CheckConfig) {
        println!("configuration is valid");
        return Ok(());
    }
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    let state = AppState::new(config).await?;
    let pipeline = Pipeline::start(state.clone()).await?;
    tracing::info!(address = %listener.local_addr()?, "listening");
    let result = axum::serve(
        listener,
        api::router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown())
    .await;
    pipeline.shutdown().await;
    result?;
    Ok(())
}

async fn shutdown() {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("register SIGTERM");
    tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
}
