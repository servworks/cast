use std::{path::PathBuf, process::ExitCode, sync::Arc};

use anyhow::{Context, Result};
use clap::Parser;
use muros_forge::{config::Config, hooks, murosd::Murosd, status::Follower};
use tokio::sync::watch;

#[derive(Parser)]
#[command(about = "Connect Gitea and GitHub to muros through triggers and the event feed")]
struct Args {
    #[arg(short = 'f', long, default_value = "/etc/muros-forge/config.toml")]
    config: PathBuf,
}

async fn serve(config: Arc<Config>) -> Result<()> {
    let murosd = Murosd::new(config.murosd.clone(), config.token_file.clone())?;
    let (stop, stopped) = watch::channel(false);
    let follower = Follower::new(config.clone(), murosd.clone())?;
    let following = tokio::spawn(follower.run(stopped.clone()));
    let listener = tokio::net::TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("listening on {}", config.listen))?;
    tracing::info!(address = %config.listen, "listening");
    let mut shutdown = stopped.clone();
    let server = axum::serve(listener, hooks::router(hooks::Hooks::new(config, murosd)))
        .with_graceful_shutdown(async move {
            let _ = shutdown.changed().await;
        });
    let server = tokio::spawn(async move { server.await });
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
    let _ = stop.send(true);
    server.await??;
    following.await?;
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "muros_forge=info".into()),
        )
        .init();
    let args = Args::parse();
    let result = match Config::load(&args.config) {
        Ok(config) => serve(Arc::new(config)).await,
        Err(error) => Err(error),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("muros-forge: {error:#}");
            ExitCode::FAILURE
        }
    }
}
