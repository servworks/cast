use std::path::PathBuf;

pub use crate::server::core::lua_worker::{command, load, load_with, worker_entry};
use crate::server::core::recipes::{Limits, Report, RunContext};
use anyhow::Result;

pub async fn check(worktree: PathBuf, branch: String, default_branch: String) -> Result<Report> {
    let git = crate::server::core::git::Git::default();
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
