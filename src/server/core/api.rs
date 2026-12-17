use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CacheStatus {
    Cached,
    Local,
    NotBuilt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Evaluating,
    Building,
    Succeeded,
    Failed,
    Cancelled,
}

impl RunStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddRepo {
    pub url: String,
    pub owner: String,
    pub name: String,
    #[serde(default = "default_branch")]
    pub default_branch: String,
    #[serde(default = "default_interval")]
    pub poll_interval: u64,
    pub credentials_ref: Option<String>,
    #[serde(default)]
    pub private: bool,
    #[serde(default)]
    pub forge: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub default_priority: Option<i32>,
    #[serde(default)]
    pub build_timeout_secs: Option<i64>,
    #[serde(default)]
    pub eval_timeout_secs: Option<i64>,
    #[serde(default)]
    pub max_concurrent_jobs: Option<i32>,
    #[serde(default)]
    pub retention_run_age_secs: Option<i64>,
    #[serde(default)]
    pub retention_runs_per_repo: Option<i32>,
}

/// Validates a repository remote URL according to Cast's scheme and credential rules.
pub fn validate_repo_url(raw: &str) -> anyhow::Result<()> {
    let url = crate::server::core::git::remote_url(raw)?;
    anyhow::ensure!(
        matches!(url.scheme(), "https" | "http" | "ssh" | "git" | "file"),
        "unsupported git URL scheme"
    );
    anyhow::ensure!(
        url.password().is_none(),
        "use a credentials reference instead of a URL password"
    );
    anyhow::ensure!(
        url.scheme() == "ssh" || url.username().is_empty(),
        "HTTP and git URL credentials must use a credentials reference"
    );
    Ok(())
}

/// Validates a repository default branch name.
pub fn validate_default_branch(branch: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !branch.is_empty()
            && branch.len() <= 512
            && !branch.starts_with('-')
            && !branch.chars().any(char::is_control),
        "invalid default branch"
    );
    Ok(())
}

/// Validates a repository polling interval in seconds.
pub fn validate_poll_interval(secs: u64) -> anyhow::Result<()> {
    anyhow::ensure!(
        secs > 0 && secs <= 365 * 24 * 3600,
        "invalid polling interval"
    );
    Ok(())
}

/// Validates optional repository metadata and override fields.
#[allow(clippy::too_many_arguments)]
pub fn validate_repo_overrides(
    forge: Option<&str>,
    description: Option<&str>,
    default_priority: Option<i32>,
    build_timeout_secs: Option<i64>,
    eval_timeout_secs: Option<i64>,
    max_concurrent_jobs: Option<i32>,
    retention_run_age_secs: Option<i64>,
    retention_runs_per_repo: Option<i32>,
) -> anyhow::Result<()> {
    if let Some(forge) = forge {
        anyhow::ensure!(
            !forge.is_empty() && forge.len() <= 64 && !forge.chars().any(char::is_control),
            "invalid forge metadata"
        );
    }
    if let Some(description) = description {
        anyhow::ensure!(
            description.len() <= 4096
                && !description
                    .chars()
                    .any(|c| c.is_control() && c != '\n' && c != '\t'),
            "invalid repository description"
        );
    }
    if let Some(priority) = default_priority {
        anyhow::ensure!(
            (-100..=100).contains(&priority),
            "default_priority must be between -100 and 100"
        );
    }
    if let Some(secs) = build_timeout_secs {
        anyhow::ensure!(
            (1..=7 * 86400).contains(&secs),
            "build_timeout_secs must be between 1 and 604800"
        );
    }
    if let Some(secs) = eval_timeout_secs {
        anyhow::ensure!(
            (1..=86400).contains(&secs),
            "eval_timeout_secs must be between 1 and 86400"
        );
    }
    if let Some(max) = max_concurrent_jobs {
        anyhow::ensure!(
            (1..=1024).contains(&max),
            "max_concurrent_jobs must be between 1 and 1024"
        );
    }
    if let Some(age) = retention_run_age_secs {
        anyhow::ensure!(
            (0..=3650 * 86400).contains(&age),
            "retention_run_age_secs must be between 0 and 315360000"
        );
    }
    if let Some(keep) = retention_runs_per_repo {
        anyhow::ensure!(
            (0..=100_000).contains(&keep),
            "retention_runs_per_repo must be between 0 and 100000"
        );
    }
    Ok(())
}

fn default_branch() -> String {
    "main".into()
}

fn default_interval() -> u64 {
    60
}

pub fn validate_repo_component(value: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !value.is_empty()
            && value.len() <= 100
            && value != "."
            && value != ".."
            && value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)),
        "repository owner and name must be simple path components"
    );
    Ok(())
}

/// Validates a repository owner, allowing either a single segment (`owner`) or
/// slash-separated nested namespace segments (`org/team/sub`).
pub fn validate_repo_owner(value: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !value.is_empty() && value.len() <= 200,
        "repository owner must be 1..=200 characters"
    );
    for segment in value.split('/') {
        validate_repo_component(segment)?;
    }
    Ok(())
}

impl AddRepo {
    pub fn validate(&self) -> anyhow::Result<()> {
        validate_repo_owner(&self.owner)?;
        validate_repo_component(&self.name)?;
        anyhow::ensure!(
            self.owner != crate::server::api::exec::ADHOC_REPO_OWNER
                && !self
                    .owner
                    .starts_with(&format!("{}/", crate::server::api::exec::ADHOC_REPO_OWNER)),
            "repository owner {:?} is reserved",
            crate::server::api::exec::ADHOC_REPO_OWNER
        );
        validate_repo_url(&self.url)?;
        validate_poll_interval(self.poll_interval)?;
        validate_default_branch(&self.default_branch)?;
        validate_repo_overrides(
            self.forge.as_deref(),
            self.description.as_deref(),
            self.default_priority,
            self.build_timeout_secs,
            self.eval_timeout_secs,
            self.max_concurrent_jobs,
            self.retention_run_age_secs,
            self.retention_runs_per_repo,
        )?;
        Ok(())
    }
}
