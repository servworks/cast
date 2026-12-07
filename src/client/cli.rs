use std::{path::PathBuf, time::Duration};

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about = "Build Nix flakes with muros")]
pub struct Args {
    #[arg(long, env = "MUROS_CONFIG", global = true)]
    pub config: Option<PathBuf>,
    #[arg(long, global = true)]
    pub server: Option<String>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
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
        #[arg(long = "input", value_parser = input_pair, help = "NAME=VALUE for muros.input; repeatable")]
        inputs: Vec<(String, String)>,
        #[arg(long = "secret", value_parser = input_pair, help = "NAME=VALUE or NAME=@FILE; repeatable")]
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

#[derive(Subcommand)]
pub enum RepoCommand {
    Add {
        url: url::Url,
        #[arg(long)]
        owner: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value = "main")]
        branch: String,
        #[arg(long, default_value = "60s", value_parser = humantime::parse_duration)]
        interval: Duration,
        #[arg(long)]
        credentials_ref: Option<String>,
    },
    List,
    Remove {
        repo: String,
    },
    Enable {
        repo: String,
    },
    Disable {
        repo: String,
    },
    #[command(about = "Start a run of the default branch, giving values for muros.input")]
    Run {
        repo: String,
        #[arg(long = "input", value_parser = input_pair, help = "NAME=VALUE; repeatable")]
        inputs: Vec<(String, String)>,
    },
    #[command(about = "Show the caches a repository may publish to, or replace them (admin)")]
    Caches {
        repo: String,
        caches: Vec<String>,
    },
    #[command(
        about = "Show repository build/publish rules as JSON, or replace them with --set (admin)"
    )]
    Settings {
        repo: String,
        #[arg(long, help = "JSON settings object, or - to read JSON from stdin")]
        set: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum RunCommand {
    List {
        repo: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(
            long,
            conflicts_with = "repo",
            help = "List all repositories, ignoring the checkout"
        )]
        all: bool,
    },
    Show {
        id: String,
    },
    Manifests {
        id: String,
    },
    Watch {
        id: String,
        #[arg(long, default_value = "1s", value_parser = poll_interval)]
        interval: Duration,
    },
    Restart {
        id: String,
    },
    Cancel {
        id: String,
    },
}

#[derive(Subcommand)]
pub enum JobCommand {
    #[command(about = "Requeue one job of a finished run, or an interrupted CI job")]
    Restart {
        id: String,
    },
    Attempts {
        id: String,
    },
    Observations {
        attempt: String,
        #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(i64).range(0..))]
        after: i64,
        #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(u64).range(1..=1000))]
        limit: u64,
    },
}

#[derive(Subcommand)]
pub enum ArtifactCommand {
    #[command(about = "List a job's artifacts")]
    List { job: String },
    #[command(about = "Download one artifact as a tar archive")]
    Get {
        job: String,
        name: String,
        #[arg(long, short, help = "Write to this file instead of stdout")]
        output: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub enum SecretCommand {
    Set {
        name: String,
        #[arg(
            long,
            help = "Scope the secret to OWNER/NAME instead of the whole server"
        )]
        repo: Option<String>,
        #[arg(
            long = "ref",
            help = "Branch or tag pattern allowed to use it; repeatable"
        )]
        refs: Vec<String>,
    },
    List {
        #[arg(long)]
        repo: Option<String>,
    },
    Rm {
        name: String,
        #[arg(long)]
        repo: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum BuilderCommand {
    #[command(about = "Mark a worker trusted (it may receive secrets) and set its labels")]
    Policy {
        name: String,
        #[arg(long)]
        trusted: bool,
        #[arg(long = "label")]
        labels: Vec<String>,
        #[arg(long, help = "CI jobs this worker runs at once")]
        slots: Option<i32>,
    },
    #[command(about = "Run a trivial job on a worker to verify the job sandbox")]
    ProbeJobs {
        name: String,
    },
    List,
    #[command(about = "Create or replace a builder; disabled unless --enabled is supplied")]
    Add {
        name: String,
        #[arg(long)]
        address: String,
        #[arg(long, default_value = "nix-ssh")]
        user: String,
        #[arg(long, default_value_t = 4)]
        jobs: u32,
        #[arg(long, default_value_t = 1)]
        speed: u32,
        #[arg(long, value_delimiter = ',')]
        systems: Vec<String>,
        #[arg(long, value_delimiter = ',')]
        features: Vec<String>,
        #[arg(
            long,
            default_value = "",
            help = "Independently verified SSH algorithm and base64 key"
        )]
        host_key: String,
        #[arg(long)]
        enabled: bool,
    },
    Check {
        name: String,
    },
    #[command(about = "Read worker profile and host resource inventory without executing a build")]
    Inspect {
        name: String,
    },
    #[command(about = "Run an explicitly authorized target-platform build on a registered worker")]
    Probe {
        name: String,
        #[arg(long)]
        system: String,
        #[arg(long, help = "Declare QEMU execution on this native Linux system")]
        emulated_on: Option<String>,
        #[arg(long)]
        no_wait: bool,
    },
    Capabilities {
        name: String,
    },
    CancelProbe {
        name: String,
        #[arg(long)]
        system: String,
    },
    #[command(about = "Fetch a candidate key without trusting or saving it")]
    Hostkey {
        name: String,
    },
    Remove {
        name: String,
    },
}

#[derive(Subcommand)]
pub enum SystemCommand {
    List,
    Set { system: String, builder: String },
}

fn poll_interval(value: &str) -> Result<Duration, String> {
    let duration = humantime::parse_duration(value).map_err(|error| error.to_string())?;
    if !(Duration::from_millis(100)..=Duration::from_secs(60)).contains(&duration) {
        return Err("poll interval must be between 100ms and 60s".into());
    }
    Ok(duration)
}

pub fn input_pair(value: &str) -> Result<(String, String), String> {
    value
        .split_once('=')
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .ok_or_else(|| "expected NAME=VALUE".into())
}
