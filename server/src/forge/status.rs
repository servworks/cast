use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, ensure};
use sea_orm::{
    ColumnTrait, DatabaseTransaction, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, Set,
    TransactionTrait,
    sea_query::{Expr, OnConflict, Query},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use super::{Instance, Kind};
use crate::{
    AppState,
    database::{
        self,
        entities::{forge_cooldown, forge_status, repo, run},
    },
};

fn hash(value: &impl serde::Serialize) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(value)?)))
}

fn binding(provider: &str, instance: &Instance) -> Result<String> {
    hash(&(
        provider,
        instance.kind.as_str(),
        &instance.origin,
        &instance.api_endpoint,
        instance.status_context.to_ascii_lowercase(),
    ))
}

fn selection<'a>(
    state: &'a AppState,
    repository: &repo::Model,
) -> Result<Option<(&'a str, &'a Instance, String, String)>> {
    let mut selected = None;
    for (provider, instance) in &state.config.forges {
        if instance.kind.as_str() != repository.forge || instance.token_file.is_none() {
            continue;
        }
        if let Some((owner, name)) = instance.repository(&repository.url) {
            ensure!(
                selected.is_none(),
                "repository matches multiple status-enabled forge instances"
            );
            selected = Some((provider.as_str(), instance, owner, name));
        }
    }
    Ok(selected)
}

fn payload(state: &AppState, instance: &Instance, parent: &run::Model) -> Result<Value> {
    let (status, description) = match parent.status.as_str() {
        "queued" | "evaluating" | "building" => ("pending", "Build is queued or running"),
        "succeeded" => ("success", "All jobs succeeded or were cached"),
        "failed" => ("failure", "Build failed"),
        "cancelled" => ("failure", "Build cancelled"),
        _ => anyhow::bail!("unrecognized run status"),
    };
    let mut target = state.config.api_endpoint.clone();
    target
        .path_segments_mut()
        .map_err(|_| anyhow::anyhow!("invalid public API endpoint"))?
        .pop_if_empty()
        .push("runs")
        .push(&parent.id);
    Ok(
        json!({"state":status, "description":description, "context":instance.status_context, "target_url":target}),
    )
}

pub(crate) async fn record(
    state: &AppState,
    tx: &DatabaseTransaction,
    id: &str,
    promote: bool,
) -> Result<()> {
    if !state
        .config
        .forges
        .values()
        .any(|instance| instance.token_file.is_some())
    {
        return Ok(());
    }
    let Some(parent) = run::Entity::find_by_id(id).one(tx).await? else {
        return Ok(());
    };
    let Some(repository) = repo::Entity::find_by_id(&parent.repo_id).one(tx).await? else {
        return Ok(());
    };
    let Some((provider, instance, owner, name)) = selection(state, &repository)? else {
        return Ok(());
    };
    muros::git::validate_object_id(&parent.commit)?;
    let binding = binding(provider, instance)?;
    let id = hash(&(
        &binding,
        owner.to_ascii_lowercase(),
        name.to_ascii_lowercase(),
        &parent.commit,
    ))?;
    let payload = payload(state, instance, &parent)?;
    let now = database::now();
    let inserted = forge_status::Entity::insert(forge_status::ActiveModel {
        id: Set(id.clone()),
        provider: Set(provider.into()),
        binding: Set(binding),
        throttle_key: Set(hash(&(
            provider,
            instance.kind.as_str(),
            &instance.api_endpoint,
        ))?),
        repo_id: Set(repository.id.clone()),
        repo_url: Set(repository.url.clone()),
        run_id: Set(parent.id.clone()),
        owner: Set(owner),
        name: Set(name),
        commit: Set(parent.commit),
        payload: Set(payload.clone()),
        generation: Set(1),
        acknowledged: Set(0),
        status: Set("pending".into()),
        attempts: Set(0),
        next_attempt_at: Set(now),
        updated_at: Set(now),
        last_error: Set(None),
    })
    .on_conflict(
        OnConflict::column(forge_status::Column::Id)
            .do_nothing()
            .to_owned(),
    )
    .do_nothing()
    .exec(tx)
    .await?;
    if !matches!(inserted, sea_orm::TryInsertResult::Conflicted) {
        return Ok(());
    }
    forge_status::Entity::update_many()
        .col_expr(
            forge_status::Column::Generation,
            Expr::col(forge_status::Column::Generation).into(),
        )
        .filter(forge_status::Column::Id.eq(&id))
        .exec(tx)
        .await?;
    let current = forge_status::Entity::find_by_id(&id)
        .one(tx)
        .await?
        .context("status row disappeared")?;
    if current.run_id != parent.id && !promote {
        return Ok(());
    }
    if current.run_id == parent.id && current.payload == payload && current.status != "discarded" {
        return Ok(());
    }
    ensure!(current.generation < i64::MAX, "status generation exhausted");
    forge_status::Entity::update_many()
        .col_expr(
            forge_status::Column::Generation,
            Expr::col(forge_status::Column::Generation).add(1),
        )
        .col_expr(forge_status::Column::RepoId, Expr::value(repository.id))
        .col_expr(forge_status::Column::RepoUrl, Expr::value(repository.url))
        .col_expr(forge_status::Column::RunId, Expr::value(parent.id))
        .col_expr(forge_status::Column::Payload, Expr::value(payload))
        .col_expr(forge_status::Column::Status, Expr::value("pending"))
        .col_expr(forge_status::Column::Attempts, Expr::value(0))
        .col_expr(forge_status::Column::NextAttemptAt, Expr::value(now))
        .col_expr(forge_status::Column::UpdatedAt, Expr::value(now))
        .col_expr(
            forge_status::Column::LastError,
            Expr::value(Option::<String>::None),
        )
        .filter(forge_status::Column::Id.eq(id))
        .exec(tx)
        .await?;
    Ok(())
}

pub async fn recover(state: &AppState) -> Result<()> {
    if !state
        .config
        .forges
        .values()
        .any(|instance| instance.token_file.is_some())
    {
        return Ok(());
    }
    let mut pages = run::Entity::find()
        .order_by_desc(run::Column::CreatedAt)
        .order_by_desc(run::Column::Id)
        .paginate(&state.db, 100);
    while let Some(runs) = pages.fetch_and_next().await? {
        for parent in runs {
            let tx = state.db.begin().await?;
            record(state, &tx, &parent.id, false).await?;
            tx.commit().await?;
        }
    }
    Ok(())
}

pub async fn for_run(state: &AppState, id: &str) -> Result<Vec<forge_status::Model>> {
    Ok(forge_status::Entity::find()
        .filter(forge_status::Column::RunId.eq(id))
        .order_by_asc(forge_status::Column::Provider)
        .all(&state.db)
        .await?)
}

enum Delivery {
    Accepted,
    Discarded,
    Retry {
        error: String,
        delay: i64,
        cooldown: bool,
    },
}

fn delay(headers: &reqwest::header::HeaderMap) -> Option<i64> {
    let retry = headers
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            value
                .parse::<u64>()
                .ok()
                .map(Duration::from_secs)
                .or_else(|| {
                    httpdate::parse_http_date(value)
                        .ok()?
                        .duration_since(SystemTime::now())
                        .ok()
                })
        })
        .map(|duration| duration.as_secs().min(86400) as i64 * 1000);
    let reset = (headers
        .get("x-ratelimit-remaining")
        .is_some_and(|value| value == "0"))
    .then(|| {
        headers
            .get("x-ratelimit-reset")?
            .to_str()
            .ok()?
            .parse::<i64>()
            .ok()
    })
    .flatten()
    .map(|seconds| {
        seconds
            .saturating_mul(1000)
            .saturating_sub(database::now())
            .clamp(1000, 86400000)
    });
    retry.into_iter().chain(reset).max()
}

async fn post(state: &AppState, row: &forge_status::Model) -> Result<Delivery> {
    let Some(instance) = state.config.forges.get(&row.provider) else {
        return Ok(Delivery::Discarded);
    };
    if binding(&row.provider, instance)? != row.binding || instance.token_file.is_none() {
        return Ok(Delivery::Discarded);
    }
    let Some(repository) = repo::Entity::find_by_id(&row.repo_id)
        .one(&state.db)
        .await?
    else {
        return Ok(Delivery::Discarded);
    };
    if repository.url != row.repo_url
        || repository.forge != instance.kind.as_str()
        || instance
            .repository(&repository.url)
            .is_none_or(|(owner, name)| {
                !owner.eq_ignore_ascii_case(&row.owner) || !name.eq_ignore_ascii_case(&row.name)
            })
    {
        return Ok(Delivery::Discarded);
    }
    muros::api::validate_repo_component(&row.owner)?;
    muros::api::validate_repo_component(&row.name)?;
    muros::git::validate_object_id(&row.commit)?;
    let token = tokio::time::timeout(
        Duration::from_secs(5),
        super::secret(instance.token_file.as_ref().unwrap()),
    )
    .await
    .context("forge token read timed out")?
    .map_err(|_| anyhow::anyhow!("cannot read forge token"))?;
    ensure!(
        token.iter().all(u8::is_ascii_graphic),
        "forge token must contain only printable ASCII without spaces"
    );
    let token = std::str::from_utf8(&token).context("invalid forge token")?;
    let mut endpoint = instance.api_endpoint.clone();
    endpoint
        .path_segments_mut()
        .map_err(|_| anyhow::anyhow!("invalid forge endpoint"))?
        .pop_if_empty()
        .extend(["repos", &row.owner, &row.name, "statuses", &row.commit]);
    let prefix = if instance.kind == Kind::Github {
        "Bearer"
    } else {
        "token"
    };
    let mut authorization = reqwest::header::HeaderValue::from_str(&format!("{prefix} {token}"))?;
    authorization.set_sensitive(true);
    let mut request = state
        .forge_client
        .post(endpoint)
        .header(reqwest::header::AUTHORIZATION, authorization)
        .json(&row.payload);
    if instance.kind == Kind::Github {
        request = request
            .header("accept", "application/vnd.github+json")
            .header("x-github-api-version", "2026-03-10");
    }
    let mut response = request.send().await.map_err(|error| {
        anyhow::anyhow!(
            "forge HTTP {}",
            if error.is_timeout() {
                "request timed out"
            } else if error.is_connect() {
                "connection failed"
            } else {
                "transport failed"
            }
        )
    })?;
    if response.status() != reqwest::StatusCode::CREATED {
        let code = response.status();
        let requested = delay(response.headers());
        let rate_limited = code == reqwest::StatusCode::TOO_MANY_REQUESTS
            || (code == reqwest::StatusCode::FORBIDDEN && requested.is_some());
        return Ok(Delivery::Retry {
            error: format!("forge returned HTTP {}", code.as_u16()),
            delay: requested.unwrap_or(if code.is_client_error() { 60000 } else { 0 }),
            cooldown: rate_limited || requested.is_some(),
        });
    }
    let mut length = 0usize;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("forge response body failed"))?
    {
        length = length.saturating_add(chunk.len());
        ensure!(length <= 65536, "forge response exceeds 64 KiB");
    }
    Ok(Delivery::Accepted)
}

pub async fn process_one(state: &AppState) -> Result<bool> {
    let _dispatcher = state.status_dispatch.lock().await;
    let now = database::now();
    let Some(row) = forge_status::Entity::find()
        .filter(forge_status::Column::Status.eq("pending"))
        .filter(forge_status::Column::NextAttemptAt.lte(now))
        .filter(
            forge_status::Column::ThrottleKey.not_in_subquery(
                Query::select()
                    .column(forge_cooldown::Column::Id)
                    .from(forge_cooldown::Entity)
                    .and_where(Expr::col(forge_cooldown::Column::Until).gt(now))
                    .to_owned(),
            ),
        )
        .order_by_asc(forge_status::Column::NextAttemptAt)
        .order_by_asc(forge_status::Column::Id)
        .one(&state.db)
        .await?
    else {
        return Ok(false);
    };
    let result = post(state, &row)
        .await
        .unwrap_or_else(|error| Delivery::Retry {
            error: format!("{error:#}").chars().take(512).collect(),
            delay: 0,
            cooldown: false,
        });
    let tx = state.db.begin().await?;
    let mut update = forge_status::Entity::update_many().col_expr(
        forge_status::Column::Attempts,
        Expr::value(row.attempts.saturating_add(1)),
    );
    match result {
        Delivery::Accepted => {
            update = update
                .col_expr(forge_status::Column::Status, Expr::value("delivered"))
                .col_expr(
                    forge_status::Column::Acknowledged,
                    Expr::value(row.generation),
                )
                .col_expr(
                    forge_status::Column::LastError,
                    Expr::value(Option::<String>::None),
                );
        }
        Delivery::Discarded => {
            update = update
                .col_expr(forge_status::Column::Status, Expr::value("discarded"))
                .col_expr(
                    forge_status::Column::LastError,
                    Expr::value("forge configuration or repository source changed"),
                );
        }
        Delivery::Retry {
            error,
            delay,
            cooldown,
        } => {
            tracing::warn!(provider = %row.provider, run = %row.run_id, %error, "forge status delivery failed");
            let next = database::now() + delay.max(1000 * (1_i64 << row.attempts.clamp(0, 8)));
            if cooldown {
                forge_cooldown::Entity::insert(forge_cooldown::ActiveModel {
                    id: Set(row.throttle_key.clone()),
                    until: Set(next),
                })
                .on_conflict(
                    OnConflict::column(forge_cooldown::Column::Id)
                        .update_column(forge_cooldown::Column::Until)
                        .to_owned(),
                )
                .exec(&tx)
                .await?;
            }
            update = update
                .col_expr(forge_status::Column::NextAttemptAt, Expr::value(next))
                .col_expr(forge_status::Column::LastError, Expr::value(error));
        }
    }
    update
        .filter(forge_status::Column::Id.eq(&row.id))
        .filter(forge_status::Column::Generation.eq(row.generation))
        .exec(&tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

pub async fn run_loop(state: AppState, mut stopped: watch::Receiver<bool>) {
    loop {
        tokio::select! {
            _ = stopped.changed() => break,
            result = process_one(&state) => { if let Err(error) = result { tracing::error!(%error, "processing forge status"); } }
        }
        tokio::select! { _ = stopped.changed() => break, _ = tokio::time::sleep(Duration::from_millis(250)) => {} }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_delays_accept_dates_and_rate_resets_and_have_a_finite_cap() -> Result<()> {
        let mut headers = reqwest::header::HeaderMap::new();
        assert_eq!(delay(&headers), None);
        headers.insert("retry-after", "120".parse()?);
        assert_eq!(delay(&headers), Some(120000));
        headers.insert("retry-after", "18446744073709551615".parse()?);
        assert_eq!(delay(&headers), Some(86400000));
        let future = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(60));
        headers.insert("retry-after", future.parse()?);
        assert!((58000..=60000).contains(&delay(&headers).unwrap()));
        headers.insert("retry-after", "invalid".parse()?);
        assert_eq!(delay(&headers), None);
        headers.insert("x-ratelimit-remaining", "0".parse()?);
        headers.insert(
            "x-ratelimit-reset",
            (database::now() / 1000 + 90).to_string().parse()?,
        );
        assert!((88000..=90000).contains(&delay(&headers).unwrap()));
        headers.insert("retry-after", "120".parse()?);
        assert_eq!(delay(&headers), Some(120000));
        Ok(())
    }
}
