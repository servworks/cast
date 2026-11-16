use std::{collections::HashMap, time::Duration};

use anyhow::Result;
use sea_orm::{
    ActiveValue::NotSet, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set,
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
    append: tokio::sync::Mutex<()>,
    appended: tokio::sync::Notify,
}

pub async fn append(
    state: &AppState,
    parent: &run::Model,
    kind: &str,
    mut data: Map<String, Value>,
) -> Result<i64> {
    data.insert("ref".into(), json!(parent.branch));
    data.insert("commit".into(), json!(parent.commit));
    let _order = state.feed.append.lock().await;
    let inserted = feed::Entity::insert(feed::ActiveModel {
        seq: NotSet,
        repo_id: Set(parent.repo_id.clone()),
        run_id: Set(Some(parent.id.clone())),
        kind: Set(kind.into()),
        data: Set(Value::Object(data)),
        created_at: Set(database::now()),
    })
    .exec(&state.db)
    .await?;
    state.feed.appended.notify_waiters();
    Ok(inserted.last_insert_id)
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
    let mut waited = false;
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
        if rows.is_empty() && !waited && !wait.is_zero() {
            waited = true;
            let _ = tokio::time::timeout(wait, notified).await;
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
