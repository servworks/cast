use std::{path::PathBuf, process::ExitCode};

use anyhow::Context;
use cast::{
    client::{
        self,
        cli::{
            ArtifactCommand, BuilderCommand, JobCommand, RepoCommand, RunCommand, SecretCommand,
            SshKeyCommand, SystemCommand,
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
use clap::{CommandFactory, Parser, Subcommand};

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
    #[command(about = "Run the cast build daemon")]
    Serve {
        #[arg(long, value_enum, default_value = "monolithic")]
        mode: Mode,
    },
    #[command(about = "Administer a cast server")]
    Admin {
        #[command(subcommand)]
        command: AdminCommand,
    },
    #[command(about = "Connect Gitea and GitHub to cast through triggers and the event feed")]
    Forge,
    #[command(about = "Run the CI step worker protocol over stdio or probe worker capabilities")]
    Step(StepArgs),
    Login {
        name: String,
        url: url::Url,
        #[arg(
            conflicts_with_all = ["web", "ssh"],
            help = "Token, or - to read it from stdin; CAST_TOKEN is used when omitted. A literal token is visible in shell history and process listings"
        )]
        token: Option<String>,
        #[arg(
            long,
            conflicts_with = "ssh",
            help = "Sign in via browser redirect flow"
        )]
        web: bool,
        #[arg(
            long,
            conflicts_with = "web",
            help = "Sign in using a registered SSH key"
        )]
        ssh: bool,
        #[arg(
            long,
            requires = "ssh",
            help = "Path to SSH private key identity for --ssh"
        )]
        identity: Option<PathBuf>,
        #[arg(long, help = "Allow plain HTTP to a host other than loopback")]
        insecure_http: bool,
        #[arg(long, help = "Set this server as the default server")]
        set_default: bool,
        #[arg(long, help = "Issuer URL for the shared oath CLI session cache")]
        issuer: Option<String>,
    },
    Use {
        name: String,
    },
    #[command(about = "Show the authenticated identity on the selected server")]
    Whoami,
    #[command(about = "Manage registered SSH keys for --ssh login")]
    SshKey {
        #[command(subcommand)]
        command: SshKeyCommand,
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
    #[command(about = "Run jobs or recipes of this checkout locally or remotely")]
    Exec {
        #[arg(help = "Job or recipe names to run (omit with --list)")]
        targets: Vec<String>,
        #[arg(long, help = "List all jobs and recipes declared in .cast.lua")]
        list: bool,
        #[arg(long, help = "Emit machine-readable JSON output")]
        json: bool,
        #[arg(
            long,
            help = "Execute remotely on the configured Cast server (or set CAST_REMOTE=1)"
        )]
        remote: bool,
        #[arg(
            long,
            conflicts_with = "remote",
            help = "Force local execution even if CAST_REMOTE=1"
        )]
        local: bool,
        #[arg(
            long,
            help = "Registered OWNER/NAME repo hint for read-only fallback cache seeding"
        )]
        repo: Option<String>,
        #[arg(
            long,
            help = "Target system override for remote execution (e.g. aarch64-linux)"
        )]
        system: Option<String>,
        #[arg(
            long,
            help = "Atomically extract produced artifacts into this directory (e.g. '.')"
        )]
        extract: Option<PathBuf>,
        #[arg(long, help = "Extract artifacts into DIR/<job>/<artifact>/")]
        out: Option<PathBuf>,
        #[arg(
            long,
            help = "Write Nix recipe output symlink/path for remote recipe builds"
        )]
        out_link: Option<PathBuf>,
        #[arg(long, help = "Bypass remote content-addressed Action Cache")]
        no_cache: bool,
        #[arg(long, help = "Watch workspace inputs and re-run on changes")]
        watch: bool,
        #[arg(long, default_value = "push")]
        event: String,
        #[arg(long)]
        tag: Option<String>,
        #[arg(long = "input", value_parser = client::cli::input_pair, help = "NAME=VALUE for cast.input; repeatable")]
        inputs: Vec<(String, String)>,
        #[arg(long = "secret", value_parser = client::cli::input_pair, help = "NAME=VALUE or NAME=@FILE; repeatable")]
        secrets: Vec<(String, String)>,
        #[arg(long, help = "Run only the requested target(s), skipping needs")]
        only: bool,
        #[arg(long, help = "Run without the bubblewrap sandbox (local mode only)")]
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
    #[command(about = "Generate shell completion scripts", alias = "completions")]
    GenCompletions {
        shell: clap_complete::Shell,
    },
}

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
    let args = Args::parse();
    if let Command::GenCompletions { shell } = args.command {
        let mut cmd = Args::command();
        clap_complete::generate(shell, &mut cmd, "cast", &mut std::io::stdout());
        return ExitCode::SUCCESS;
    }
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
                .unwrap_or_else(|| PathBuf::from("/etc/cast.toml"));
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
                .unwrap_or_else(|| PathBuf::from("/etc/cast.toml"));
            let result = tokio::select! {
                result = cast::server::admin::execute(config, command) => result,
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
                .unwrap_or_else(|| PathBuf::from("/etc/cast-forge/config.toml"));
            forge::run(config).await
        }
        Command::Step(_) => unreachable!(),
        command => {
            let client_cmd = match command {
                Command::Login {
                    name,
                    url,
                    token,
                    web,
                    ssh,
                    identity,
                    insecure_http,
                    set_default,
                    issuer,
                } => client::cli::Command::Login {
                    name,
                    url,
                    token,
                    web,
                    ssh,
                    identity,
                    insecure_http,
                    set_default,
                    issuer,
                },
                Command::Use { name } => client::cli::Command::Use { name },
                Command::Whoami => client::cli::Command::Whoami,
                Command::SshKey { command } => client::cli::Command::SshKey { command },
                Command::Repo { command } => client::cli::Command::Repo { command },
                Command::Run { command } => client::cli::Command::Run { command },
                Command::Job { command } => client::cli::Command::Job { command },
                Command::Artifact { command } => client::cli::Command::Artifact { command },
                Command::Log { id, follow, eval } => client::cli::Command::Log { id, follow, eval },
                Command::Builder { command } => client::cli::Command::Builder { command },
                Command::Exec {
                    targets,
                    list,
                    json,
                    remote,
                    local,
                    repo,
                    system,
                    extract,
                    out,
                    out_link,
                    no_cache,
                    watch,
                    event,
                    tag,
                    inputs,
                    secrets,
                    only,
                    no_sandbox,
                } => client::cli::Command::Exec {
                    targets,
                    list,
                    json,
                    remote,
                    local,
                    repo,
                    system,
                    extract,
                    out,
                    out_link,
                    no_cache,
                    watch,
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
                | Command::Step(_)
                | Command::GenCompletions { .. } => unreachable!(),
            };
            let client_config = args
                .config
                .or_else(|| std::env::var_os("CAST_CONFIG").map(PathBuf::from));
            let client_args = client::cli::Args {
                config: client_config,
                server: args.server,
                command: client_cmd,
            };
            client::run(client_args).await
        }
    }
}
