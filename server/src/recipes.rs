use std::path::PathBuf;

use anyhow::Result;
pub use muros::lua_worker::{command, load, load_with, worker_entry};
use muros::recipes::{Limits, Report, RunContext};

pub async fn check(worktree: PathBuf, branch: String, default_branch: String) -> Result<Report> {
    let git = muros::git::Git::default();
    let mut context = RunContext {
        branch,
        default_branch,
        commit: git.head(&worktree).await?,
        event: "check".into(),
        ..Default::default()
    };
    context.changes(git.changed_files(&worktree).await?);
    load(
        &worktree,
        context,
        Limits::default(),
        &std::env::current_exe()?,
    )
    .await
}
