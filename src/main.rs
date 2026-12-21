use std::{path::PathBuf, process::ExitCode};

use anyhow::Context;
use cast::{
    client::{
        self,
        cli::{Cli, Command, ServeArgs, ServeCommand, SystemCommand},
    },
    server::{core::lua_worker, forge, serve},
};
use clap::Parser;
use oath::cli::{exit_code_for_error, print_completions};

fn main() -> ExitCode {
    oath::tls::install_pq_crypto_provider();
    if let Some(result) = lua_worker::worker_entry() {
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error:#}");
                ExitCode::from(2)
            }
        };
    }

    let cli = Cli::parse();
    match &cli.command {
        Command::GenCompletions { shell }
        | Command::System {
            command: SystemCommand::Completions { shell },
        } => {
            print_completions::<Cli>("cast", *shell);
            return ExitCode::SUCCESS;
        }
        Command::Step(_)
        | Command::Serve(ServeArgs {
            command: Some(ServeCommand::Step(_)),
            ..
        }) => {
            let step_args = match cli.command {
                Command::Step(args) => args,
                Command::Serve(ServeArgs {
                    command: Some(ServeCommand::Step(args)),
                    ..
                }) => args,
                _ => unreachable!(),
            };
            return client::step::run(step_args);
        }
        _ => {}
    }

    match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(dispatch(cli)),
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::from(1)
        }
    }
}

async fn dispatch(cli: Cli) -> ExitCode {
    match cli.command {
        Command::Serve(ServeArgs { mode, command }) => match command {
            None => run_controller(cli.global.config, mode).await,
            Some(ServeCommand::Controller { mode }) => {
                run_controller(cli.global.config, mode).await
            }
            Some(ServeCommand::Forge) => run_forge(cli.global.config).await,
            Some(ServeCommand::Step(_)) => unreachable!(),
        },
        Command::Forge => run_forge(cli.global.config).await,
        Command::Admin { command } => {
            let config = cli
                .global
                .config
                .clone()
                .unwrap_or_else(|| PathBuf::from("/etc/cast.toml"));
            let result = tokio::select! {
                result = cast::server::admin::execute(config, &cli.global, command) => result,
                signal = tokio::signal::ctrl_c() => signal.context("handling interrupt").map(|()| 130),
            };
            match result {
                Ok(code) => ExitCode::from(code),
                Err(error) => {
                    eprintln!("error: {error:#}");
                    ExitCode::from(exit_code_for_error(&error) as u8)
                }
            }
        }
        Command::Step(_) | Command::GenCompletions { .. } => unreachable!(),
        _ => client::run(cli).await,
    }
}

async fn run_controller(config: Option<PathBuf>, mode: serve::Mode) -> ExitCode {
    let config = config.unwrap_or_else(|| PathBuf::from("/etc/cast.toml"));
    match serve::run(config, mode).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::from(exit_code_for_error(&error) as u8)
        }
    }
}

async fn run_forge(config: Option<PathBuf>) -> ExitCode {
    let config = config.unwrap_or_else(|| PathBuf::from("/etc/cast-forge/config.toml"));
    forge::run(config).await
}
