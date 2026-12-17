use std::{path::PathBuf, time::Duration};

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about = "Build Nix flakes with cast")]
pub struct Args {
    #[arg(long, env = "CAST_CONFIG", global = true)]
    pub config: Option<PathBuf>,
    #[arg(long, global = true)]
    pub server: Option<String>,
    #[arg(long, global = true, help = "Emit machine-readable JSON output")]
    pub json: bool,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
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
    Builder {
        #[command(subcommand)]
        command: BuilderCommand,
    },
    #[command(about = "Run jobs or recipes from .cast.lua locally or remotely on a Cast server")]
    Exec {
        #[arg(help = "Job or recipe names to execute (omit with --list)")]
        targets: Vec<String>,
        #[arg(long, help = "List all jobs and recipes declared in .cast.lua")]
        list: bool,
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
        #[arg(long = "input", value_parser = input_pair, help = "NAME=VALUE for cast.input; repeatable")]
        inputs: Vec<(String, String)>,
        #[arg(long = "secret", value_parser = input_pair, help = "NAME=VALUE or NAME=@FILE; repeatable")]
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
    #[command(
        about = "Inspect and retry publication queue entries",
        alias = "publication"
    )]
    Pub {
        #[command(subcommand)]
        command: PubCommand,
    },
    #[command(about = "Inspect, release, or transfer claimed deployment pins")]
    Pin {
        #[command(subcommand)]
        command: PinCommand,
    },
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
    #[command(about = "Manage API tokens remotely via HTTP (admin)")]
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
    #[command(about = "Manage outbound webhooks and delivery logs")]
    Webhook {
        #[command(subcommand)]
        command: WebhookCommand,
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
    #[command(about = "Inspect Cast HTTP API metadata")]
    Api {
        #[command(subcommand)]
        command: ApiCommand,
    },
    Health,
}

#[derive(Subcommand)]
pub enum ApiCommand {
    #[command(about = "Fetch the OpenAPI 3.1 JSON schema from the server")]
    Schema,
}

#[derive(Subcommand)]
pub enum SshKeyCommand {
    Add {
        name: String,
        #[arg(help = "Path to OpenSSH public key file, or - to read from stdin")]
        pubkey: String,
        #[arg(
            long,
            help = "Grant server administrator privileges to tokens minted by this key"
        )]
        admin: bool,
        #[arg(long, help = "JSON CastAccess permissions object for this key")]
        permissions: Option<String>,
    },
    List {
        #[arg(long, help = "Filter registered SSH keys by subject (admin)")]
        subject: Option<String>,
    },
    Revoke {
        id: String,
    },
}

#[derive(Subcommand)]
pub enum RepoScheduleAction {
    #[command(about = "Pause a repository cron schedule")]
    Pause { name: String },
    #[command(about = "Resume a paused repository cron schedule")]
    Resume { name: String },
    #[command(about = "Manually fire a repository cron schedule")]
    Fire { name: String },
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
    #[command(about = "Show metadata for a registered repository")]
    Show {
        repo: String,
    },
    #[command(about = "Partially update repository settings and per-repo overrides")]
    Edit {
        repo: String,
        #[arg(long)]
        url: Option<String>,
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
    #[command(about = "List discovered branches and tags with latest build status")]
    Refs {
        repo: String,
        #[arg(long, help = "Filter by ref kind: branch or tag")]
        kind: Option<String>,
        #[arg(long, help = "Filter refs by name or commit substring")]
        q: Option<String>,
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
    #[command(about = "List or control repository cron schedules")]
    Schedules {
        repo: String,
        #[command(subcommand)]
        action: Option<RepoScheduleAction>,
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
    Remove {
        repo: String,
    },
    Enable {
        repo: String,
    },
    Disable {
        repo: String,
    },
    #[command(about = "Start a run of the default branch, giving values for cast.input")]
    Run {
        repo: String,
        #[arg(long = "input", value_parser = input_pair, help = "NAME=VALUE; repeatable")]
        inputs: Vec<(String, String)>,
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
    #[command(
        about = "Compare attributes, status transitions, durations, and flake inputs of two runs"
    )]
    Compare {
        from: String,
        to: String,
    },
    #[command(about = "Update the queue priority of an active run")]
    Priority {
        id: String,
        priority: i32,
    },
    #[command(about = "Cancel all active runs globally or for a repository")]
    CancelAll {
        #[arg(long)]
        repo: Option<String>,
    },
    #[command(about = "Delete a finished or cancelled run and clean up its logs/artifacts")]
    Delete {
        id: String,
    },
    #[command(about = "List signed SLSA provenance attestations for a run")]
    Provenance {
        id: String,
    },
}

#[derive(Subcommand)]
pub enum JobCommand {
    #[command(
        about = "Show full metadata, attempts, artifacts, publications, and provenance for a job"
    )]
    Show {
        id: String,
    },
    #[command(about = "Cancel a queued or running job")]
    Cancel {
        id: String,
    },
    #[command(about = "Download a Nix job output as a tar or NAR stream")]
    Nar {
        id: String,
        #[arg(long, default_value = "tar", help = "Stream format: tar or nar")]
        format: String,
        #[arg(long, short, help = "Write to this file instead of stdout")]
        output: Option<PathBuf>,
        #[arg(long, help = "Output name to stream (default: out)")]
        output_name: Option<String>,
    },
    #[command(about = "List signed SLSA provenance attestations for a job")]
    Provenance {
        id: String,
    },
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
    #[command(about = "Run a trivial job on a worker to verify the job sandbox")]
    ProbeJobs {
        name: String,
    },
    List,
    #[command(about = "Show details for a single builder")]
    Show {
        name: String,
        #[arg(long, help = "Comma-separated extra fields: capabilities,policy")]
        include: Option<String>,
    },
    #[command(about = "Partially update a builder while preserving health check state")]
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
    #[command(about = "Drain a builder so no new jobs are scheduled on it")]
    Drain {
        name: String,
    },
    #[command(about = "Return a draining builder to active scheduling")]
    Undrain {
        name: String,
    },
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
    Set {
        system: String,
        builder: String,
    },
    #[command(about = "Unassign a system mapping", alias = "remove")]
    Rm {
        system: String,
    },
}

#[derive(Subcommand)]
pub enum PubCommand {
    #[command(about = "List publication queue entries")]
    List {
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
}

#[derive(Subcommand)]
pub enum PinCommand {
    #[command(about = "List claimed deployment pins")]
    List,
    #[command(about = "Release pin ownership by pin key or pin name")]
    Release { target: String },
    #[command(about = "Transfer pin ownership by key or name to another repository")]
    Transfer { target: String, repo: String },
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
pub enum TokenCommand {
    #[command(about = "List registered tokens")]
    List,
    #[command(about = "Mint and register a new API token")]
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
    #[command(about = "Revoke a token by its JTI")]
    Revoke { jti: String },
}

#[derive(Subcommand)]
pub enum WebhookCommand {
    #[command(about = "List global or repository outbound webhooks")]
    List {
        #[arg(long)]
        repo: Option<String>,
    },
    #[command(about = "Create an outbound webhook")]
    Add {
        url: String,
        #[arg(long)]
        repo: Option<String>,
        #[arg(
            long,
            default_value = "generic",
            help = "Payload format: generic, slack, matrix, discord"
        )]
        format: String,
        #[arg(long = "event", required = true, num_args = 1.., help = "Subscribed event name; repeatable")]
        events: Vec<String>,
        #[arg(long, help = "HMAC-SHA256 signing secret")]
        secret: Option<String>,
        #[arg(long, help = "Create the webhook disabled")]
        disabled: bool,
    },
    #[command(about = "Partially update an outbound webhook")]
    Edit {
        id: String,
        #[arg(long)]
        url: Option<String>,
        #[arg(long)]
        format: Option<String>,
        #[arg(long = "event")]
        events: Vec<String>,
        #[arg(long)]
        secret: Option<String>,
        #[arg(long, conflicts_with = "secret")]
        clear_secret: bool,
        #[arg(long)]
        enabled: Option<bool>,
    },
    #[command(about = "Delete an outbound webhook", alias = "remove")]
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
