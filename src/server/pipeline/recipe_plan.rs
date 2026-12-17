use std::{
    collections::HashMap,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::server::core::{
    cgroup::Cgroup,
    eval::{EvalEvent, EvalJob, EvalSettings},
    recipes::RunContext,
    repo_config::RepoConfig,
};
use anyhow::{Context, Result, ensure};
use sea_orm::EntityTrait;
use tokio::sync::{mpsc, watch};

use crate::server::{
    AppState,
    database::entities::{repo, run},
    logs::LiveLog,
};

pub(super) enum Event {
    Job {
        recipe: Option<String>,
        evaluated: EvalJob,
    },
    Diagnostic(Vec<u8>),
}

pub(super) async fn load(
    state: &AppState,
    parent: &run::Model,
    repository: &repo::Model,
    worktree: &Path,
    stopped: &mut watch::Receiver<bool>,
    capture: &Arc<LiveLog>,
) -> Result<RepoConfig> {
    let event = crate::server::rules::event(state, &parent.id).await?;
    let fallback = if let Some(event) = &event {
        event.fallback.clone()
    } else {
        crate::server::rules::settings(state, repository)
            .await?
            .config
    };
    let base = tempfile::tempdir_in(&state.config.state.path)?;
    let load = async {
        if parent.config.get("recipes").is_some() {
            capture
                .append(b"[cast: replaying persisted recipe plan]\n".to_vec())
                .await?;
            return RepoConfig::from_snapshot(parent.config.clone());
        }
        let config_root = match &event {
            Some(event) if !event.trusted() => {
                let commit = event
                    .base_commit
                    .as_ref()
                    .context("an untrusted change has no base commit")?;
                let mirror = state.config.state.path.join("sources").join(&repository.id);
                let local = url::Url::from_directory_path(&mirror)
                    .map_err(|_| anyhow::anyhow!("invalid mirror path"))?;
                let tree = base.path().join("base");
                crate::server::core::git::Git::default()
                    .checkout(local.as_str(), commit, &tree)
                    .await
                    .context("checking out the change's base branch")?;
                capture
                    .append(
                        format!("[cast: untrusted change; .cast.lua comes from the base branch at {commit}]\n")
                            .into_bytes(),
                    )
                    .await?;
                Some(tree)
            }
            _ => None,
        };
        let config_tree = config_root.as_deref().unwrap_or(worktree);
        if !crate::server::rules::configuration_file(config_tree)? {
            let config = RepoConfig::from_snapshot(fallback)?;
            if config.flake_dir == std::path::Path::new(".") {
                crate::server::core::recipes::source_name(worktree)?;
            } else {
                let flake = crate::server::manifests::flake_directory(worktree, &config.flake_dir)?
                    .join("flake.nix");
                ensure!(
                    std::fs::symlink_metadata(&flake).is_ok_and(|metadata| metadata.is_file()),
                    "configured flake must be a regular flake.nix inside the repository"
                );
            }
            return Ok(config);
        }
        let context = prepare_context(state, parent, repository, event.as_ref(), worktree).await?;
        let report = crate::server::recipes::load_with(
            config_root.as_deref(),
            worktree,
            context,
            state.config.lua.clone(),
            &std::env::current_exe()?,
        )
        .await?;
        for line in &report.diagnostics {
            capture
                .append(format!("[lua] {line}\n").into_bytes())
                .await?;
        }
        report.config()
    };
    tokio::pin!(load);
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    loop {
        tokio::select! {
            result = &mut load => return result,
            _ = stopped.changed() => anyhow::bail!("server stopped during recipe configuration"),
            _ = tick.tick() => {
                let current = run::Entity::find_by_id(&parent.id).one(&state.db).await?;
                ensure!(current.is_some_and(|run| run.status == "evaluating"), "recipe configuration cancelled");
            }
        }
    }
}

async fn prepare_context(
    state: &AppState,
    parent: &run::Model,
    repository: &repo::Model,
    event: Option<&crate::server::rules::Event>,
    worktree: &Path,
) -> Result<RunContext> {
    let mut ctx = context(parent, repository, event, worktree).await?;
    if parent.repo_id == crate::server::api::exec::ADHOC_REPO_ID
        && let Some(existing) = stored_context(state, &parent.id).await?
    {
        ctx.event = existing.event;
        ctx.inputs = existing.inputs;
    }
    store_context(state, &parent.id, &ctx).await?;
    Ok(ctx)
}

async fn store_context(state: &AppState, run: &str, context: &RunContext) -> Result<()> {
    use crate::server::database::entities::run_context;
    use sea_orm::{Set, sea_query::OnConflict};
    run_context::Entity::insert(run_context::ActiveModel {
        id: Set(run.into()),
        context: Set(serde_json::to_value(context)?),
    })
    .on_conflict(
        OnConflict::column(run_context::Column::Id)
            .update_column(run_context::Column::Context)
            .to_owned(),
    )
    .exec(&state.db)
    .await?;
    Ok(())
}

pub async fn stored_context(state: &AppState, run: &str) -> Result<Option<RunContext>> {
    use crate::server::database::entities::run_context;
    run_context::Entity::find_by_id(run)
        .one(&state.db)
        .await?
        .map(|row| serde_json::from_value(row.context))
        .transpose()
        .map_err(Into::into)
}

async fn context(
    parent: &run::Model,
    repository: &repo::Model,
    event: Option<&crate::server::rules::Event>,
    worktree: &Path,
) -> Result<RunContext> {
    let mut context = RunContext {
        branch: parent.branch.clone(),
        commit: parent.commit.clone(),
        default_branch: repository.default_branch.clone(),
        tag: event.and_then(|event| event.tag.clone()),
        schedule: event.and_then(|event| event.schedule.clone()),
        inputs: event.map(|event| event.inputs.clone()).unwrap_or_default(),
        change: event.and_then(|event| event.change.clone()),
        event: event
            .map(|event| {
                if event.manual {
                    "manual".into()
                } else {
                    event.kind.clone()
                }
            })
            .unwrap_or_else(|| "push".into()),
        ..Default::default()
    };
    context.changes(
        crate::server::core::git::Git::default()
            .changed_files(worktree)
            .await?,
    );
    Ok(context)
}

pub(super) async fn evaluate(
    worktree: &Path,
    config: &RepoConfig,
    settings: &EvalSettings,
    group: Option<&Cgroup>,
    selected: Option<HashMap<String, String>>,
    locks: &HashMap<Option<String>, std::path::PathBuf>,
    sender: mpsc::Sender<Event>,
) -> Result<()> {
    let plans = match &config.recipes {
        Some(recipes) => recipes
            .iter()
            .map(|recipe| (Some(recipe.name.clone()), recipe.config()))
            .collect(),
        None => vec![(None, config.clone())],
    };
    let started = Instant::now();
    for (index, (name, plan)) in plans.into_iter().enumerate() {
        if let (Some(selected), Some(name)) = (&selected, &name)
            && !selected
                .keys()
                .any(|attr| attr.starts_with(&format!("{name}::")))
        {
            continue;
        }
        let mut settings = settings.clone();
        settings.lock_override = locks.get(&name).cloned();
        if let Some(name) = &name {
            settings.gc_roots = settings.gc_roots.join(format!("recipe-{index}"));
            tokio::fs::create_dir_all(&settings.gc_roots).await?;
            sender
                .send(Event::Diagnostic(
                    format!(
                        "\n[cast recipe {name}: {}#{}]\n",
                        plan.flake_dir.display(),
                        plan.selection()
                    )
                    .into_bytes(),
                ))
                .await?;
        }
        let remaining = settings
            .timeout
            .checked_sub(started.elapsed())
            .context("recipe evaluation timed out")?;
        let command = crate::server::core::eval::command(worktree, &plan, &settings, group)?;
        let (tx, mut rx) = mpsc::channel(2);
        let evaluation = crate::server::core::eval::run(command, remaining, tx, group);
        let forward = async {
            while let Some(event) = rx.recv().await {
                let event = match event {
                    EvalEvent::Job(mut evaluated) => {
                        if let Some(name) = &name {
                            evaluated.attr = format!("{name}::{}", evaluated.attr);
                        }
                        Event::Job {
                            recipe: name.clone(),
                            evaluated,
                        }
                    }
                    EvalEvent::Diagnostic(bytes) => Event::Diagnostic(bytes),
                };
                sender.send(event).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        tokio::try_join!(evaluation, forward)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn git(path: &Path, args: &[&str]) -> Result<String> {
        let output = crate::server::core::git::Git::default()
            .command()
            .arg("-C")
            .arg(path)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
            ])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .await?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().into())
    }

    #[tokio::test]
    async fn lua_always_sees_the_first_parent_diff() -> Result<()> {
        let root = tempfile::tempdir()?;
        let tree = root.path();
        git(tree, &["init", "-qb", "main"]).await?;
        std::fs::create_dir_all(tree.join("src"))?;
        std::fs::write(tree.join("src/lib.rs"), "")?;
        git(tree, &["add", "-A"]).await?;
        git(tree, &["commit", "-qm", "first"]).await?;
        std::fs::write(tree.join("README"), "docs")?;
        git(tree, &["add", "-A"]).await?;
        git(tree, &["commit", "-qm", "second"]).await?;
        let commit = git(tree, &["rev-parse", "HEAD"]).await?;
        let parent = run::Model {
            id: "run".into(),
            repo_id: "repo".into(),
            branch: "main".into(),
            commit: commit.clone(),
            tree_hash: None,
            status: "evaluating".into(),
            priority: 0,
            created_at: 0,
            started_at: None,
            finished_at: None,
            eval_log_id: None,
            config: serde_json::Value::Null,
            error: None,
            parent_run_id: None,
            run_number: None,
            attempt: 1,
            pr_number: None,
        };
        let repository = repo::Model {
            id: "repo".into(),
            url: "https://example.org/team/project".into(),
            owner: "team".into(),
            name: "project".into(),
            default_branch: "main".into(),
            enabled: true,
            poll_interval: 60,
            credentials_ref: None,
            added_by: "test".into(),
            created_at: 0,
            private: false,
            forge: None,
            description: None,
            default_priority: None,
            build_timeout_secs: None,
            eval_timeout_secs: None,
            max_concurrent_jobs: None,
            retention_run_age_secs: None,
            retention_runs_per_repo: None,
        };
        let manual = crate::server::rules::Event {
            key: "key".into(),
            kind: "push".into(),
            tag: None,
            manual: true,
            source: "defaults".into(),
            policy_commit: commit.clone(),
            fallback: serde_json::Value::Null,
            changed_files: vec!["README".into(), "src/lib.rs".into()],
            changed_incomplete: false,
            schedule: None,
            inputs: Default::default(),
            change: None,
            base_commit: None,
            attributes: Vec::new(),
        };
        let context = context(&parent, &repository, Some(&manual), tree).await?;
        assert_eq!(context.changed_files, ["README"]);
        assert_eq!(context.event, "manual");
        std::fs::write(
            tree.join(".cast.lua"),
            "local cast = require('cast')\n\
             assert(cast.files.changed('README'), 'README changed in this commit')\n\
             assert(not cast.files.changed('src/**'), 'src only changed in the trigger range')\n\
             cast.recipe { name = 'docs', attribute = 'checks' }\n",
        )?;
        let report = crate::server::core::recipes::evaluate(
            tree,
            crate::server::core::recipes::SOURCE_NAME,
            &context,
            &crate::server::core::recipes::Limits::default(),
        );
        assert!(report.error.is_none(), "{:?}", report.error);
        Ok(())
    }

    #[tokio::test]
    async fn adhoc_load_preserves_exec_event_and_inputs() -> Result<()> {
        use sea_orm::{ActiveModelTrait, Set};
        let root = tempfile::tempdir()?;
        let tree = root.path().join("tree");
        std::fs::create_dir_all(&tree)?;
        git(&tree, &["init", "-qb", "adhoc"]).await?;
        std::fs::write(
            tree.join(".cast.lua"),
            "local cast = require('cast')\n\
             assert(cast.context.event == 'exec', 'expected exec event, got ' .. tostring(cast.context.event))\n\
             assert(cast.context.inputs.mode == 'release', 'expected input mode=release')\n\
             cast.job { name = 'build', packages = { 'coreutils' }, run = 'true' }\n",
        )?;
        git(&tree, &["add", "-A"]).await?;
        git(&tree, &["commit", "-qm", "adhoc"]).await?;
        let commit = git(&tree, &["rev-parse", "HEAD"]).await?;

        let mut cfg = crate::server::config::Config::default();
        cfg.state.path = root.path().join("state");
        cfg.build.gc_roots = root.path().join("roots");
        cfg.database.url = "sqlite::memory:".into();
        let state = AppState::new(cfg).await?;

        let repository = repo::ActiveModel {
            id: Set(crate::server::api::exec::ADHOC_REPO_ID.into()),
            url: Set("adhoc://local".into()),
            owner: Set(crate::server::api::exec::ADHOC_REPO_OWNER.into()),
            name: Set(crate::server::api::exec::ADHOC_REPO_NAME.into()),
            default_branch: Set("adhoc".into()),
            enabled: Set(false),
            poll_interval: Set(0),
            credentials_ref: Set(None),
            added_by: Set("system".into()),
            created_at: Set(0),
            ..Default::default()
        }
        .insert(&state.db)
        .await?;
        let parent = run::ActiveModel {
            id: Set("adhoc-ctx-run".into()),
            repo_id: Set(repository.id.clone()),
            branch: Set("adhoc/adhoc-ctx-run".into()),
            commit: Set(commit.clone()),
            tree_hash: Set(Some(commit.clone())),
            status: Set("evaluating".into()),
            priority: Set(10),
            created_at: Set(0),
            started_at: Set(None),
            finished_at: Set(None),
            eval_log_id: Set(None),
            config: Set(serde_json::json!({})),
            error: Set(None),
            ..Default::default()
        }
        .insert(&state.db)
        .await?;
        let mut inputs = std::collections::BTreeMap::new();
        inputs.insert("mode".into(), "release".into());
        let initial_ctx = RunContext {
            branch: "adhoc".into(),
            commit,
            default_branch: "main".into(),
            event: "exec".into(),
            inputs,
            ..Default::default()
        };
        store_context(&state, &parent.id, &initial_ctx).await?;

        let ctx = prepare_context(&state, &parent, &repository, None, &tree).await?;
        let report = crate::server::core::recipes::evaluate(
            &tree,
            crate::server::core::recipes::SOURCE_NAME,
            &ctx,
            &crate::server::core::recipes::Limits::default(),
        );
        assert!(report.error.is_none(), "{:?}", report.error);
        let loaded = report.config()?;
        assert_eq!(loaded.jobs.unwrap().len(), 1);
        let persisted = stored_context(&state, &parent.id).await?.unwrap();
        assert_eq!(persisted.event, "exec");
        assert_eq!(
            persisted.inputs.get("mode").map(String::as_str),
            Some("release")
        );
        Ok(())
    }
}
