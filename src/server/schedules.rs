use std::{collections::BTreeMap, time::Duration};

use crate::server::core::{git::References, repo_config::RepoConfig, schedule::Cron};
use anyhow::Result;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, Set, sea_query::OnConflict};
use tokio::sync::watch;

use crate::server::{
    AppState, database,
    database::entities::{repo, setting},
};

fn progress_key(repository: &str, schedule: &str) -> String {
    format!("schedule:{repository}:{schedule}")
}

fn paused_key(repository: &str, schedule: &str) -> String {
    format!("schedule_paused:{repository}:{schedule}")
}

/// Returns whether a repository schedule is currently paused.
pub async fn is_paused(state: &AppState, repository_id: &str, schedule: &str) -> Result<bool> {
    let key = paused_key(repository_id, schedule);
    Ok(setting::Entity::find_by_id(&key)
        .one(&state.reader)
        .await?
        .is_some_and(|row| row.value == "true"))
}

/// Pauses or resumes a repository schedule.
pub async fn set_paused(
    state: &AppState,
    repository_id: &str,
    schedule: &str,
    paused: bool,
) -> Result<()> {
    let key = paused_key(repository_id, schedule);
    if paused {
        setting::Entity::insert(setting::ActiveModel {
            id: Set(key),
            value: Set("true".into()),
        })
        .on_conflict(
            OnConflict::column(setting::Column::Id)
                .update_column(setting::Column::Value)
                .to_owned(),
        )
        .exec(&state.db)
        .await?;
    } else {
        setting::Entity::delete_by_id(key).exec(&state.db).await?;
    }
    Ok(())
}

/// Computes the next fire timestamp in milliseconds since Unix epoch for a cron expression.
pub fn next_fire_ms(cron: &str, now_ms: i64) -> Option<i64> {
    let parsed = Cron::parse(cron).ok()?;
    let minute = now_ms.div_euclid(60_000);
    parsed.next(minute).map(|m| m * 60_000)
}

pub async fn tick(state: &AppState, repository: &repo::Model, now: i64) -> Result<usize> {
    let record = crate::server::rules::settings(state, repository).await?;
    let Some(resolved) = record.resolved.clone() else {
        return Ok(0);
    };
    let config = RepoConfig::from_snapshot(resolved)?;
    let schedules = config.schedules.clone().unwrap_or_default();
    if schedules.is_empty() {
        return Ok(0);
    }
    let refs: References = serde_json::from_value(record.refs.clone()).unwrap_or_default();
    let minute = now.div_euclid(60_000);
    let mut queued = 0;
    for schedule in schedules {
        if is_paused(state, &repository.id, &schedule.name).await? {
            continue;
        }
        let key = progress_key(&repository.id, &schedule.name);
        let last = setting::Entity::find_by_id(&key)
            .one(&state.db)
            .await?
            .and_then(|row| row.value.parse::<i64>().ok());
        if let Some(last) = last
            && let Some(due) = Cron::parse(&schedule.cron)?.latest(last, minute)
            && let Some(head) = refs.branches.get(&repository.default_branch)
        {
            let inputs = crate::server::rules::inputs(&config, &BTreeMap::new())?;
            let candidate = crate::server::rules::scheduled(
                repository,
                &record,
                head,
                &schedule.name,
                due,
                inputs,
            );
            if crate::server::pipeline::enqueue_event(state, &repository.id, &candidate)
                .await?
                .is_some()
            {
                queued += 1;
            }
        }
        setting::Entity::insert(setting::ActiveModel {
            id: Set(key),
            value: Set(minute.to_string()),
        })
        .on_conflict(
            OnConflict::column(setting::Column::Id)
                .update_column(setting::Column::Value)
                .to_owned(),
        )
        .exec(&state.db)
        .await?;
    }
    Ok(queued)
}

pub async fn run_loop(state: AppState, mut stopped: watch::Receiver<bool>) {
    let mut interval = tokio::time::interval(Duration::from_secs(30));
    loop {
        tokio::select! {
            _ = stopped.changed() => break,
            _ = interval.tick() => {
                let repositories = repo::Entity::find()
                    .filter(repo::Column::Enabled.eq(true))
                    .all(&state.db)
                    .await;
                match repositories {
                    Ok(repositories) => {
                        for repository in repositories {
                            if let Err(error) = tick(&state, &repository, database::now()).await {
                                tracing::warn!(repo = %repository.id, %error, "schedule check failed");
                            }
                        }
                    }
                    Err(error) => tracing::error!(%error, "loading repositories for schedules"),
                }
            }
        }
    }
}
