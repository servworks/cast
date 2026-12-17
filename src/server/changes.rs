use std::collections::BTreeMap;

use crate::server::core::recipes::Change;
use anyhow::{Context, Result, ensure};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde::Deserialize;

use crate::server::{
    AppState,
    database::entities::{repo, run, run_event},
    pipeline,
    rules::{self, Candidate, Event},
};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub id: String,
    #[serde(default)]
    pub base_ref: Option<String>,
    #[serde(default)]
    pub head_ref: Option<String>,
    #[serde(default)]
    pub meta: BTreeMap<String, String>,
}

pub enum Opened {
    Queued(String),
    Existing(String),
    Stale,
}

pub fn validate_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 64
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)),
        "change ids are 1 to 64 letters, digits, dots, dashes or underscores"
    );
    Ok(())
}

fn branch_ref(name: &str) -> Result<&str> {
    crate::server::core::git::validate_reference(name)?;
    name.strip_prefix("refs/heads/")
        .context("base_ref and head_ref must be refs/heads/NAME")
}

impl Request {
    pub fn validate(&self) -> Result<()> {
        validate_id(&self.id)?;
        branch_ref(
            self.base_ref
                .as_deref()
                .context("a change needs base_ref")?,
        )?;
        if let Some(head) = &self.head_ref {
            branch_ref(head)?;
        }
        ensure!(self.meta.len() <= 16, "at most 16 meta entries");
        for (key, value) in &self.meta {
            ensure!(
                !key.is_empty()
                    && key.len() <= 64
                    && key.bytes().all(|byte| byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || b"._-".contains(&byte))
                    && value.len() <= 1024
                    && !value.chars().any(char::is_control),
                "invalid meta entry {key:?}"
            );
        }
        Ok(())
    }
}

pub async fn open(
    state: &AppState,
    repository: &repo::Model,
    reference: &str,
    commit: &str,
    request: &Request,
) -> Result<Opened> {
    request.validate()?;
    crate::server::core::git::validate_reference(reference)?;
    crate::server::core::git::validate_object_id(commit)?;
    let _source = state.source_locks.lock(&repository.id).await?;
    let git = pipeline::fetcher(repository)?;
    let actual = git
        .reference(&repository.url, reference)
        .await
        .context("reading the change ref")?;
    if actual.as_deref() != Some(commit) {
        return Ok(Opened::Stale);
    }
    let policy = rules::resolve(state, repository).await?;
    let base_branch = branch_ref(request.base_ref.as_deref().unwrap_or_default())?;
    let base_commit = policy
        .refs
        .branches
        .get(base_branch)
        .with_context(|| format!("base branch {base_branch} does not exist"))?
        .clone();
    let named = request
        .head_ref
        .as_deref()
        .and_then(|head| head.strip_prefix("refs/heads/"))
        .filter(|head| policy.refs.branches.get(*head).map(String::as_str) == Some(commit));
    let trusted_branch = named.map(str::to_owned).or_else(|| {
        policy
            .refs
            .branches
            .iter()
            .find(|(_, head)| head.as_str() == commit)
            .map(|(name, _)| name.clone())
    });
    let trusted_ref = match &trusted_branch {
        Some(branch) => Some((branch.clone(), format!("refs/heads/{branch}"))),
        None => policy
            .refs
            .tags
            .iter()
            .find(|(_, target)| target.as_str() == commit)
            .map(|(tag, _)| (tag.clone(), format!("refs/tags/{tag}"))),
    };
    git.fetch_reference(
        &repository.url,
        reference,
        &policy.mirror,
        &format!("refs/cast/changes/{}", request.id),
    )
    .await
    .context("fetching the change into the source mirror")?;
    let branch = trusted_ref
        .as_ref()
        .map_or_else(|| reference.to_owned(), |(name, _)| name.clone());
    let candidate = Candidate {
        event: Event {
            key: rules::key(&repository.id, &branch, "change", Some(&request.id), commit),
            kind: "change".into(),
            tag: None,
            manual: false,
            source: policy.record.source.clone(),
            policy_commit: policy.record.source_head.clone().unwrap_or_default(),
            fallback: policy.record.config.clone(),
            changed_files: Vec::new(),
            changed_incomplete: false,
            schedule: None,
            inputs: rules::inputs(&policy.config, &BTreeMap::new()).unwrap_or_default(),
            change: Some(Change {
                id: request.id.clone(),
                base_ref: request.base_ref.clone().unwrap_or_default(),
                head_ref: trusted_ref
                    .as_ref()
                    .map(|(_, full)| full.clone())
                    .or_else(|| request.head_ref.clone()),
                trusted: trusted_ref.is_some(),
                meta: request.meta.clone(),
            }),
            base_commit: Some(base_commit),
            attributes: Vec::new(),
        },
        branch,
        commit: commit.into(),
    };
    if let Some(id) = pipeline::enqueue_event(state, &repository.id, &candidate).await? {
        return Ok(Opened::Queued(id));
    }
    let existing = rules::existing(state, repository, &candidate)
        .await?
        .context("the change's run disappeared")?;
    Ok(Opened::Existing(existing.id))
}

pub async fn runs(state: &AppState, repository: &repo::Model, id: &str) -> Result<Vec<run::Model>> {
    let active = run::Entity::find()
        .filter(run::Column::RepoId.eq(&repository.id))
        .filter(run::Column::Status.is_in(["queued", "evaluating", "building"]))
        .all(&state.db)
        .await?;
    let mut matching = Vec::new();
    for parent in active {
        let Some(row) = run_event::Entity::find_by_id(&parent.id)
            .one(&state.db)
            .await?
        else {
            continue;
        };
        let event: Event = serde_json::from_value(row.context)?;
        if event.change.is_some_and(|change| change.id == id) {
            matching.push(parent);
        }
    }
    Ok(matching)
}

pub async fn close(state: &AppState, repository: &repo::Model, id: &str) -> Result<usize> {
    validate_id(id)?;
    let mut cancelled = 0;
    for parent in runs(state, repository, id).await? {
        if crate::server::api::control::cancel_run(state, &parent.id).await? {
            cancelled += 1;
        }
    }
    Ok(cancelled)
}
