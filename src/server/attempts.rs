use std::collections::BTreeSet;

use crate::server::core::build::{
    BuildResult,
    observation::{Kind, Observation},
};
use anyhow::{Context, Result, ensure};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set, sea_query::Expr};
use serde_json::{Value, json};

use crate::server::{
    AppState,
    database::{
        self,
        entities::{build_attempt, build_observation},
    },
    workers::VerifiedBuilder,
};

pub async fn begin(
    state: &AppState,
    job: &str,
    log: &str,
    ordinal: i32,
    cached: bool,
) -> Result<String> {
    let id = uuid::Uuid::new_v4().to_string();
    build_attempt::ActiveModel {
        id: Set(id.clone()),
        job_id: Set(job.into()),
        log_id: Set(log.into()),
        ordinal: Set(ordinal),
        mode: Set(if cached { "substitute_only" } else { "build" }.into()),
        status: Set("preparing".into()),
        started_at: Set(database::now()),
        finished_at: Set(None),
        dispatch: Set(Value::Null),
        observations_complete: Set(false),
        error: Set(None),
    }
    .insert(&state.db)
    .await?;
    Ok(id)
}

pub fn evidence(bindings: &[VerifiedBuilder], selected: Option<&str>) -> Result<Value> {
    let candidates = bindings
        .iter()
        .map(|binding| -> Result<Value> {
            let machine = &binding.machine;
            Ok(
                json!({"name":machine.name,"endpoint":machine.url()?.as_str(),
            "jobs":machine.jobs,"features":machine.features,"profile":binding.profile,
            "capabilities":binding.capabilities.iter().map(|row| json!({
                "system":row.system,"generation":row.generation,"fingerprint":row.fingerprint,
                "verified_at":row.verified_at,"request":row.request,
            })).collect::<Vec<_>>()}),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(
        json!({"schema":1,"selected_candidate":selected,"profile_checked_at":selected.map(|_| database::now()),"candidates":candidates}),
    )
}

pub async fn prepared(state: &AppState, id: &str, dispatch: Value) -> Result<()> {
    build_attempt::Entity::update_many()
        .col_expr(build_attempt::Column::Dispatch, Expr::value(dispatch))
        .col_expr(build_attempt::Column::Status, Expr::value("running"))
        .filter(build_attempt::Column::Id.eq(id))
        .exec(&state.db)
        .await?;
    Ok(())
}

fn safe_endpoint(value: &str) -> Option<String> {
    let mut url = url::Url::parse(value).ok()?;
    if !matches!(url.scheme(), "ssh-ng" | "ssh") || url.host_str().is_none() {
        return None;
    }
    url.set_password(None).ok()?;
    url.set_query(None);
    url.set_fragment(None);
    Some(url.to_string())
}

pub async fn observe(
    state: &AppState,
    attempt: &str,
    sequence: i64,
    event: Observation,
    allowed: &BTreeSet<String>,
) -> Result<()> {
    let authorized = event.kind != Kind::UnattributedExecution
        && event
            .endpoint
            .as_ref()
            .is_some_and(|endpoint| allowed.contains(endpoint));
    let endpoint = event.endpoint.as_deref().and_then(safe_endpoint);
    let kind = match event.kind {
        Kind::Dispatch => "dispatch",
        Kind::Execution => "execution",
        Kind::UnattributedExecution => "unattributed_execution",
    };
    build_observation::ActiveModel {
        id: Set(uuid::Uuid::new_v4().to_string()),
        attempt_id: Set(attempt.into()),
        sequence: Set(sequence),
        observed_at: Set(database::now()),
        kind: Set(kind.into()),
        derivation: Set(event.derivation),
        endpoint: Set(endpoint),
        authorized: Set(authorized),
        evidence: Set(json!({
            "source":"nix-json-log-path", "activity":event.activity,"parent":event.parent,
            "dispatch_activity":event.dispatch_activity,
            "attribution":match event.kind {
                Kind::Execution => "unique_active_dispatch_for_derivation",
                Kind::Dispatch => "reported_dispatch",
                Kind::UnattributedExecution => "unattributed",
            },
        })),
    }
    .insert(&state.db)
    .await?;
    ensure!(
        authorized,
        "Nix reported an unauthorized or unattributed build activity; dispatch cancelled"
    );
    Ok(())
}

pub struct Recorder<'a> {
    state: &'a AppState,
    attempt: &'a str,
    allowed: &'a BTreeSet<String>,
    sequence: i64,
}

impl<'a> Recorder<'a> {
    pub fn new(state: &'a AppState, attempt: &'a str, allowed: &'a BTreeSet<String>) -> Self {
        Self {
            state,
            attempt,
            allowed,
            sequence: 0,
        }
    }

    pub async fn record(&mut self, event: Observation) -> Result<()> {
        self.sequence += 1;
        observe(self.state, self.attempt, self.sequence, event, self.allowed).await
    }
}

pub async fn finish(state: &AppState, id: &str, result: &Result<BuildResult>) -> Result<()> {
    let (status, complete, error) = match result {
        Ok(result) if result.status.success() => ("succeeded", result.observations_complete, None),
        Ok(result) => (
            "failed",
            result.observations_complete,
            Some(format!(
                "nix build exited with {}: {}",
                result.status, result.diagnostic
            )),
        ),
        Err(error) => {
            let message = format!("{error:#}");
            (
                if message.contains("cancelled") {
                    "cancelled"
                } else {
                    "failed"
                },
                false,
                Some(message),
            )
        }
    };
    let changed = build_attempt::Entity::update_many()
        .col_expr(build_attempt::Column::Status, Expr::value(status))
        .col_expr(
            build_attempt::Column::FinishedAt,
            Expr::value(database::now()),
        )
        .col_expr(
            build_attempt::Column::ObservationsComplete,
            Expr::value(complete),
        )
        .col_expr(
            build_attempt::Column::Error,
            Expr::value(error.map(|text| text.chars().take(8192).collect::<String>())),
        )
        .filter(build_attempt::Column::Id.eq(id))
        .exec(&state.db)
        .await?;
    ensure!(
        changed.rows_affected == 1,
        "build attempt disappeared before completion"
    );
    Ok(())
}

pub async fn interrupt(state: &AppState, id: &str) -> Result<()> {
    build_attempt::Entity::update_many()
        .col_expr(build_attempt::Column::Status, Expr::value("interrupted"))
        .col_expr(
            build_attempt::Column::FinishedAt,
            Expr::value(database::now()),
        )
        .col_expr(
            build_attempt::Column::Error,
            Expr::value("build attempt interrupted by server shutdown; the job was requeued"),
        )
        .filter(build_attempt::Column::Id.eq(id))
        .exec(&state.db)
        .await?;
    Ok(())
}

pub async fn interruptions(state: &AppState, job: &str) -> Result<u64> {
    use sea_orm::PaginatorTrait;
    Ok(build_attempt::Entity::find()
        .filter(build_attempt::Column::JobId.eq(job))
        .filter(build_attempt::Column::Status.eq("interrupted"))
        .count(&state.db)
        .await?)
}

pub async fn recover(state: &AppState) -> Result<()> {
    build_attempt::Entity::update_many()
        .col_expr(build_attempt::Column::Status, Expr::value("interrupted"))
        .col_expr(
            build_attempt::Column::FinishedAt,
            Expr::value(database::now()),
        )
        .col_expr(
            build_attempt::Column::Error,
            Expr::value(
                "build attempt interrupted by server restart; observations may be incomplete",
            ),
        )
        .filter(build_attempt::Column::Status.is_in(["preparing", "running"]))
        .exec(&state.db)
        .await
        .context("recovering build attempts")?;
    Ok(())
}
