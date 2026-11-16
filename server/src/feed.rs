use std::{collections::HashMap, time::Duration};

use anyhow::Result;
use sea_orm::{
    ActiveValue::NotSet, ColumnTrait, ConnectionTrait, DbBackend, EntityTrait, QueryFilter,
    QueryOrder, QuerySelect, Set, TransactionTrait,
};
use serde_json::{Map, Value, json};

use crate::{
    AppState,
    access::Identity,
    database,
    database::entities::{feed, repo, run},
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
    data.insert("ref".into(), json!(parent.branch));
    data.insert("commit".into(), json!(parent.commit));
    let event = database::entities::run_event::Entity::find_by_id(&parent.id)
        .one(db)
        .await?
        .and_then(|row| serde_json::from_value::<crate::rules::Event>(row.context).ok());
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
    let transaction = state.db.begin().await?;
    let seq = record(&transaction, parent, kind, data).await?;
    transaction.commit().await?;
    state.feed.notify();
    Ok(seq)
}

fn plan(config: &Value) -> Map<String, Value> {
    let mut data = Map::new();
    let Ok(config) = muros::repo_config::RepoConfig::from_snapshot(config.clone()) else {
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
    let (kind, mut data) = match parent.status.as_str() {
        "queued" => ("run.created", Map::new()),
        "building" => ("run.planned", plan(&parent.config)),
        "succeeded" | "failed" | "cancelled" => {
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

pub async fn append_job(
    state: &AppState,
    job: &str,
    kind: &str,
    mut data: Map<String, Value>,
) -> Result<()> {
    let Some(row) = database::entities::job::Entity::find_by_id(job)
        .one(&state.db)
        .await?
    else {
        return Ok(());
    };
    let Some(parent) = run::Entity::find_by_id(&row.run_id).one(&state.db).await? else {
        return Ok(());
    };
    let name = row
        .attr
        .split_once("::")
        .map_or(row.attr.as_str(), |(_, name)| name);
    data.insert("job".into(), json!(name));
    data.insert("job_id".into(), json!(row.id));
    data.insert("status".into(), json!(row.status));
    data.insert("error".into(), json!(row.error));
    data.insert("worker".into(), json!(row.builder));
    append(state, &parent, kind, data).await?;
    Ok(())
}

pub async fn expire(state: &AppState, age: Duration) -> Result<u64> {
    let cutoff = database::now() - i64::try_from(age.as_millis()).unwrap_or(i64::MAX);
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

pub enum Page {
    Gone,
    Events { events: Vec<Value>, cursor: i64 },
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
            return Ok(Page::Gone);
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
            if !identity.allows(Some(&name), muros_token::Permission::Read) {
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
            events.push(Value::Object(event));
        }
        return Ok(Page::Events { events, cursor });
    }
}
