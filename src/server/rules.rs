use std::{collections::BTreeMap, path::PathBuf};

use crate::server::core::{
    git::{Changes, References},
    recipes::RunContext,
    repo_config::RepoConfig,
    triggers::Mode,
};
use anyhow::{Context, Result, ensure};
use sea_orm::{ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, QueryOrder, Set};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::server::{
    AppState,
    database::entities::{repo, repo_settings, run, run_event},
    pipeline,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub key: String,
    pub kind: String,
    pub tag: Option<String>,
    pub manual: bool,
    pub source: String,
    pub policy_commit: String,
    pub fallback: Value,
    pub changed_files: Vec<String>,
    #[serde(default)]
    pub changed_incomplete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<crate::server::core::recipes::Change>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attributes: Vec<String>,
}

impl Event {
    pub fn trusted(&self) -> bool {
        self.change.as_ref().is_none_or(|change| change.trusted)
    }
}

pub async fn trusted(state: &AppState, run: &str) -> Result<bool> {
    if crate::server::database::entities::adhoc_run::Entity::find_by_id(run)
        .one(&state.db)
        .await?
        .is_some()
    {
        return Ok(false);
    }
    if run::Entity::find_by_id(run)
        .one(&state.db)
        .await?
        .is_some_and(|row| row.repo_id == crate::server::api::exec::ADHOC_REPO_ID)
    {
        return Ok(false);
    }
    Ok(event(state, run).await?.is_none_or(|event| event.trusted()))
}

pub struct Candidate {
    pub branch: String,
    pub commit: String,
    pub event: Event,
}

pub struct Resolved {
    pub record: repo_settings::Model,
    pub config: RepoConfig,
    pub refs: References,
    pub mirror: PathBuf,
}

pub async fn settings(state: &AppState, repository: &repo::Model) -> Result<repo_settings::Model> {
    if let Some(settings) = repo_settings::Entity::find_by_id(&repository.id)
        .one(&state.db)
        .await?
    {
        return Ok(settings);
    }
    Ok(repo_settings::Model {
        id: repository.id.clone(),
        config: RepoConfig::default().snapshot()?,
        resolved: None,
        source: "defaults".into(),
        source_head: None,
        source_url: repository.url.clone(),
        refs: json!({}),
        observed: json!({}),
        error: None,
        decision: "Not checked yet".into(),
    })
}

pub async fn save(state: &AppState, settings: repo_settings::Model) -> Result<()> {
    use sea_orm::sea_query::OnConflict;
    repo_settings::Entity::insert(settings.into_active_model())
        .on_conflict(
            OnConflict::column(repo_settings::Column::Id)
                .update_columns([
                    repo_settings::Column::Config,
                    repo_settings::Column::Resolved,
                    repo_settings::Column::Source,
                    repo_settings::Column::SourceHead,
                    repo_settings::Column::SourceUrl,
                    repo_settings::Column::Refs,
                    repo_settings::Column::Observed,
                    repo_settings::Column::Error,
                    repo_settings::Column::Decision,
                ])
                .to_owned(),
        )
        .exec(&state.db)
        .await?;
    Ok(())
}

pub async fn resolve(state: &AppState, repository: &repo::Model) -> Result<Resolved> {
    let result = resolve_inner(state, repository).await;
    if result.is_err()
        && repo::Entity::find_by_id(&repository.id)
            .one(&state.db)
            .await?
            .is_some()
    {
        let mut record = settings(state, repository).await?;
        if record.error.is_none() {
            record.error = Some("Could not inspect the configured repository; check the branch, remote access and server logs".into());
        }
        record.decision = "Rule inspection failed; no build was authorized".into();
        save(state, record).await?;
    }
    result
}

async fn resolve_inner(state: &AppState, repository: &repo::Model) -> Result<Resolved> {
    let git = pipeline::fetcher(repository)?;
    let refs = git
        .references(&repository.url)
        .await
        .context("reading configured repository references")?;
    let head = refs
        .branches
        .get(&repository.default_branch)
        .context("configured default branch was not found")?;
    let mut record = settings(state, repository).await?;
    let mirror = state.config.state.path.join("sources").join(&repository.id);
    tokio::fs::create_dir_all(mirror.parent().context("source directory")?).await?;
    let serialized = serde_json::to_value(&refs)?;
    if !mirror.exists() || record.refs != serialized || record.source_url != repository.url {
        git.mirror(&repository.url, &mirror).await?;
        record.refs = serialized;
    }
    if record.source_head.as_ref() != Some(head)
        || record.source_url != repository.url
        || record.resolved.is_none()
    {
        let work = tempfile::tempdir_in(&state.config.state.path)?;
        let tree = work.path().join("source");
        let local = url::Url::from_directory_path(&mirror)
            .map_err(|_| anyhow::anyhow!("invalid mirror path"))?;
        crate::server::core::git::Git::default()
            .checkout(local.as_str(), head, &tree)
            .await?;
        let mut transient = false;
        let loaded = async {
            let has_file = configuration_file(&tree)?;
            let config = if has_file {
                let report = async {
                    let mut context = RunContext {
                        branch: repository.default_branch.clone(),
                        default_branch: repository.default_branch.clone(),
                        commit: head.clone(),
                        event: "policy".into(),
                        ..Default::default()
                    };
                    context.changes(git.changed_files(&tree).await?);
                    crate::server::recipes::load(
                        &tree,
                        context,
                        state.config.lua.clone(),
                        &std::env::current_exe()?,
                    )
                    .await
                }
                .await
                .inspect_err(|_| transient = true)?;
                report.config()?
            } else {
                RepoConfig::from_snapshot(record.config.clone())?
            };
            Ok::<_, anyhow::Error>((config, has_file))
        }
        .await;
        if let Err(error) = &loaded
            && transient
            && let Some(previous) = record.resolved.clone()
        {
            record.error = Some(
                format!("Rule refresh failed; the last good rules still apply: {error:#}")
                    .chars()
                    .take(2000)
                    .collect(),
            );
            record.decision = "Rule refresh failed; using the last good rules".into();
            save(state, record.clone()).await?;
            return Ok(Resolved {
                record,
                config: RepoConfig::from_snapshot(previous)?,
                refs,
                mirror,
            });
        }
        record.source_head = Some(head.clone());
        record.source_url = repository.url.clone();
        match loaded {
            Ok((config, file)) => {
                record.resolved = Some(config.snapshot()?);
                record.source = if file {
                    ".cast.lua"
                } else if record.config != RepoConfig::default().snapshot()? {
                    "UI"
                } else {
                    "defaults"
                }
                .into();
                record.error = None;
            }
            Err(error) => {
                record.error = Some(format!("{error:#}").chars().take(2000).collect());
                record.resolved = None;
                save(state, record).await?;
                return Err(error);
            }
        }
    }
    let config = RepoConfig::from_snapshot(record.resolved.clone().context("no resolved policy")?)?;
    if record.error.take().is_some() {
        record.decision = "Rules refreshed".into();
    }
    save(state, record.clone()).await?;
    Ok(Resolved {
        record,
        config,
        refs,
        mirror,
    })
}

pub fn configuration_file(worktree: &std::path::Path) -> Result<bool> {
    match std::fs::symlink_metadata(worktree.join(crate::server::core::recipes::SOURCE_NAME)) {
        Ok(meta) => {
            ensure!(
                meta.is_file(),
                ".cast.lua must be a regular file, not a symlink"
            );
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn key(repo: &str, branch: &str, kind: &str, tag: Option<&str>, commit: &str) -> String {
    hex::encode(Sha256::digest(
        serde_json::to_vec(&(repo, branch, kind, tag, commit)).expect("string tuple"),
    ))
}

fn candidate(
    repository: &repo::Model,
    policy: &Resolved,
    branch: &str,
    commit: &str,
    tag: Option<&str>,
    changes: Changes,
    manual: bool,
) -> Candidate {
    let kind = if tag.is_some() { "tag" } else { "push" };
    Candidate {
        branch: branch.into(),
        commit: commit.into(),
        event: Event {
            key: key(&repository.id, branch, kind, tag, commit),
            kind: kind.into(),
            tag: tag.map(str::to_owned),
            manual,
            source: policy.record.source.clone(),
            policy_commit: policy.record.source_head.clone().unwrap_or_default(),
            fallback: policy.record.config.clone(),
            changed_files: changes.files,
            changed_incomplete: !changes.complete,
            schedule: None,
            inputs: BTreeMap::new(),
            change: None,
            base_commit: None,
            attributes: Vec::new(),
        },
    }
}

pub fn scheduled(
    repository: &repo::Model,
    record: &repo_settings::Model,
    commit: &str,
    schedule: &str,
    minute: i64,
    inputs: BTreeMap<String, String>,
) -> Candidate {
    let occurrence = format!("{schedule}@{minute}");
    Candidate {
        branch: repository.default_branch.clone(),
        commit: commit.into(),
        event: Event {
            key: key(
                &repository.id,
                &repository.default_branch,
                "schedule",
                Some(&occurrence),
                commit,
            ),
            kind: "schedule".into(),
            tag: None,
            manual: false,
            source: record.source.clone(),
            policy_commit: record.source_head.clone().unwrap_or_default(),
            fallback: record.config.clone(),
            changed_files: Vec::new(),
            changed_incomplete: false,
            schedule: Some(schedule.into()),
            inputs,
            change: None,
            base_commit: None,
            attributes: Vec::new(),
        },
    }
}

pub fn inputs(
    config: &RepoConfig,
    provided: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let declared = config.inputs.clone().unwrap_or_default();
    for name in provided.keys() {
        ensure!(
            declared.iter().any(|input| &input.name == name),
            "input {name} is not declared with cast.input"
        );
    }
    let mut resolved = BTreeMap::new();
    for input in declared {
        let value = provided
            .get(&input.name)
            .cloned()
            .or(input.default)
            .with_context(|| format!("input {} has no default and was not given", input.name))?;
        ensure!(value.len() <= 4096, "input {} exceeds 4 KiB", input.name);
        resolved.insert(input.name, value);
    }
    Ok(resolved)
}

async fn changes(
    git: &crate::server::core::git::Git,
    rules: &crate::server::core::triggers::TriggerRules,
    policy: &Resolved,
    before: Option<&str>,
    commit: &str,
) -> Result<Changes> {
    if !rules.filters_paths() {
        return Ok(Changes {
            files: Vec::new(),
            complete: true,
        });
    }
    git.changes(&policy.mirror, before, commit).await
}

pub async fn existing(
    state: &AppState,
    repository: &repo::Model,
    candidate: &Candidate,
) -> Result<Option<run::Model>> {
    if let Some(event) = run_event::Entity::find()
        .filter(run_event::Column::Key.eq(&candidate.event.key))
        .one(&state.db)
        .await?
    {
        return Ok(run::Entity::find_by_id(event.id).one(&state.db).await?);
    }
    if candidate.event.tag.is_some() {
        return Ok(None);
    }
    Ok(run::Entity::find()
        .filter(run::Column::RepoId.eq(&repository.id))
        .filter(run::Column::Branch.eq(&candidate.branch))
        .filter(run::Column::Commit.eq(&candidate.commit))
        .filter(legacy_run())
        .order_by_desc(run::Column::CreatedAt)
        .one(&state.db)
        .await?)
}

pub(crate) fn legacy_run() -> sea_orm::sea_query::SimpleExpr {
    use sea_orm::sea_query::{Expr, Query};
    Expr::col((run::Entity, run::Column::Id)).not_in_subquery(
        Query::select()
            .column(run_event::Column::Id)
            .from(run_event::Entity)
            .to_owned(),
    )
}

async fn tags(
    repository: &repo::Model,
    policy: &Resolved,
    branch: &str,
) -> Result<Vec<(i64, String, String)>> {
    let rules = policy.config.trigger_rules(&repository.default_branch);
    let git = pipeline::fetcher(repository)?;
    let mut tags = Vec::new();
    let matching = policy
        .refs
        .tags
        .iter()
        .filter(|(name, _)| rules.tag(name))
        .collect::<Vec<_>>();
    ensure!(
        matching.len() <= 2048,
        "more than 2048 tags match; narrow the tag patterns"
    );
    let merged = git
        .merged_tags(&policy.mirror, &policy.refs.branches[branch])
        .await?;
    for (tag, commit) in matching {
        if let Some((merged_commit, time)) = merged.get(tag)
            && merged_commit == commit
        {
            tags.push((*time, tag.clone(), commit.clone()));
        }
    }
    tags.sort();
    Ok(tags)
}

/// Optional overrides when triggering a manual build.
#[derive(Debug, Default, Clone)]
pub struct ManualTarget {
    pub reference: Option<String>,
    pub branch: Option<String>,
    pub tag: Option<String>,
    pub commit: Option<String>,
    pub attributes: Vec<String>,
}

pub async fn manual(state: &AppState, repository: &repo::Model) -> Result<Candidate> {
    manual_with_target(state, repository, &ManualTarget::default()).await
}

/// Resolves a manual trigger candidate, honoring optional branch, tag, ref, commit, and attribute targets.
pub async fn manual_with_target(
    state: &AppState,
    repository: &repo::Model,
    target: &ManualTarget,
) -> Result<Candidate> {
    let policy = resolve(state, repository).await?;
    let rules = policy.config.trigger_rules(&repository.default_branch);
    ensure!(
        rules.manual,
        "manual builds are disabled by the repository rules"
    );
    let mut target_branch: Option<String> = target.branch.clone();
    let mut target_tag: Option<String> = target.tag.clone();
    if let Some(raw_ref) = target.reference.as_deref() {
        if let Some(stripped) = raw_ref.strip_prefix("refs/heads/") {
            target_branch = Some(stripped.to_owned());
        } else if let Some(stripped) = raw_ref.strip_prefix("refs/tags/") {
            target_tag = Some(stripped.to_owned());
        } else if policy.refs.tags.contains_key(raw_ref)
            && !policy.refs.branches.contains_key(raw_ref)
        {
            target_tag = Some(raw_ref.to_owned());
        } else {
            target_branch = Some(raw_ref.to_owned());
        }
    }
    let has_explicit_target =
        target_branch.is_some() || target_tag.is_some() || target.commit.is_some();
    let (branch, tag, commit) = if let Some(tag_name) = target_tag {
        let resolved_commit = match &target.commit {
            Some(c) => {
                crate::server::core::git::validate_object_id(c)?;
                c.clone()
            }
            None => policy
                .refs
                .tags
                .get(&tag_name)
                .cloned()
                .context("requested tag was not found")?,
        };
        let branch = target_branch.unwrap_or_else(|| format!("refs/tags/{tag_name}"));
        (branch, Some(tag_name), resolved_commit)
    } else if let Some(branch_name) = target_branch {
        let resolved_commit = match &target.commit {
            Some(c) => {
                crate::server::core::git::validate_object_id(c)?;
                c.clone()
            }
            None => policy
                .refs
                .branches
                .get(&branch_name)
                .cloned()
                .context("requested branch was not found")?,
        };
        (branch_name, None, resolved_commit)
    } else if let Some(commit_oid) = &target.commit {
        crate::server::core::git::validate_object_id(commit_oid)?;
        (repository.default_branch.clone(), None, commit_oid.clone())
    } else {
        let branch = &repository.default_branch;
        ensure!(
            rules.branch(branch, branch),
            "the configured default branch is excluded by the repository rules"
        );
        let (tag, commit) = if matches!(rules.mode, Mode::Tag) {
            let (_, tag, commit) = tags(repository, &policy, branch)
                .await?
                .pop()
                .context("no matching tag is on the configured branch")?;
            (Some(tag), commit)
        } else {
            (None, policy.refs.branches[branch].clone())
        };
        (branch.clone(), tag, commit)
    };
    let changed = pipeline::fetcher(repository)?
        .changes(&policy.mirror, None, &commit)
        .await
        .unwrap_or(Changes {
            files: Vec::new(),
            complete: true,
        });
    let mut built = candidate(
        repository,
        &policy,
        &branch,
        &commit,
        tag.as_deref(),
        changed,
        true,
    );
    built.event.attributes = target.attributes.clone();
    if has_explicit_target && !target.attributes.is_empty() {
        let digest = Sha256::digest(
            serde_json::to_vec(&(&built.event.key, &target.attributes)).expect("serializable key"),
        );
        built.event.key = hex::encode(digest);
    }
    Ok(built)
}

pub async fn poll(state: &AppState, repository: &repo::Model) -> Result<()> {
    let mut policy = resolve(state, repository).await?;
    let rules = policy.config.trigger_rules(&repository.default_branch);
    let git = pipeline::fetcher(repository)?;
    let branches = policy
        .refs
        .branches
        .iter()
        .filter(|(name, _)| rules.branch(name, &repository.default_branch))
        .map(|(name, head)| (name.clone(), head.clone()))
        .collect::<Vec<_>>();
    ensure!(
        branches.len() <= 64,
        "more than 64 branches match; narrow the branch patterns"
    );
    let mut observed: BTreeMap<String, String> =
        serde_json::from_value(policy.record.observed.clone())?;
    let scan = hex::encode(Sha256::digest(serde_json::to_vec(&(&policy.refs, &rules))?));
    if observed.get("scan") == Some(&scan) {
        return Ok(());
    }
    let mut queued = 0;
    let mut overflowed = 0;
    for (branch, head) in branches {
        let branch_key = format!("branch:{branch}");
        if matches!(rules.mode, Mode::Push | Mode::PushOrTag)
            && observed.get(&branch_key) != Some(&head)
        {
            let changed = changes(
                &git,
                &rules,
                &policy,
                observed.get(&branch_key).map(String::as_str),
                &head,
            )
            .await?;
            overflowed += usize::from(!changed.complete);
            if rules.changed(&changed) {
                let candidate =
                    candidate(repository, &policy, &branch, &head, None, changed, false);
                queued += admit(state, repository, &candidate).await?;
            }
            observed.insert(branch_key, head);
        }
        if matches!(rules.mode, Mode::Tag | Mode::PushOrTag) {
            let eligible = tags(repository, &policy, &branch).await?;
            let epoch = format!(
                "tags:{branch}:{}",
                hex::encode(Sha256::digest(serde_json::to_vec(&(
                    &rules.mode,
                    &rules.tags,
                    &rules.tags_ignore
                ))?))
            );
            if !observed.contains_key(&epoch) {
                for (_, tag, commit) in eligible.iter().take(eligible.len().saturating_sub(1)) {
                    observed.insert(format!("tag:{branch}:{tag}"), commit.clone());
                }
                observed.insert(epoch, "initialized".into());
            }
            for (_, tag, commit) in eligible {
                let tag_key = format!("tag:{branch}:{tag}");
                if observed.get(&tag_key) == Some(&commit) {
                    continue;
                }
                let previous = observed
                    .get(&format!("last-tag:{branch}"))
                    .map(String::as_str);
                let changed = changes(&git, &rules, &policy, previous, &commit).await?;
                overflowed += usize::from(!changed.complete);
                if rules.changed(&changed) {
                    let candidate = candidate(
                        repository,
                        &policy,
                        &branch,
                        &commit,
                        Some(&tag),
                        changed,
                        false,
                    );
                    queued += admit(state, repository, &candidate).await?;
                }
                observed.insert(tag_key, commit.clone());
                observed.insert(format!("last-tag:{branch}"), commit);
                if queued >= 64 {
                    break;
                }
            }
        }
        if queued >= 64 {
            break;
        }
    }
    if queued < 64 {
        observed.insert("scan".into(), scan);
    }
    ensure!(
        observed.len() <= 20_000,
        "trigger observation limit exceeded"
    );
    policy.record.observed = serde_json::to_value(observed)?;
    policy.record.decision = if queued == 0 {
        "No new matching changes or tags".into()
    } else {
        format!("Queued {queued} matching build(s)")
    };
    if overflowed > 0 {
        policy.record.decision.push_str(&format!(
            "; {overflowed} changed-file list(s) exceeded the listing limit and counted as matching"
        ));
    }
    save(state, policy.record).await
}

async fn admit(state: &AppState, repository: &repo::Model, candidate: &Candidate) -> Result<usize> {
    if pipeline::enqueue_event(state, &repository.id, candidate)
        .await?
        .is_some()
    {
        return Ok(1);
    }
    ensure!(
        existing(state, repository, candidate).await?.is_some(),
        "repository was disabled or removed during trigger admission"
    );
    Ok(0)
}

pub async fn event(state: &AppState, id: &str) -> Result<Option<Event>> {
    run_event::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .map(|row| serde_json::from_value(row.context).map_err(Into::into))
        .transpose()
}

pub async fn record<C: sea_orm::ConnectionTrait>(db: &C, id: &str, event: &Event) -> Result<()> {
    use sea_orm::sea_query::OnConflict;
    run_event::Entity::insert(run_event::ActiveModel {
        id: Set(id.into()),
        key: Set(event.key.clone()),
        context: Set(serde_json::to_value(event)?),
    })
    .on_conflict(
        OnConflict::column(run_event::Column::Id)
            .update_columns([run_event::Column::Key, run_event::Column::Context])
            .to_owned(),
    )
    .exec(db)
    .await?;
    Ok(())
}
