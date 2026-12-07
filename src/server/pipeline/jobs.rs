use std::{collections::BTreeMap, path::Path, sync::Arc};

use crate::server::core::{
    cgroup::Cgroup,
    eval::{EvalEvent, EvalJob, EvalSettings},
    jobs::JobSpec,
    repo_config::RepoConfig,
};
use anyhow::{Result, ensure};
use tokio::sync::mpsc;

use crate::server::{AppState, database::entities::run, locks::Locks, logs::LiveLog};

pub const ENV: &str = "@env";
pub const JOB: &str = "@job";

pub fn root(config: &RepoConfig) -> RepoConfig {
    let mut root = config.clone();
    root.recipes = None;
    root.jobs = None;
    root.attribute = None;
    root
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn evaluate(
    state: &AppState,
    parent: &run::Model,
    config: &RepoConfig,
    worktree: &Path,
    settings: &EvalSettings,
    group: Option<&Cgroup>,
    locks: &Locks,
    jobs: &[JobSpec],
    capture: &Arc<LiveLog>,
    stored: usize,
) -> Result<usize> {
    ensure!(
        stored + 2 * jobs.len() <= state.config.eval.max_jobs,
        "evaluation produced more than {} jobs, counting each CI job and its environment; narrow the selection or raise eval.max-jobs",
        state.config.eval.max_jobs
    );
    let root = root(config);
    let flake = crate::server::locks::has_flake(worktree, &root);
    if let Some(job) = jobs.iter().find(|job| job.shell.is_some()) {
        ensure!(
            flake,
            "job {} uses shell, but the repository has no flake.nix",
            job.name
        );
    }
    let mut settings = settings.clone();
    settings.lock_override = locks.overrides.get(&None).cloned();
    let needs_default = !jobs.is_empty()
        && (!flake || !crate::server::locks::has_input(worktree, &root, locks, "nixpkgs"));
    let default = if needs_default {
        Some(
            crate::server::locks::locked_reference(
                state,
                parent,
                &state.config.build.default_nixpkgs,
                worktree,
                &root,
                &settings,
                group,
            )
            .await?,
        )
    } else {
        None
    };
    let mut locked = BTreeMap::new();
    for reference in crate::server::core::envs::flake_references(jobs) {
        let url = crate::server::locks::locked_reference(
            state, parent, &reference, worktree, &root, &settings, group,
        )
        .await?;
        locked.insert(reference, url);
    }
    let select = crate::server::core::envs::select(jobs, default.as_deref(), &locked)?;
    capture
        .append(
            format!(
                "\n[muros: evaluating environments for {} job(s)]\n",
                jobs.len()
            )
            .into_bytes(),
        )
        .await?;
    let command =
        crate::server::core::eval::env_command(worktree, &root, &settings, group, &select, flake)?;
    let (sender, mut receiver) = mpsc::channel(4);
    let evaluation = crate::server::core::eval::run(command, settings.timeout, sender, group);
    tokio::pin!(evaluation);
    let mut done = None;
    let mut evaluated = Vec::new();
    loop {
        tokio::select! {
            result = &mut evaluation, if done.is_none() => done = Some(result),
            event = receiver.recv() => match event {
                Some(EvalEvent::Job(job)) => evaluated.push(job),
                Some(EvalEvent::Diagnostic(bytes)) => capture.append(bytes).await?,
                None => break,
            },
        }
    }
    match done {
        Some(result) => result?,
        None => evaluation.await?,
    }
    let mut count = 0;
    for job in jobs {
        let mut environment = evaluated
            .iter()
            .find(|candidate| candidate.attr == job.name)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("job {} produced no environment", job.name))?;
        ensure!(
            environment.error.is_none(),
            "job {} environment failed to evaluate: {}",
            job.name,
            environment.error.as_deref().unwrap_or_default()
        );
        environment.attr = format!("{ENV}::{}", job.name);
        super::store_job_at(
            state,
            &parent.id,
            environment,
            None,
            Some(ENV),
            (stored + count) as i64,
        )
        .await?;
        count += 1;
        let line = serde_json::json!({"attr": format!("{JOB}::{}", job.name), "system": job.system, "outputs": {}});
        let entry: EvalJob = serde_json::from_value(line)?;
        super::store_job_at(
            state,
            &parent.id,
            entry,
            None,
            Some(JOB),
            (stored + count) as i64,
        )
        .await?;
        count += 1;
    }
    Ok(count)
}
