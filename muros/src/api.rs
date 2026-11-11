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
    #[serde(default)]
    pub forge: Forge,
    pub credentials_ref: Option<String>,
}

fn default_branch() -> String {
    "main".into()
}

fn default_interval() -> u64 {
    60
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Forge {
    Gitea,
    Github,
    #[default]
    Plain,
}

impl Forge {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Gitea => "gitea",
            Self::Github => "github",
            Self::Plain => "plain",
        }
    }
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

impl AddRepo {
    pub fn validate(&self) -> anyhow::Result<()> {
        validate_repo_component(&self.owner)?;
        validate_repo_component(&self.name)?;
        let url = crate::git::remote_url(&self.url)?;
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
        anyhow::ensure!(
            self.poll_interval > 0 && self.poll_interval <= 365 * 24 * 3600,
            "invalid polling interval"
        );
        anyhow::ensure!(
            !self.default_branch.is_empty()
                && !self.default_branch.starts_with('-')
                && !self.default_branch.chars().any(char::is_control),
            "invalid default branch"
        );
        Ok(())
    }
}
