use std::{path::PathBuf, time::Duration};

use clap::{Args, Parser, Subcommand};
use clap_complete::Shell;
use oath::cli::{AuthLoginArgs, AuthLogoutArgs, AuthProfileCommand, GlobalArgs};

use crate::{
    client::step::StepArgs,
    server::{admin::AdminCommand, serve::Mode},
};

#[derive(Parser)]
#[command(
    name = "cast",
    version,
    about = "Remote Nix build server, CI/CD engine, and Bank publisher CLI",
    propagate_version = true
)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Args)]
pub struct ServeArgs {
    #[arg(long, value_enum, default_value = "monolithic")]
    pub mode: Mode,

    #[command(subcommand)]
    pub command: Option<ServeCommand>,
}

#[derive(Subcommand)]
pub enum ServeCommand {
    /// Run the cast build controller daemon (default)
    Controller {
        #[arg(long, value_enum, default_value = "monolithic")]
        mode: Mode,
    },
    /// Connect Gitea and GitHub to cast through triggers and the event feed
    Forge,
    /// Run the CI step worker protocol over stdio or probe worker capabilities
    #[command(hide = true)]
    Step(StepArgs),
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
pub enum Command {
    /// Run cast controller, forge, or step daemons
    Serve(ServeArgs),
    /// Server-side administration utilities (local DB, keys, GC, secrets)
    Admin {
        #[command(subcommand)]
        command: AdminCommand,
    },
    /// Authentication, profiles, SSH keys, API tokens, and secret migration
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },
    /// Manage repositories, refs, flake inputs, outputs, triggers, and schedules
    Repo {
        #[command(subcommand)]
        command: RepoCommand,
    },
    /// Inspect and control runs, jobs, logs, artifacts, provenance, and ad-hoc exec
    Run {
        #[command(subcommand)]
        command: RunCommand,
    },
    /// Manage remote builders, probes, policies, and system mappings
    Builder {
        #[command(subcommand)]
        command: BuilderCommand,
    },
    /// Manage publication queue entries and claimed deployment pins
    #[command(alias = "pub", alias = "publication")]
    Publish {
        #[command(subcommand)]
        command: PublishCommand,
    },
    /// Manage secrets, daemon credentials, and outbound webhooks
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Inspect queues, event feed, analytics, GC, health, schema, and shell completions
    System {
        #[command(subcommand)]
        command: SystemCommand,
    },
    #[command(hide = true)]
    Exec(ExecArgs),
    #[command(hide = true)]
    Login(AuthLoginArgs),
    #[command(hide = true)]
    Logout(AuthLogoutArgs),
    #[command(hide = true)]
    Whoami,
    #[command(hide = true)]
    Forge,
    #[command(hide = true)]
    Step(StepArgs),
}

#[derive(Subcommand)]
pub enum AuthCommand {
    /// Sign in to a Cast server and save a profile
    Login(AuthLoginArgs),
    /// Remove stored credentials for a profile
    Logout(AuthLogoutArgs),
    /// Show the authenticated identity on the selected server
    Whoami,
    /// Show active profile, credential store, and reachability status
    Status,
    /// Manage configured server profiles
    Profile {
        #[command(subcommand)]
        command: AuthProfileCommand,
    },
    /// Manage registered SSH keys for --ssh login
    SshKey {
        #[command(subcommand)]
        command: SshKeyCommand,
    },
    /// Manage API tokens remotely via HTTP (admin)
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
    /// Migrate legacy plaintext tokens out of ~/.config into XDG state storage
    MigrateSecrets,
}

#[derive(Subcommand)]
pub enum SshKeyCommand {
    #[command(alias = "list")]
    Ls {
        #[arg(long, help = "Filter registered SSH keys by subject (admin)")]
        subject: Option<String>,
    },
    #[command(alias = "create", alias = "new")]
    Add {
        name: String,
        #[arg(help = "Path to OpenSSH public key file, or - to read from stdin")]
        pubkey: String,
        #[arg(
            long,
            help = "Grant server administrator privileges to tokens minted by this key"
        )]
        admin: bool,
        #[arg(
            long = "claims-json",
            alias = "permissions",
            help = "JSON CastAccess permissions object for this key"
        )]
        claims_json: Option<String>,
        #[arg(
            long = "repo",
            help = "Scope key to OWNER/NAME[:read,trigger,control,register,exec,admin]; repeatable"
        )]
        repos: Vec<String>,
        #[arg(long, help = "Grant ad-hoc remote exec permission")]
        allow_exec: bool,
        #[arg(long, value_parser = humantime::parse_duration, help = "Optional key lifetime (e.g. 24h, 30d)")]
        ttl: Option<Duration>,
    },
    #[command(alias = "revoke", alias = "delete", alias = "remove")]
    Rm { id: String },
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
pub enum TokenCommand {
    /// List registered API tokens
    #[command(alias = "list")]
    Ls,
    /// Show metadata for a registered API token
    #[command(alias = "get", alias = "info")]
    Show { jti: String },
    /// Mint and register a new API token
    #[command(alias = "add", alias = "new")]
    Create {
        #[arg(long)]
        sub: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, alias = "ttl", default_value = "30d", value_parser = humantime::parse_duration)]
        validity: Duration,
        #[arg(long)]
        read: Vec<String>,
        #[arg(long)]
        trigger: Vec<String>,
        #[arg(long)]
        control: Vec<String>,
        #[arg(long)]
        register: Vec<String>,
        #[arg(long)]
        exec: Vec<String>,
        #[arg(long)]
        allow_exec: bool,
        #[arg(long)]
        admin: Vec<String>,
        #[arg(long)]
        server_admin: bool,
        #[arg(long)]
        alg: Option<String>,
    },
    /// Rotate a token by minting a replacement and revoking the old JTI
    Rotate {
        jti: String,
        #[arg(long, alias = "ttl", value_parser = humantime::parse_duration)]
        validity: Option<Duration>,
        #[arg(long)]
        alg: Option<String>,
        #[arg(long)]
        admin: Option<bool>,
    },
    /// Revoke a token by its JTI
    #[command(alias = "rm", alias = "delete", alias = "remove")]
    Revoke { jti: String },
}

#[derive(Subcommand)]
pub enum RepoScheduleCommand {
    /// List repository or global cron schedules
    #[command(alias = "list")]
    Ls {
        repo: Option<String>,
        #[arg(
            long,
            conflicts_with = "repo",
            help = "List schedules across all visible repositories"
        )]
        all: bool,
    },
    /// Pause a repository cron schedule
    Pause { repo: String, name: String },
    /// Resume a paused repository cron schedule
    Resume { repo: String, name: String },
    /// Manually fire a repository cron schedule
    Fire { repo: String, name: String },
}

#[derive(Subcommand)]
pub enum RepoCommand {
    #[command(alias = "list")]
    Ls,
    #[command(
        about = "Show metadata for a registered repository",
        alias = "get",
        alias = "info"
    )]
    Show {
        repo: String,
    },
    #[command(alias = "create", alias = "new")]
    Add {
        #[arg(value_name = "URL")]
        repo_url: url::Url,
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
    #[command(
        about = "Partially update repository settings and per-repo overrides",
        alias = "update"
    )]
    Edit {
        repo: String,
        #[arg(long = "repo-url")]
        repo_url: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long, value_parser = humantime::parse_duration)]
        poll_interval: Option<Duration>,
        #[arg(long)]
        credentials: Option<String>,
        #[arg(long, conflicts_with = "credentials")]
        clear_credentials: bool,
        #[arg(long)]
        enabled: Option<bool>,
        #[arg(long)]
        private: Option<bool>,
        #[arg(long)]
        forge: Option<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        priority: Option<i32>,
        #[arg(long, value_parser = humantime::parse_duration)]
        build_timeout: Option<Duration>,
        #[arg(long, value_parser = humantime::parse_duration)]
        eval_timeout: Option<Duration>,
        #[arg(long)]
        max_concurrent: Option<i32>,
        #[arg(long, value_parser = humantime::parse_duration)]
        retention_age: Option<Duration>,
        #[arg(long)]
        retention_runs: Option<i32>,
    },
    #[command(alias = "remove", alias = "delete")]
    Rm {
        repo: String,
    },
    Enable {
        repo: String,
    },
    Disable {
        repo: String,
    },
    #[command(about = "List discovered branches and tags with latest build status")]
    Refs {
        repo: String,
        #[arg(long, help = "Filter by ref kind: branch or tag")]
        kind: Option<String>,
        #[arg(long = "query", help = "Filter refs by name or commit substring")]
        query: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        offset: Option<usize>,
    },
    #[command(about = "Inspect pinned flake.lock inputs for a repository")]
    FlakeInputs {
        repo: String,
        #[arg(long = "ref")]
        reference: Option<String>,
    },
    #[command(about = "List evaluated flake outputs for a repository")]
    Outputs {
        repo: String,
        #[arg(long = "ref")]
        reference: Option<String>,
        #[arg(long)]
        run_id: Option<String>,
        #[arg(long)]
        system: Option<String>,
    },
    #[command(about = "Show, replace, or clear the caches a repository may publish to")]
    Caches {
        repo: String,
        #[arg(long, help = "Clear the repository cache allowlist")]
        clear: bool,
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
    #[command(
        about = "Trigger a build with optional ref, commit, attributes, inputs, and priority"
    )]
    Trigger {
        repo: String,
        #[arg(long = "ref")]
        reference: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        tag: Option<String>,
        #[arg(long)]
        commit: Option<String>,
        #[arg(long = "attr", help = "Attribute subset to build; repeatable")]
        attrs: Vec<String>,
        #[arg(long = "input", value_parser = input_pair, help = "NAME=VALUE; repeatable")]
        inputs: Vec<(String, String)>,
        #[arg(long)]
        priority: Option<i32>,
        #[arg(long, help = "Force a new run even if commit was already built")]
        force: bool,
    },
    #[command(
        about = "Start a run of the default branch, giving values for cast.input",
        alias = "run"
    )]
    Dispatch {
        repo: String,
        #[arg(long = "input", value_parser = input_pair, help = "NAME=VALUE; repeatable")]
        inputs: Vec<(String, String)>,
    },
    #[command(
        about = "List or control repository cron schedules",
        alias = "schedules"
    )]
    Schedule {
        #[command(subcommand)]
        command: RepoScheduleCommand,
    },
}

#[derive(Args)]
pub struct ExecArgs {
    #[arg(help = "Job or recipe names from .cast.lua (omit with --list or -- <CMD...>)")]
    pub targets: Vec<String>,
    #[arg(long, help = "List all jobs and recipes declared in .cast.lua")]
    pub list: bool,
    #[arg(
        long,
        help = "Execute remotely on the configured Cast server (or set CAST_REMOTE=1)"
    )]
    pub remote: bool,
    #[arg(
        long,
        conflicts_with = "remote",
        help = "Force local execution even if CAST_REMOTE=1"
    )]
    pub local: bool,
    #[arg(
        long,
        help = "Registered OWNER/NAME repo hint for read-only fallback cache seeding"
    )]
    pub repo: Option<String>,
    #[arg(
        long,
        help = "Target system override for remote execution (e.g. aarch64-linux)"
    )]
    pub system: Option<String>,
    #[arg(
        long,
        conflicts_with = "local",
        help = "Pin remote execution to a specific enrolled builder (implies --remote)"
    )]
    pub builder: Option<String>,
    #[arg(
        long = "label",
        value_delimiter = ',',
        help = "Require workers with matching policy label(s); repeatable or comma-separated"
    )]
    pub labels: Vec<String>,
    #[arg(
        long,
        conflicts_with = "packages",
        help = "Flake devShell attribute for inline commands (e.g. .#ci)"
    )]
    pub shell: Option<String>,
    #[arg(
        short = 'p',
        long = "packages",
        value_delimiter = ',',
        conflicts_with = "shell",
        help = "Nixpkgs packages or flake refs for inline commands (e.g. -p cargo,rustc)"
    )]
    pub packages: Vec<String>,
    #[arg(
        long = "cache",
        value_delimiter = ',',
        help = "Persistent workspace cache paths for inline commands (e.g. --cache target,~/.cargo/registry)"
    )]
    pub cache: Vec<String>,
    #[arg(long, help = "Cache key override for --cache paths")]
    pub cache_key: Option<String>,
    #[arg(
        long = "artifact",
        help = "Artifact glob pattern to collect from inline commands; repeatable"
    )]
    pub artifacts: Vec<String>,
    #[arg(
        long,
        conflicts_with = "command",
        help = "Raw bash script to run inline without .cast.lua"
    )]
    pub sh: Option<String>,
    #[arg(long, help = "Disable network access inside inline commands")]
    pub no_network: bool,
    #[arg(
        long,
        value_parser = humantime::parse_duration,
        help = "Timeout for inline commands (e.g. 30m, 2h)"
    )]
    pub timeout: Option<Duration>,
    #[arg(long, help = "Memory limit for inline commands (e.g. 4G)")]
    pub memory: Option<String>,
    #[arg(long, help = "CPU quota for inline commands (e.g. 4)")]
    pub cpus: Option<u32>,
    #[arg(
        long,
        help = "Atomically extract produced artifacts into this directory (e.g. '.')"
    )]
    pub extract: Option<PathBuf>,
    #[arg(long, help = "Extract artifacts into DIR/<job>/<artifact>/")]
    pub out: Option<PathBuf>,
    #[arg(
        long,
        help = "Write Nix recipe output symlink/path for remote recipe builds"
    )]
    pub out_link: Option<PathBuf>,
    #[arg(long, help = "Bypass remote content-addressed Action Cache")]
    pub no_cache: bool,
    #[arg(long, help = "Watch workspace inputs and re-run on changes")]
    pub watch: bool,
    #[arg(long, default_value = "push")]
    pub event: String,
    #[arg(long)]
    pub tag: Option<String>,
    #[arg(long = "input", value_parser = input_pair, help = "NAME=VALUE for cast.input; repeatable")]
    pub inputs: Vec<(String, String)>,
    #[arg(long = "secret", value_parser = input_pair, help = "NAME=VALUE or NAME=@FILE; repeatable")]
    pub secrets: Vec<(String, String)>,
    #[arg(long, help = "Run only the requested target(s), skipping needs")]
    pub only: bool,
    #[arg(long, help = "Run without the bubblewrap sandbox (local mode only)")]
    pub no_sandbox: bool,
    #[arg(
        last = true,
        help = "Inline command and arguments to run without .cast.lua (after --)"
    )]
    pub command: Vec<String>,
}

#[derive(Subcommand)]
pub enum RunProvenanceCommand {
    /// Show signed SLSA provenance attestations for a run
    #[command(alias = "ls", alias = "list", alias = "get")]
    Show { id: String },
    /// Cryptographically verify an ML-DSA-65 DSSE provenance attestation
    Verify {
        #[arg(long = "job", help = "Job ID whose latest provenance to verify")]
        job_id: Option<String>,
        #[arg(long = "provenance", help = "Provenance record ID to verify")]
        provenance_id: Option<String>,
        #[arg(long, help = "DSSE envelope JSON, @path/to/file.json, or - for stdin")]
        envelope: Option<String>,
        #[arg(long, help = "Optional ML-DSA-65 public key (base64 or @file)")]
        pubkey: Option<String>,
    },
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
pub enum RunCommand {
    #[command(alias = "list")]
    Ls {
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
    #[command(alias = "get", alias = "info")]
    Show {
        id: String,
    },
    Watch {
        id: String,
        #[arg(long, default_value = "1s", value_parser = poll_interval)]
        interval: Duration,
    },
    Restart {
        id: String,
        #[arg(
            long,
            help = "Rerun only failed/cancelled jobs while reusing passed outputs"
        )]
        failed_only: bool,
        #[arg(long, help = "Override priority for the restarted run")]
        priority: Option<i32>,
    },
    Cancel {
        id: String,
    },
    #[command(about = "Cancel all active runs globally or for a repository")]
    CancelAll {
        #[arg(long)]
        repo: Option<String>,
    },
    #[command(
        about = "Delete a finished or cancelled run and clean up its logs/artifacts",
        alias = "delete",
        alias = "remove"
    )]
    Rm {
        id: String,
    },
    #[command(about = "Update the queue priority of an active run")]
    Priority {
        id: String,
        priority: i32,
    },
    #[command(
        about = "Compare attributes, status transitions, durations, and flake inputs of two runs"
    )]
    Compare {
        from: String,
        to: String,
    },
    Manifests {
        id: String,
    },
    #[command(about = "Inspect parsed flake.lock inputs and diff for a run")]
    FlakeInputs {
        id: String,
    },
    #[command(about = "Inspect or verify signed SLSA provenance attestations")]
    Provenance {
        #[command(subcommand)]
        command: RunProvenanceCommand,
    },
    #[command(about = "Run jobs or recipes from .cast.lua locally or remotely on a Cast server")]
    Exec(ExecArgs),
    #[command(about = "Inspect and control individual jobs, logs, and artifacts")]
    Job {
        #[command(subcommand)]
        command: JobCommand,
    },
}

#[derive(Subcommand)]
pub enum JobCommand {
    #[command(
        about = "Show full metadata, attempts, artifacts, publications, and provenance for a job",
        alias = "get",
        alias = "info"
    )]
    Show {
        id: String,
    },
    #[command(about = "Requeue one job of a finished run, or an interrupted CI job")]
    Restart {
        id: String,
    },
    #[command(about = "Cancel a queued or running job")]
    Cancel {
        id: String,
    },
    #[command(about = "Download a Nix job output as a tar or NAR stream")]
    Nar {
        id: String,
        #[arg(
            long = "archive-format",
            default_value = "tar",
            help = "Stream format: tar or nar"
        )]
        archive_format: String,
        #[arg(long, short, help = "Write to this file instead of stdout")]
        output: Option<PathBuf>,
        #[arg(long, help = "Output name to stream (default: out)")]
        output_name: Option<String>,
    },
    #[command(about = "List signed SLSA provenance attestations for a job")]
    Provenance {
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
    #[command(about = "Fetch or stream job or evaluation logs")]
    Log {
        id: String,
        #[arg(long)]
        follow: bool,
        #[arg(long, help = "Read an evaluation log by run ID instead of a job log")]
        eval: bool,
        #[arg(long, help = "Return only the last N lines")]
        tail: Option<usize>,
        #[arg(long, help = "Return only the first N lines")]
        head: Option<usize>,
        #[arg(long, help = "Search lines matching this substring")]
        grep: Option<String>,
        #[arg(long, help = "Prefix each line with its UTC timestamp when available")]
        timestamps: bool,
        #[arg(long, help = "Download the log directly to this file path")]
        download: Option<PathBuf>,
    },
    #[command(about = "List or download a CI job's artifacts")]
    Artifact {
        #[command(subcommand)]
        command: ArtifactCommand,
    },
}

#[derive(Subcommand)]
pub enum ArtifactCommand {
    #[command(about = "List a job's artifacts", alias = "list")]
    Ls { job: String },
    #[command(about = "Download one artifact as a tar archive")]
    Get {
        job: String,
        name: String,
        #[arg(long, short, help = "Write to this file instead of stdout")]
        output: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub enum BuilderProbeCommand {
    /// Run an explicitly authorized target-platform build on a registered worker
    Run {
        name: String,
        #[arg(long)]
        system: String,
        #[arg(long, help = "Declare QEMU execution on this native Linux system")]
        emulated_on: Option<String>,
        #[arg(long)]
        no_wait: bool,
    },
    /// Run a trivial job on a worker to verify the job sandbox
    Jobs { name: String },
    /// Cancel a pending capability probe
    Cancel {
        name: String,
        #[arg(long)]
        system: String,
    },
}

#[derive(Subcommand)]
pub enum BuilderSystemCommand {
    #[command(alias = "list")]
    Ls,
    #[command(about = "Set the builders of a system in order: first choice, then fallbacks")]
    Set {
        system: String,
        #[arg(required = true, help = "First choice, then fallbacks in order")]
        builders: Vec<String>,
        #[arg(
            long,
            value_name = "BUILDER",
            value_delimiter = ',',
            help = "Fallbacks that also take work while the builders before them are full"
        )]
        overflow: Vec<String>,
    },
    #[command(
        about = "Unassign a system, or remove one of its builders",
        alias = "remove",
        alias = "delete"
    )]
    Rm {
        system: String,
        #[arg(help = "Remove only this builder and keep the others")]
        builder: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum BuilderCommand {
    #[command(alias = "list")]
    Ls,
    #[command(
        about = "Show details for a single builder",
        alias = "get",
        alias = "info"
    )]
    Show {
        name: String,
        #[arg(long, help = "Comma-separated extra fields: capabilities,policy")]
        include: Option<String>,
    },
    #[command(
        about = "Create or replace a builder; disabled unless --enabled is supplied",
        alias = "create",
        alias = "new"
    )]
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
    #[command(
        about = "Partially update a builder while preserving health check state",
        alias = "update"
    )]
    Edit {
        name: String,
        #[arg(long)]
        address: Option<String>,
        #[arg(long)]
        user: Option<String>,
        #[arg(long)]
        jobs: Option<u32>,
        #[arg(long)]
        speed: Option<u32>,
        #[arg(long, value_delimiter = ',')]
        systems: Option<Vec<String>>,
        #[arg(long, value_delimiter = ',')]
        features: Option<Vec<String>>,
        #[arg(long)]
        host_key: Option<String>,
        #[arg(long)]
        enabled: Option<bool>,
        #[arg(long)]
        draining: Option<bool>,
    },
    #[command(alias = "remove", alias = "delete")]
    Rm {
        name: String,
    },
    #[command(about = "Drain a builder so no new jobs are scheduled on it")]
    Drain {
        name: String,
    },
    #[command(about = "Return a draining builder to active scheduling")]
    Undrain {
        name: String,
    },
    Check {
        name: String,
    },
    #[command(about = "Read worker profile and host resource inventory without executing a build")]
    Inspect {
        name: String,
    },
    #[command(about = "Run or cancel worker capability and job sandbox probes")]
    Probe {
        #[command(subcommand)]
        command: BuilderProbeCommand,
    },
    Capabilities {
        name: String,
    },
    #[command(about = "Fetch a candidate key without trusting or saving it")]
    Hostkey {
        name: String,
    },
    #[command(about = "Inspect or update a worker's trust policy, labels, and CI job slots")]
    Policy {
        name: String,
        #[arg(
            long,
            num_args = 0..=1,
            default_missing_value = "true",
            help = "Mark the worker trusted (optional true/false); omit all flags to inspect current policy"
        )]
        trusted: Option<bool>,
        #[arg(long = "label")]
        labels: Vec<String>,
        #[arg(long, help = "CI jobs this worker runs at once")]
        slots: Option<i32>,
    },
    #[command(about = "Manage Nix system-to-builder routing mappings")]
    System {
        #[command(subcommand)]
        command: BuilderSystemCommand,
    },
}

#[derive(Subcommand)]
pub enum PublishCommand {
    /// Inspect and control publication queue entries
    Queue {
        #[command(subcommand)]
        command: PublishQueueCommand,
    },
    /// Inspect, release, or transfer claimed deployment pins
    Pin {
        #[command(subcommand)]
        command: PinCommand,
    },
}

#[derive(Subcommand)]
pub enum PublishQueueCommand {
    #[command(about = "List publication queue entries", alias = "list")]
    Ls {
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        run_id: Option<String>,
        #[arg(long)]
        endpoint: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        offset: Option<usize>,
    },
    #[command(about = "Retry a single failed publication")]
    Retry { id: String },
    #[command(about = "Retry all failed publications")]
    RetryFailed {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        run_id: Option<String>,
    },
    #[command(about = "Cancel a pending or failed publication")]
    Cancel { id: String },
    #[command(about = "Cancel all failed publications")]
    CancelFailed {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        run_id: Option<String>,
    },
    #[command(about = "Override pin ownership conflict and retry a publication (admin)")]
    Override { id: String },
    #[command(
        about = "Delete/cancel a publication queue entry",
        alias = "delete",
        alias = "remove"
    )]
    Rm { id: String },
}

#[derive(Subcommand)]
pub enum PinCommand {
    #[command(about = "List claimed deployment pins", alias = "list")]
    Ls,
    #[command(about = "Release pin ownership by pin key or pin name")]
    Release { target: String },
    #[command(about = "Transfer pin ownership by key or name to another repository")]
    Transfer { target: String, repo: String },
}

#[derive(Subcommand)]
pub enum ConfigCommand {
    /// Manage encrypted job secrets
    Secret {
        #[command(subcommand)]
        command: SecretCommand,
    },
    /// Manage encrypted daemon credentials (admin)
    #[command(alias = "credential", alias = "credentials")]
    Cred {
        #[command(subcommand)]
        command: CredCommand,
    },
    /// Manage outbound webhooks and delivery logs
    Webhook {
        #[command(subcommand)]
        command: WebhookCommand,
    },
}

#[derive(Subcommand)]
pub enum SecretCommand {
    #[command(alias = "list")]
    Ls {
        #[arg(long)]
        repo: Option<String>,
    },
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
        #[arg(long, alias = "env", help = "Optional deployment environment scope")]
        environment: Option<String>,
        #[arg(long, help = "Optional secret description")]
        description: Option<String>,
    },
    #[command(
        about = "Update secret metadata without re-sending its value",
        alias = "update"
    )]
    Edit {
        name: String,
        #[arg(long)]
        repo: Option<String>,
        #[arg(long = "ref", help = "Replace allowed ref patterns; repeatable")]
        refs: Option<Vec<String>>,
        #[arg(long, alias = "env")]
        environment: Option<String>,
        #[arg(long, conflicts_with = "environment")]
        clear_environment: bool,
        #[arg(long)]
        description: Option<String>,
        #[arg(long, conflicts_with = "description")]
        clear_description: bool,
    },
    #[command(alias = "remove", alias = "delete")]
    Rm {
        name: String,
        #[arg(long)]
        repo: Option<String>,
    },
    #[command(about = "Re-encrypt all stored secrets with the current primary key (admin)")]
    RotateKey,
}

#[derive(Subcommand)]
pub enum CredCommand {
    #[command(about = "List configured daemon credentials", alias = "list")]
    Ls,
    #[command(
        about = "Show metadata for a daemon credential",
        alias = "get",
        alias = "info"
    )]
    Show { name: String },
    #[command(about = "Store an encrypted daemon credential (reads stdin if --value omitted)")]
    Set {
        name: String,
        #[arg(long, help = "Credential value (omit or pass - to read from stdin)")]
        value: Option<String>,
    },
    #[command(
        about = "Delete a stored daemon credential",
        alias = "remove",
        alias = "delete"
    )]
    Rm { name: String },
}

#[derive(Subcommand)]
pub enum WebhookCommand {
    #[command(about = "List global or repository outbound webhooks", alias = "list")]
    Ls {
        #[arg(long)]
        repo: Option<String>,
    },
    #[command(
        about = "Show details of an outbound webhook",
        alias = "get",
        alias = "info"
    )]
    Show { id: String },
    #[command(about = "Create an outbound webhook", alias = "create", alias = "new")]
    Add {
        #[arg(value_name = "URL")]
        webhook_url: String,
        #[arg(long)]
        repo: Option<String>,
        #[arg(
            long = "payload-format",
            default_value = "generic",
            help = "Payload format: generic, slack, matrix, discord"
        )]
        payload_format: String,
        #[arg(long = "event", required = true, num_args = 1.., help = "Subscribed event name; repeatable")]
        events: Vec<String>,
        #[arg(long, help = "HMAC-SHA256 signing secret")]
        secret: Option<String>,
        #[arg(long, help = "Create the webhook disabled")]
        disabled: bool,
    },
    #[command(about = "Partially update an outbound webhook", alias = "update")]
    Edit {
        id: String,
        #[arg(long = "webhook-url")]
        webhook_url: Option<String>,
        #[arg(long = "payload-format")]
        payload_format: Option<String>,
        #[arg(long = "event")]
        events: Vec<String>,
        #[arg(long)]
        secret: Option<String>,
        #[arg(long, conflicts_with = "secret")]
        clear_secret: bool,
        #[arg(long)]
        enabled: Option<bool>,
    },
    #[command(
        about = "Delete an outbound webhook",
        alias = "remove",
        alias = "delete"
    )]
    Rm { id: String },
    #[command(about = "List deliveries recorded for a webhook")]
    Deliveries {
        id: String,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        offset: Option<usize>,
    },
    #[command(about = "Replay a previously recorded webhook delivery")]
    Replay { id: String, delivery_id: String },
    #[command(about = "Send a synchronous test delivery to a webhook")]
    Test { id: String },
}

#[derive(Subcommand)]
pub enum SystemCommand {
    #[command(about = "Inspect live eval, build, and publish queues plus builder capacity")]
    Queue,
    #[command(about = "Poll the CI event feed")]
    Feed {
        #[arg(long, help = "Return events strictly after this sequence number")]
        after: Option<i64>,
        #[arg(long, help = "Maximum number of events to return")]
        limit: Option<u64>,
        #[arg(long, help = "Long-poll duration such as 10s")]
        wait: Option<String>,
    },
    #[command(about = "Show build analytics, cache hit rates, and flaky job reports")]
    Analytics {
        #[arg(help = "Optional OWNER/NAME repository scope; omits for global overview")]
        repo: Option<String>,
        #[arg(
            long,
            default_value_t = 30,
            help = "Analytics lookback window in days (1-365)"
        )]
        days: u64,
    },
    #[command(about = "Trigger or preview retention garbage collection via HTTP (admin)")]
    Gc {
        #[arg(long, help = "Preview counts without deleting anything")]
        dry_run: bool,
    },
    #[command(about = "Check Cast server health")]
    Health,
    #[command(about = "Fetch the OpenAPI 3.1 JSON schema from the server")]
    Schema,
    #[command(about = "Generate shell completion scripts")]
    Completions { shell: Shell },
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_contract_debug_assert_and_nine_visible_slots() {
        let cmd = Cli::command();
        cmd.clone().debug_assert();
        let visible: Vec<&str> = cmd
            .get_subcommands()
            .filter(|sc| !sc.is_hide_set() && sc.get_name() != "help")
            .map(|sc| sc.get_name())
            .collect();
        assert_eq!(
            visible,
            vec![
                "serve", "admin", "auth", "repo", "run", "builder", "publish", "config", "system"
            ]
        );
        assert!(visible.len() <= 9);
    }

    #[test]
    fn serve_and_compat_entrypoints_parse() {
        // Default `cast serve` (controller mode)
        let cli = Cli::try_parse_from([
            "cast",
            "serve",
            "-f",
            "/etc/cast.toml",
            "--mode",
            "monolithic",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Serve(ServeArgs { command: None, .. })
        ));

        // `cast serve controller`, `cast serve forge`, `cast serve step`
        let cli =
            Cli::try_parse_from(["cast", "serve", "controller", "--mode", "check-config"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Serve(ServeArgs {
                command: Some(ServeCommand::Controller { .. }),
                ..
            })
        ));
        let cli = Cli::try_parse_from(["cast", "serve", "forge"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Serve(ServeArgs {
                command: Some(ServeCommand::Forge),
                ..
            })
        ));
        let cli = Cli::try_parse_from(["cast", "serve", "step", "--probe"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Serve(ServeArgs {
                command: Some(ServeCommand::Step(_)),
                ..
            })
        ));

        // Hidden root compat commands
        assert!(
            Cli::try_parse_from(["cast", "forge", "--config", "/etc/cast-forge/config.toml"])
                .is_ok()
        );
        assert!(Cli::try_parse_from(["cast", "step", "--stdio", "--workspace", "/tmp/ws"]).is_ok());
        assert!(Cli::try_parse_from(["cast", "step", "--probe"]).is_ok());
        assert!(Cli::try_parse_from(["cast", "admin", "make-token", "--sub", "ci"]).is_ok());
        assert!(Cli::try_parse_from(["cast", "login", "local", "http://127.0.0.1:8090"]).is_ok());
        assert!(Cli::try_parse_from(["cast", "logout"]).is_ok());
        assert!(Cli::try_parse_from(["cast", "whoami"]).is_ok());
        assert!(
            Cli::try_parse_from(["cast", "exec", "--builder", "tron", "--", "cargo", "build"])
                .is_ok()
        );
        assert!(Cli::try_parse_from(["cast", "system", "completions", "bash"]).is_ok());
    }
}
