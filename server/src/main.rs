use std::{net::SocketAddr, path::PathBuf};

use anyhow::Result;
use clap::{Parser, ValueEnum};
use muros_server::{AppState, api, config::Config};

#[derive(Parser)]
#[command(version, about = "Remote Nix build server")]
struct Args {
    #[arg(short = 'f', long, default_value = "/etc/murosd.toml")]
    config: PathBuf,
    #[arg(long, value_enum, default_value = "monolithic")]
    mode: Mode,
}

#[derive(Clone, ValueEnum)]
enum Mode {
    Monolithic,
    CheckConfig,
}

fn main() -> Result<()> {
    if let Some(result) = muros_server::recipes::worker_entry() {
        return result;
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve())
}

async fn serve() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "muros_server=info,murosd=info".into()),
        )
        .init();
    let args = Args::parse();
    let config = Config::load(&args.config)?;
    if matches!(args.mode, Mode::CheckConfig) {
        println!("configuration is valid");
        return Ok(());
    }
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    let state = AppState::new(config).await?;
    let pipeline = muros_server::pipeline::Pipeline::start(state.clone()).await?;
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
