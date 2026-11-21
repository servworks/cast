use std::collections::HashMap;

use askama::Template;
use axum::{
    extract::{Path, Query, State},
    response::Response,
};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, sea_query::Expr};
use serde::Deserialize;

use super::{Error, elapsed, render, size, time};
use crate::{
    AppState,
    access::Identity,
    api::ApiError,
    database::{
        self,
        entities::{builder, job, job_eval, job_reuse, publish_queue, repo, run},
    },
};

#[derive(Default, Deserialize)]
pub struct PageQuery {
    #[serde(default)]
    pub(super) page: u32,
}
impl PageQuery {
    pub(super) fn offset(&self) -> Result<u64, ApiError> {
        if self.page > 10000 {
            return Err(ApiError::BadRequest("page is too large".into()));
        }
        Ok(u64::from(self.page) * 100)
    }
}

struct RepoRow {
    repo: repo::Model,
    status: String,
    branch: String,
    commit: String,
}

#[derive(Template)]
#[template(path = "repos.html")]
struct Repos<'a> {
    identity: &'a Identity,
    rows: Vec<RepoRow>,
    page: u32,
    more: bool,
}

pub async fn repos(
    State(state): State<AppState>,
    identity: Identity,
    Query(query): Query<PageQuery>,
) -> Result<Response, Error> {
    let mut repos = repo::Entity::find()
        .order_by_asc(repo::Column::Owner)
        .order_by_asc(repo::Column::Name)
        .offset(query.offset()?)
        .limit(101)
        .all(&state.reader)
        .await?;
    let more = repos.len() > 100;
    repos.truncate(100);
    let latest: HashMap<_, _> = run::Entity::find()
        .filter(run::Column::RepoId.is_in(repos.iter().map(|repo| repo.id.clone())))
        .filter(Expr::cust("NOT EXISTS (SELECT 1 FROM run AS newer WHERE newer.repo_id = run.repo_id AND (newer.created_at > run.created_at OR (newer.created_at = run.created_at AND newer.id > run.id)))"))
        .all(&state.reader).await?.into_iter().map(|run| (run.repo_id.clone(), run)).collect();
    let rows = repos
        .into_iter()
        .map(|repo| {
            let run = latest.get(&repo.id);
            RepoRow {
                status: run
                    .map(|r| r.status.clone())
                    .unwrap_or_else(|| "no runs".into()),
                branch: run
                    .map(|r| r.branch.clone())
                    .unwrap_or_else(|| repo.default_branch.clone()),
                commit: run
                    .map(|r| r.commit.chars().take(12).collect())
                    .unwrap_or_default(),
                repo,
            }
        })
        .collect();
    render(&state, identity, "Repositories", "repos", |identity| {
        Repos {
            identity,
            rows,
            page: query.page,
            more,
        }
        .render()
    })
    .await
}

struct RunRow {
    run: run::Model,
    created: String,
    duration: String,
}

#[derive(Template)]
#[template(path = "repo.html")]
struct Repository<'a> {
    identity: &'a Identity,
    repo: repo::Model,
    rows: Vec<RunRow>,
    page: u32,
    more: bool,
    inputs: Vec<muros::schedule::Input>,
}

pub async fn repository(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
    Query(query): Query<PageQuery>,
) -> Result<Response, Error> {
    let repo = database::find_repo(&state.reader, &owner, &name)
        .await?
        .ok_or(ApiError::NotFound)?;
    let mut runs = run::Entity::find()
        .filter(run::Column::RepoId.eq(&repo.id))
        .order_by_desc(run::Column::CreatedAt)
        .order_by_desc(run::Column::Id)
        .offset(query.offset()?)
        .limit(101)
        .all(&state.reader)
        .await?;
    let more = runs.len() > 100;
    runs.truncate(100);
    let rows = runs
        .into_iter()
        .map(|run| RunRow {
            created: time(Some(run.created_at)),
            duration: elapsed(run.started_at, run.finished_at),
            run,
        })
        .collect();
    let inputs = crate::rules::settings(&state, &repo)
        .await?
        .resolved
        .and_then(|resolved| muros::repo_config::RepoConfig::from_snapshot(resolved).ok())
        .and_then(|config| config.inputs)
        .unwrap_or_default();
    let title = format!("{owner}/{name}");
    render(&state, identity, &title, "repos", |identity| {
        Repository {
            identity,
            repo,
            rows,
            page: query.page,
            more,
            inputs,
        }
        .render()
    })
    .await
}

struct JobRow {
    job: job::Model,
    duration: String,
    warnings: String,
    publications: Vec<publish_queue::Model>,
    source: Option<job_reuse::Model>,
    artifacts: Vec<ArtifactLink>,
}

struct ArtifactLink {
    name: String,
    size: String,
    nix_linked: String,
}

#[derive(Template)]
#[template(path = "run.html")]
struct Run<'a> {
    identity: &'a Identity,
    repo: repo::Model,
    run: run::Model,
    rows: Vec<JobRow>,
    created: String,
    duration: String,
    terminal: bool,
}

pub async fn run(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Response, Error> {
    let run = run::Entity::find_by_id(&id)
        .one(&state.reader)
        .await?
        .ok_or(ApiError::NotFound)?;
    let repo = repo::Entity::find_by_id(&run.repo_id)
        .one(&state.reader)
        .await?
        .ok_or(ApiError::NotFound)?;
    let jobs = job::Entity::find()
        .filter(job::Column::RunId.eq(&id))
        .order_by_asc(job::Column::Attr)
        .order_by_asc(job::Column::System)
        .all(&state.reader)
        .await?;
    let ids: Vec<_> = jobs.iter().map(|job| job.id.clone()).collect();
    let mut metadata: HashMap<_, _> = job_eval::Entity::find()
        .filter(job_eval::Column::Id.is_in(ids.clone()))
        .all(&state.reader)
        .await?
        .into_iter()
        .map(|row| (row.id, row.warnings))
        .collect();
    let mut sources: HashMap<_, _> = job_reuse::Entity::find()
        .filter(job_reuse::Column::Id.is_in(ids.clone()))
        .all(&state.reader)
        .await?
        .into_iter()
        .map(|row| (row.id.clone(), row))
        .collect();
    let mut publications = HashMap::<String, Vec<publish_queue::Model>>::new();
    for item in publish_queue::Entity::find()
        .filter(publish_queue::Column::JobId.is_in(ids))
        .order_by_asc(publish_queue::Column::TargetCache)
        .all(&state.reader)
        .await?
    {
        publications
            .entry(item.job_id.clone())
            .or_default()
            .push(item);
    }
    let rows = jobs
        .into_iter()
        .map(|job| JobRow {
            duration: elapsed(job.started_at, job.finished_at),
            warnings: metadata
                .remove(&job.id)
                .filter(|w| w != &serde_json::json!([]))
                .map(|w| w.to_string())
                .unwrap_or_default(),
            publications: publications.remove(&job.id).unwrap_or_default(),
            source: sources.remove(&job.id),
            artifacts: crate::ci::job_name(&job.attr)
                .map(|name| crate::ci::artifact_index(&state, &job.run_id, name))
                .unwrap_or_default()
                .into_iter()
                .map(|artifact| ArtifactLink {
                    size: size(artifact.size),
                    nix_linked: artifact.nix_linked.join("\n"),
                    name: artifact.name,
                })
                .collect(),
            job,
        })
        .collect();
    let created = time(Some(run.created_at));
    let duration = elapsed(run.started_at, run.finished_at);
    let terminal = matches!(run.status.as_str(), "succeeded" | "failed" | "cancelled");
    render(&state, identity, "Run", "repos", |identity| {
        Run {
            identity,
            repo,
            run,
            rows,
            created,
            duration,
            terminal,
        }
        .render()
    })
    .await
}

#[derive(Template)]
#[template(path = "log.html")]
struct Log {
    title: String,
    parent: String,
    endpoint: String,
    available: bool,
}

pub async fn eval_log(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Response, Error> {
    let run = run::Entity::find_by_id(&id)
        .one(&state.reader)
        .await?
        .ok_or(ApiError::NotFound)?;
    render(&state, identity, "Evaluation log", "repos", |_| {
        Log {
            title: "Evaluation log".into(),
            parent: run.id,
            endpoint: format!("/api/v1/runs/{id}/log"),
            available: run.eval_log_id.is_some(),
        }
        .render()
    })
    .await
}

pub async fn job_log(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Response, Error> {
    let job = job::Entity::find_by_id(&id)
        .one(&state.reader)
        .await?
        .ok_or(ApiError::NotFound)?;
    render(&state, identity, "Build log", "repos", |_| {
        Log {
            title: format!("{} · {}", job.attr, job.system),
            parent: job.run_id,
            endpoint: format!("/api/v1/jobs/{id}/log"),
            available: job.log_id.is_some(),
        }
        .render()
    })
    .await
}

struct BuilderRow {
    builder: muros::builder::Builder,
    checked: String,
    error: String,
    features: String,
    systems: String,
}

#[derive(Template)]
#[template(path = "builders.html")]
struct Builders<'a> {
    identity: &'a Identity,
    rows: Vec<BuilderRow>,
}

pub async fn builders(
    State(state): State<AppState>,
    identity: Identity,
) -> Result<Response, Error> {
    let metadata: HashMap<_, _> = builder::Entity::find()
        .all(&state.reader)
        .await?
        .into_iter()
        .map(|row| (row.name.clone(), row))
        .collect();
    let rows = crate::builders::list(&state)
        .await?
        .into_iter()
        .map(|builder| {
            let row = metadata.get(&builder.name);
            BuilderRow {
                checked: time(row.and_then(|row| row.last_check)),
                error: row
                    .and_then(|row| row.last_error.clone())
                    .unwrap_or_default(),
                features: builder
                    .features
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" "),
                systems: builder
                    .systems
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" "),
                builder,
            }
        })
        .collect::<Vec<_>>();
    let rows = if identity.hides_infrastructure(&state) {
        rows.into_iter()
            .map(|mut row| {
                row.builder.address = "hidden".into();
                row.builder.user = "hidden".into();
                row.builder.host_key.clear();
                row.error.clear();
                row
            })
            .collect()
    } else {
        rows
    };
    render(&state, identity, "Builders", "builders", |identity| {
        Builders { identity, rows }.render()
    })
    .await
}
