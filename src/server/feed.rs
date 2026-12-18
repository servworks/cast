use std::{
    collections::{BTreeMap, HashMap},
    time::Duration,
};

use anyhow::Result;
use sea_orm::{
    ActiveValue::NotSet, ColumnTrait, ConnectionTrait, DbBackend, EntityTrait, QueryFilter,
    QueryOrder, QuerySelect, Set, TransactionTrait,
};
use serde_json::{Map, Value, json};

use crate::server::{
    AppState,
    access::Identity,
    database,
    database::entities::{feed, job, repo, run},
};

#[derive(Default)]
pub struct Feed {
    appended: tokio::sync::Notify,
}

impl Feed {
    pub fn notify(&self) {
        self.appended.notify_waiters();
    }
}

pub async fn record<C: ConnectionTrait>(
    db: &C,
    parent: &run::Model,
    kind: &str,
    mut data: Map<String, Value>,
) -> Result<i64> {
    if parent.repo_id == crate::server::api::exec::ADHOC_REPO_ID {
        return Ok(0);
    }
    data.insert("ref".into(), json!(parent.branch));
    data.insert("commit".into(), json!(parent.commit));
    let event = database::entities::run_event::Entity::find_by_id(&parent.id)
        .one(db)
        .await?
        .and_then(|row| serde_json::from_value::<crate::server::rules::Event>(row.context).ok());
    let change = event.and_then(|event| event.change);
    data.insert(
        "trusted".into(),
        json!(change.as_ref().is_none_or(|change| change.trusted)),
    );
    if let Some(change) = change {
        data.insert("change".into(), json!(change));
    }
    if db.get_database_backend() == DbBackend::Postgres {
        db.execute_unprepared("LOCK TABLE feed IN EXCLUSIVE MODE")
            .await?;
    }
    let inserted = feed::Entity::insert(feed::ActiveModel {
        seq: NotSet,
        repo_id: Set(parent.repo_id.clone()),
        run_id: Set(Some(parent.id.clone())),
        kind: Set(kind.into()),
        data: Set(Value::Object(data)),
        created_at: Set(database::now()),
    })
    .exec(db)
    .await?;
    Ok(inserted.last_insert_id)
}

pub async fn append(
    state: &AppState,
    parent: &run::Model,
    kind: &str,
    data: Map<String, Value>,
) -> Result<i64> {
    if parent.repo_id == crate::server::api::exec::ADHOC_REPO_ID {
        return Ok(0);
    }
    let transaction = state.db.begin().await?;
    let seq = record(&transaction, parent, kind, data).await?;
    transaction.commit().await?;
    state.feed.notify();
    Ok(seq)
}

fn plan(config: &Value) -> Map<String, Value> {
    let mut data = Map::new();
    let Ok(config) = crate::server::core::repo_config::RepoConfig::from_snapshot(config.clone())
    else {
        return data;
    };
    let recipes: Vec<String> = config
        .recipes
        .unwrap_or_default()
        .into_iter()
        .map(|recipe| recipe.name)
        .collect();
    let jobs: Vec<Value> = config
        .jobs
        .unwrap_or_default()
        .into_iter()
        .map(|job| json!({"name": job.name, "needs": job.needs, "when": job.when, "optional": job.optional}))
        .collect();
    data.insert("recipes".into(), json!(recipes));
    data.insert("jobs".into(), json!(jobs));
    data
}

pub async fn record_run<C: ConnectionTrait>(db: &C, id: &str) -> Result<()> {
    let Some(parent) = run::Entity::find_by_id(id).one(db).await? else {
        return Ok(());
    };
    if parent.repo_id == crate::server::api::exec::ADHOC_REPO_ID {
        return Ok(());
    }
    let (kind, mut data) = match parent.status.as_str() {
        "queued" => ("run.created", Map::new()),
        "evaluating" => ("run.evaluating", Map::new()),
        "building" => ("run.planned", plan(&parent.config)),
        "succeeded" | "failed" | "cancelled" => {
            record_finished(db, &parent).await?;
            let mut data = Map::new();
            data.insert("error".into(), json!(parent.error));
            ("run.finished", data)
        }
        _ => return Ok(()),
    };
    data.insert("status".into(), json!(parent.status));
    record(db, &parent, kind, data).await?;
    Ok(())
}

pub async fn append_run(state: &AppState, id: &str) -> Result<()> {
    let transaction = state.db.begin().await?;
    record_run(&transaction, id).await?;
    transaction.commit().await?;
    state.feed.notify();
    Ok(())
}

/// The feed's result for a job or recipe status.
pub fn result(status: &str) -> &'static str {
    match status {
        "succeeded" | "cached" => "success",
        "cancelled" => "cancelled",
        "skipped" | "unneeded" => "skipped",
        "interrupted" => "interrupted",
        "queued" | "building" => "pending",
        _ => "failure",
    }
}

fn terminal(status: &str) -> bool {
    !matches!(status, "queued" | "building")
}

/// The recipe a build row belongs to; CI job and environment rows belong to none.
fn recipe(row: &job::Model) -> Option<&str> {
    let (recipe, _) = row.attr.split_once("::")?;
    (!recipe.starts_with('@')).then_some(recipe)
}

fn job_data(row: &job::Model, mut data: Map<String, Value>) -> Map<String, Value> {
    let name = row
        .attr
        .split_once("::")
        .map_or(row.attr.as_str(), |(_, name)| name);
    data.insert("job".into(), json!(name));
    data.insert("job_id".into(), json!(row.id));
    data.insert("type".into(), json!("job"));
    data.insert("status".into(), json!(row.status));
    data.insert("result".into(), json!(result(&row.status)));
    data.insert("error".into(), json!(row.error));
    data.insert("worker".into(), json!(row.builder));
    data
}

pub async fn append_job(
    state: &AppState,
    job: &str,
    kind: &str,
    data: Map<String, Value>,
) -> Result<()> {
    let Some(row) = job::Entity::find_by_id(job).one(&state.db).await? else {
        return Ok(());
    };
    let Some(parent) = run::Entity::find_by_id(&row.run_id).one(&state.db).await? else {
        return Ok(());
    };
    append(state, &parent, kind, job_data(&row, data)).await?;
    Ok(())
}

/// The last status announced by an event of `kind` for each `(type, name)` since the
/// run was last created.
async fn announced<C: ConnectionTrait>(
    db: &C,
    run: &str,
    kind: &str,
) -> Result<HashMap<(String, String), String>> {
    let rows = feed::Entity::find()
        .filter(feed::Column::RunId.eq(run))
        .filter(feed::Column::Kind.is_in([kind, "run.created"]))
        .order_by_asc(feed::Column::Seq)
        .all(db)
        .await?;
    let mut seen = HashMap::new();
    for row in rows {
        if row.kind == "run.created" {
            seen.clear();
        } else {
            let text = |key: &str| row.data[key].as_str().unwrap_or_default().to_owned();
            seen.insert((text("type"), text("job")), text("status"));
        }
    }
    Ok(seen)
}

/// Records `job.started` for a recipe the first time one of its builds starts.
pub async fn append_recipe_started(state: &AppState, row: &job::Model) -> Result<()> {
    let Some(name) = recipe(row) else {
        return Ok(());
    };
    if announced(&state.db, &row.run_id, "job.started")
        .await?
        .contains_key(&("recipe".to_owned(), name.to_owned()))
    {
        return Ok(());
    }
    let Some(parent) = run::Entity::find_by_id(&row.run_id).one(&state.db).await? else {
        return Ok(());
    };
    let mut data = Map::new();
    data.insert("job".into(), json!(name));
    data.insert("type".into(), json!("recipe"));
    data.insert("status".into(), json!("building"));
    data.insert("result".into(), json!("pending"));
    data.insert("worker".into(), json!(row.builder));
    append(state, &parent, "job.started", data).await?;
    Ok(())
}

/// Records `job.finished` for each finished CI job and recipe the feed has not announced.
pub async fn record_finished<C: ConnectionTrait>(db: &C, parent: &run::Model) -> Result<bool> {
    if parent.repo_id == crate::server::api::exec::ADHOC_REPO_ID {
        return Ok(false);
    }
    let rows = job::Entity::find()
        .filter(job::Column::RunId.eq(&parent.id))
        .all(db)
        .await?;
    let seen = announced(db, &parent.id, "job.finished").await?;
    let mut recorded = false;
    let mut recipes = BTreeMap::<&str, Vec<&job::Model>>::new();
    for row in &rows {
        if let Some(name) = recipe(row) {
            recipes.entry(name).or_default().push(row);
            continue;
        }
        let Some(name) = crate::server::ci::job_name(&row.attr) else {
            continue;
        };
        let last = seen.get(&("job".to_owned(), name.to_owned()));
        if terminal(&row.status) && last != Some(&row.status) {
            record(db, parent, "job.finished", job_data(row, Map::new())).await?;
            recorded = true;
        }
    }
    for (name, builds) in recipes {
        if !builds.iter().all(|row| terminal(&row.status)) {
            continue;
        }
        let status = if builds
            .iter()
            .all(|row| matches!(row.status.as_str(), "succeeded" | "cached"))
        {
            "succeeded"
        } else if let Some(row) = builds.iter().find(|row| row.status == "failed") {
            row.status.as_str()
        } else if parent.status == "cancelled" {
            "cancelled"
        } else {
            "skipped"
        };
        if seen
            .get(&("recipe".to_owned(), name.to_owned()))
            .map(String::as_str)
            == Some(status)
        {
            continue;
        }
        let mut data = Map::new();
        data.insert("job".into(), json!(name));
        data.insert("type".into(), json!("recipe"));
        data.insert("status".into(), json!(status));
        data.insert("result".into(), json!(result(status)));
        data.insert(
            "error".into(),
            json!(builds.iter().find_map(|row| row.error.clone())),
        );
        data.insert("builds".into(), json!(builds.len()));
        record(db, parent, "job.finished", data).await?;
        recorded = true;
    }
    Ok(recorded)
}

/// Records unannounced finished jobs and recipes of a run outside a transaction.
pub async fn append_finished(state: &AppState, id: &str) -> Result<()> {
    let Some(parent) = run::Entity::find_by_id(id).one(&state.db).await? else {
        return Ok(());
    };
    let transaction = state.db.begin().await?;
    let recorded = record_finished(&transaction, &parent).await?;
    transaction.commit().await?;
    if recorded {
        state.feed.notify();
    }
    Ok(())
}

pub async fn expire(state: &AppState, age: Duration) -> Result<u64> {
    let cutoff = database::now().saturating_sub(i64::try_from(age.as_millis()).unwrap_or(i64::MAX));
    let newest = feed::Entity::find()
        .order_by_desc(feed::Column::Seq)
        .one(&state.db)
        .await?;
    let deleted = feed::Entity::delete_many()
        .filter(feed::Column::CreatedAt.lt(cutoff))
        .filter(feed::Column::Seq.lt(newest.map_or(i64::MAX, |row| row.seq)))
        .exec(&state.db)
        .await?;
    Ok(deleted.rows_affected)
}

/// Adds page and artifact download URLs from the server's public origin.
fn links(origin: &url::Url, event: &mut Map<String, Value>) -> Result<()> {
    let run = event["run"].as_str().unwrap_or_default().to_owned();
    let job = event
        .get("job_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let page = match (&job, event["kind"].as_str()) {
        (Some(job), Some("job.started" | "job.finished")) => format!("jobs/{job}/log"),
        _ => format!("runs/{run}"),
    };
    event.insert("url".into(), json!(origin.join(&page)?));
    if let (Some(job), Some(Value::Array(artifacts))) = (job, event.get_mut("artifacts")) {
        for artifact in artifacts.iter_mut() {
            let Some(name) = artifact["name"].as_str() else {
                continue;
            };
            let url = origin.join(&format!("api/v1/jobs/{job}/artifacts/{name}"))?;
            artifact["url"] = json!(url);
        }
    }
    Ok(())
}

pub enum Page {
    /// The cursor is older than the retained feed; `newest` is where to continue
    /// after resynchronising.
    Gone {
        newest: i64,
    },
    Events {
        events: Vec<Value>,
        cursor: i64,
    },
}

pub async fn read(
    state: &AppState,
    identity: &Identity,
    after: i64,
    limit: u64,
    wait: Duration,
) -> Result<Page> {
    if after > 0 {
        let oldest = feed::Entity::find()
            .order_by_asc(feed::Column::Seq)
            .one(&state.db)
            .await?;
        if oldest.is_some_and(|row| row.seq > after + 1) {
            let newest = feed::Entity::find()
                .order_by_desc(feed::Column::Seq)
                .one(&state.db)
                .await?
                .map_or(after, |row| row.seq);
            return Ok(Page::Gone { newest });
        }
    }
    let mut names = HashMap::<String, Option<String>>::new();
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let notified = state.feed.appended.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let rows = feed::Entity::find()
            .filter(feed::Column::Seq.gt(after))
            .order_by_asc(feed::Column::Seq)
            .limit(limit)
            .all(&state.db)
            .await?;
        let cursor = rows.last().map_or(after, |row| row.seq);
        let now = tokio::time::Instant::now();
        if rows.is_empty() && now < deadline {
            let _ =
                tokio::time::timeout((deadline - now).min(Duration::from_secs(1)), notified).await;
            continue;
        }
        let mut events = Vec::new();
        for row in rows {
            if row.repo_id == crate::server::api::exec::ADHOC_REPO_ID {
                continue;
            }
            if !names.contains_key(&row.repo_id) {
                let name = repo::Entity::find_by_id(&row.repo_id)
                    .one(&state.db)
                    .await?
                    .map(|repository| format!("{}/{}", repository.owner, repository.name));
                names.insert(row.repo_id.clone(), name);
            }
            let Some(name) = names[&row.repo_id].clone() else {
                continue;
            };
            if !identity.allows(Some(&name), crate::server::token::Permission::Read) {
                continue;
            }
            let mut event = Map::new();
            event.insert("seq".into(), json!(row.seq));
            event.insert("kind".into(), json!(row.kind));
            event.insert("repo".into(), json!(name));
            event.insert("run".into(), json!(row.run_id));
            event.insert("created_at".into(), json!(row.created_at));
            if let Value::Object(data) = row.data {
                for (key, value) in data {
                    event.entry(key).or_insert(value);
                }
            }
            links(&state.config.api_endpoint, &mut event)?;
            events.push(Value::Object(event));
        }
        return Ok(Page::Events { events, cursor });
    }
}
