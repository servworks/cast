use std::{path::PathBuf, process::ExitCode};

use anyhow::Context;
use clap::{Parser, Subcommand};
use muros::{
    client::{
        self,
        cli::{
            ArtifactCommand, BuilderCommand, JobCommand, RepoCommand, RunCommand, SecretCommand,
            SystemCommand,
        },
        step::StepArgs,
    },
    server::{
        admin::AdminCommand,
        core::lua_worker,
        forge,
        serve::{self, Mode},
    },
};

#[derive(Parser)]
#[command(version, about = "Remote Nix build server and CLI")]
struct Args {
    #[arg(short = 'f', long, global = true)]
    config: Option<PathBuf>,
    #[arg(long, global = true)]
    server: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(about = "Run the muros build daemon")]
    Serve {
        #[arg(long, value_enum, default_value = "monolithic")]
        mode: Mode,
    },
    #[command(about = "Administer a muros server")]
    Admin {
        #[command(subcommand)]
        command: AdminCommand,
    },
    #[command(about = "Connect Gitea and GitHub to muros through triggers and the event feed")]
    Forge,
    #[command(about = "Run the CI step worker protocol over stdio or probe worker capabilities")]
    Step(StepArgs),
    Login {
        name: String,
        url: url::Url,
        #[arg(
            help = "Token, or - to read it from stdin; MUROS_TOKEN is used when omitted. A literal token is visible in shell history and process listings"
        )]
        token: Option<String>,
        #[arg(long, help = "Allow plain HTTP to a host other than loopback")]
        insecure_http: bool,
    },
    Use {
        name: String,
    },
    Repo {
        #[command(subcommand)]
        command: RepoCommand,
    },
    Run {
        #[command(subcommand)]
        command: RunCommand,
    },
    Job {
        #[command(subcommand)]
        command: JobCommand,
    },
    #[command(about = "List or download a CI job's artifacts")]
    Artifact {
        #[command(subcommand)]
        command: ArtifactCommand,
    },
    Log {
        id: String,
        #[arg(long)]
        follow: bool,
        #[arg(long, help = "Read an evaluation log by run ID instead of a job log")]
        eval: bool,
    },
    Builder {
        #[command(subcommand)]
        command: BuilderCommand,
    },
    #[command(about = "Run a job of this checkout locally, as a worker would")]
    Exec {
        job: String,
        #[arg(long, default_value = "push")]
        event: String,
        #[arg(long)]
        tag: Option<String>,
        #[arg(long = "input", value_parser = client::cli::input_pair, help = "NAME=VALUE for muros.input; repeatable")]
        inputs: Vec<(String, String)>,
        #[arg(long = "secret", value_parser = client::cli::input_pair, help = "NAME=VALUE or NAME=@FILE; repeatable")]
        secrets: Vec<(String, String)>,
        #[arg(long, help = "Run only this job, not the jobs it needs")]
        only: bool,
        #[arg(long, help = "Run without the bubblewrap sandbox")]
        no_sandbox: bool,
    },
    #[command(about = "Manage job secrets; values are read from stdin and never shown again")]
    Secret {
        #[command(subcommand)]
        command: SecretCommand,
    },
    System {
        #[command(subcommand)]
        command: SystemCommand,
    },
    Health,
}

fn main() -> ExitCode {
    if let Some(result) = lua_worker::worker_entry() {
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error:#}");
                ExitCode::from(2)
            }
        };
    }
    let args = Args::parse();
    if let Command::Step(step_args) = args.command {
        return client::step::run(step_args);
    }
    match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(dispatch(args)),
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::from(2)
        }
    }
}

async fn dispatch(args: Args) -> ExitCode {
    match args.command {
        Command::Serve { mode } => {
            let config = args
                .config
                .unwrap_or_else(|| PathBuf::from("/etc/murosd.toml"));
            match serve::run(config, mode).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("error: {error:#}");
                    ExitCode::from(2)
                }
            }
        }
        Command::Admin { command } => {
            let config = args
                .config
                .unwrap_or_else(|| PathBuf::from("/etc/murosd.toml"));
            let result = tokio::select! {
                result = muros::server::admin::execute(config, command) => result,
                signal = tokio::signal::ctrl_c() => signal.context("handling interrupt").map(|()| 130),
            };
            match result {
                Ok(code) => ExitCode::from(code),
                Err(error) => {
                    eprintln!("error: {error:#}");
                    ExitCode::from(2)
                }
            }
        }
        Command::Forge => {
            let config = args
                .config
                .unwrap_or_else(|| PathBuf::from("/etc/muros-forge/config.toml"));
            forge::run(config).await
        }
        Command::Step(_) => unreachable!(),
        command => {
            let client_cmd = match command {
                Command::Login {
                    name,
                    url,
                    token,
                    insecure_http,
                } => client::cli::Command::Login {
                    name,
                    url,
                    token,
                    insecure_http,
                },
                Command::Use { name } => client::cli::Command::Use { name },
                Command::Repo { command } => client::cli::Command::Repo { command },
                Command::Run { command } => client::cli::Command::Run { command },
                Command::Job { command } => client::cli::Command::Job { command },
                Command::Artifact { command } => client::cli::Command::Artifact { command },
                Command::Log { id, follow, eval } => client::cli::Command::Log { id, follow, eval },
                Command::Builder { command } => client::cli::Command::Builder { command },
                Command::Exec {
                    job,
                    event,
                    tag,
                    inputs,
                    secrets,
                    only,
                    no_sandbox,
                } => client::cli::Command::Exec {
                    job,
                    event,
                    tag,
                    inputs,
                    secrets,
                    only,
                    no_sandbox,
                },
                Command::Secret { command } => client::cli::Command::Secret { command },
                Command::System { command } => client::cli::Command::System { command },
                Command::Health => client::cli::Command::Health,
                Command::Serve { .. }
                | Command::Admin { .. }
                | Command::Forge
                | Command::Step(_) => unreachable!(),
            };
            let client_config = args
                .config
                .or_else(|| std::env::var_os("MUROS_CONFIG").map(PathBuf::from));
            let client_args = client::cli::Args {
                config: client_config,
                server: args.server,
                command: client_cmd,
            };
            client::run(client_args).await
        }
    }
}
