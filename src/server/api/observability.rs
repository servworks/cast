//! Live queue inspection and build analytics HTTP endpoints.

use std::collections::{BTreeMap, HashMap, HashSet};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::get,
};
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder};
use serde::Deserialize;
use serde_json::{Value, json};

use super::ApiError;
use crate::server::{
    AppState,
    access::Identity,
    database::{
        self,
        entities::{action_cache, builder, job, job_reuse, publish_queue, repo, run, system_map},
    },
};

const DAY_MS: i64 = 86_400_000;

/// Registers live queue and analytics endpoints.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/queues", get(queues))
        .route("/api/v1/analytics/overview", get(analytics_overview))
        .route(
            "/api/v1/analytics/repos/{owner}/{name}",
            get(analytics_repo),
        )
        .route(
            "/api/v1/analytics/repos/{owner}/{name}/{*rest}",
            get(analytics_nested_repo),
        )
}

async fn queues(
    State(state): State<AppState>,
    identity: Identity,
) -> Result<Json<Value>, ApiError> {
    let repos: HashMap<String, repo::Model> = repo::Entity::find()
        .filter(repo::Column::Id.ne(super::exec::ADHOC_REPO_ID))
        .all(&state.reader)
        .await?
        .into_iter()
        .map(|r| (r.id.clone(), r))
        .collect();

    let active_runs = run::Entity::find()
        .filter(run::Column::RepoId.ne(super::exec::ADHOC_REPO_ID))
        .filter(run::Column::Status.is_in(["queued", "evaluating", "building"]))
        .order_by_desc(run::Column::Priority)
        .order_by_asc(run::Column::CreatedAt)
        .all(&state.reader)
        .await?;

    let mut run_map: HashMap<String, &run::Model> = HashMap::new();
    let mut visible_run_ids = HashSet::new();
    let mut eval_items = Vec::new();
    for r in &active_runs {
        if let Some(repository) = repos.get(&r.repo_id) {
            if !super::can_read_repo(&identity, repository) {
                continue;
            }
            visible_run_ids.insert(r.id.clone());
            run_map.insert(r.id.clone(), r);
            if matches!(r.status.as_str(), "queued" | "evaluating") {
                eval_items.push(json!({
                    "id": r.id,
                    "repo": format!("{}/{}", repository.owner, repository.name),
                    "branch": r.branch,
                    "commit": r.commit,
                    "status": r.status,
                    "priority": r.priority,
                    "created_at": r.created_at,
                    "started_at": r.started_at,
                }));
            }
        }
    }

    let active_jobs = job::Entity::find()
        .filter(job::Column::Status.is_in(["queued", "building"]))
        .order_by_asc(job::Column::StartedAt)
        .order_by_asc(job::Column::Id)
        .all(&state.reader)
        .await?;

    let mut active_by_builder: HashMap<String, usize> = HashMap::new();
    let mut build_items = Vec::new();
    let mut build_queued = 0usize;
    let mut build_running = 0usize;
    for j in &active_jobs {
        if j.status == "building"
            && let Some(b) = &j.builder
        {
            *active_by_builder.entry(b.clone()).or_default() += 1;
        }
        if !visible_run_ids.contains(&j.run_id) {
            continue;
        }
        if j.status == "queued" {
            build_queued += 1;
        } else {
            build_running += 1;
        }
        let parent = run_map.get(&j.run_id).copied();
        let repo_name = parent
            .and_then(|r| repos.get(&r.repo_id))
            .map(|r| format!("{}/{}", r.owner, r.name));
        build_items.push(json!({
            "id": j.id,
            "run_id": j.run_id,
            "repo": repo_name,
            "attr": j.attr,
            "system": j.system,
            "status": j.status,
            "builder": j.builder,
            "priority": parent.map(|r| r.priority).unwrap_or(0),
            "started_at": j.started_at,
        }));
    }

    let pub_rows = publish_queue::Entity::find()
        .filter(publish_queue::Column::Status.is_in([
            "queued",
            "uploading",
            "post-build",
            "failed",
        ]))
        .order_by_asc(publish_queue::Column::NextAttemptAt)
        .all(&state.reader)
        .await?;
    let pub_job_ids: Vec<String> = pub_rows.iter().map(|p| p.job_id.clone()).collect();
    let pub_jobs: HashMap<String, job::Model> = if pub_job_ids.is_empty() {
        HashMap::new()
    } else {
        job::Entity::find()
            .filter(job::Column::Id.is_in(pub_job_ids))
            .all(&state.reader)
            .await?
            .into_iter()
            .map(|j| (j.id.clone(), j))
            .collect()
    };
    let pub_run_ids: Vec<String> = pub_jobs.values().map(|j| j.run_id.clone()).collect();
    let pub_runs: HashMap<String, run::Model> = if pub_run_ids.is_empty() {
        HashMap::new()
    } else {
        run::Entity::find()
            .filter(run::Column::Id.is_in(pub_run_ids))
            .all(&state.reader)
            .await?
            .into_iter()
            .map(|r| (r.id.clone(), r))
            .collect()
    };
    let mut pub_items = Vec::new();
    let mut pub_pending = 0usize;
    let mut pub_failed = 0usize;
    for row in pub_rows {
        let pub_job = pub_jobs.get(&row.job_id);
        let pub_run = pub_job.and_then(|j| pub_runs.get(&j.run_id));
        let pub_repo = pub_run.and_then(|r| repos.get(&r.repo_id));
        let visible = pub_repo.is_none_or(|r| super::can_read_repo(&identity, r));
        if !visible {
            continue;
        }
        if row.status == "failed" {
            pub_failed += 1;
        } else {
            pub_pending += 1;
        }
        pub_items.push(json!({
            "id": row.id,
            "job_id": row.job_id,
            "run_id": pub_job.map(|j| j.run_id.as_str()),
            "repo": pub_repo.map(|r| format!("{}/{}", r.owner, r.name)),
            "attr": pub_job.map(|j| j.attr.as_str()),
            "target_cache": row.target_cache,
            "pin_name": row.pin_name,
            "status": row.status,
            "attempts": row.attempts,
            "last_error": row.last_error,
            "next_attempt_at": row.next_attempt_at,
        }));
    }

    let hidden = identity.hides_infrastructure(&state);
    let systems_all = system_map::Entity::find()
        .order_by_asc(system_map::Column::System)
        .all(&state.reader)
        .await?;
    let mut sys_by_builder: HashMap<String, Vec<String>> = HashMap::new();
    for sm in systems_all {
        sys_by_builder
            .entry(sm.builder_name)
            .or_default()
            .push(sm.system);
    }
    let builder_rows = builder::Entity::find()
        .order_by_asc(builder::Column::Name)
        .all(&state.reader)
        .await?;
    let builders_summary: Vec<Value> = builder_rows
        .into_iter()
        .map(|b| {
            let max_jobs = b.jobs.max(0) as usize;
            let active_jobs = active_by_builder.get(&b.name).copied().unwrap_or(0);
            let free_slots = if b.enabled && !b.draining {
                max_jobs.saturating_sub(active_jobs)
            } else {
                0
            };
            let reachable = b.last_check.is_some() && b.last_error.is_none();
            let systems = sys_by_builder.remove(&b.name).unwrap_or_default();
            json!({
                "name": b.name,
                "systems": systems,
                "enabled": b.enabled,
                "draining": b.draining,
                "max_jobs": max_jobs,
                "active_jobs": active_jobs,
                "free_slots": free_slots,
                "last_check": b.last_check,
                "last_error": if hidden { None } else { b.last_error },
                "reachable": reachable,
            })
        })
        .collect();

    Ok(Json(json!({
        "eval_queue": {
            "count": eval_items.len(),
            "items": eval_items,
        },
        "build_queue": {
            "count": build_items.len(),
            "queued": build_queued,
            "building": build_running,
            "items": build_items,
        },
        "publish_queue": {
            "count": pub_items.len(),
            "pending": pub_pending,
            "failed": pub_failed,
            "items": pub_items,
        },
        "builders": builders_summary,
    })))
}

#[derive(Default, Deserialize)]
struct AnalyticsQuery {
    #[serde(default)]
    days: Option<u64>,
}

async fn analytics_overview(
    State(state): State<AppState>,
    identity: Identity,
    Query(query): Query<AnalyticsQuery>,
) -> Result<Json<Value>, ApiError> {
    let days = query.days.unwrap_or(30).clamp(1, 365);
    let visible_repos: Vec<repo::Model> = repo::Entity::find()
        .filter(repo::Column::Id.ne(super::exec::ADHOC_REPO_ID))
        .all(&state.reader)
        .await?
        .into_iter()
        .filter(|r| super::can_read_repo(&identity, r))
        .collect();
    Ok(Json(
        compute_analytics(&state, None, &visible_repos, days).await?,
    ))
}

async fn analytics_repo(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name)): Path<(String, String)>,
    Query(query): Query<AnalyticsQuery>,
) -> Result<Json<Value>, ApiError> {
    analytics_repo_inner(&state, &identity, &owner, &name, query).await
}

async fn analytics_nested_repo(
    State(state): State<AppState>,
    identity: Identity,
    Path((owner, name, rest)): Path<(String, String, String)>,
    Query(query): Query<AnalyticsQuery>,
) -> Result<Json<Value>, ApiError> {
    let trimmed = rest.trim_matches('/');
    let full = if trimmed.is_empty() {
        format!("{owner}/{name}")
    } else {
        format!("{owner}/{name}/{trimmed}")
    };
    let (repo_owner, repo_name) = full.rsplit_once('/').ok_or(ApiError::NotFound)?;
    analytics_repo_inner(&state, &identity, repo_owner, repo_name, query).await
}

async fn analytics_repo_inner(
    state: &AppState,
    identity: &Identity,
    owner: &str,
    name: &str,
    query: AnalyticsQuery,
) -> Result<Json<Value>, ApiError> {
    if owner == super::exec::ADHOC_REPO_OWNER {
        return Err(ApiError::NotFound);
    }
    let repository = database::find_repo(&state.reader, owner, name)
        .await?
        .ok_or(ApiError::NotFound)?;
    if repository.id == super::exec::ADHOC_REPO_ID {
        return Err(ApiError::NotFound);
    }
    super::require_repo_read(identity, &repository)?;
    let days = query.days.unwrap_or(30).clamp(1, 365);
    let scope = format!("{}/{}", repository.owner, repository.name);
    Ok(Json(
        compute_analytics(state, Some(&scope), &[repository], days).await?,
    ))
}

/// Converts a UTC Unix timestamp in milliseconds to `YYYY-MM-DD`.
fn utc_date_from_ms(ms: i64) -> String {
    let days = ms.div_euclid(DAY_MS);
    // Howard Hinnant civil-from-days algorithm (days since 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}")
}

/// Computes percentile from a sorted ascending slice using nearest-rank interpolation.
pub(crate) fn percentile(sorted: &[i64], pct: f64) -> Option<i64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = ((pct / 100.0) * (sorted.len() as f64)).ceil() as usize;
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    Some(sorted[idx])
}

async fn compute_analytics(
    state: &AppState,
    repo_scope: Option<&str>,
    repos: &[repo::Model],
    days: u64,
) -> Result<Value, ApiError> {
    let now = database::now();
    let cutoff = now.saturating_sub((days as i64).saturating_mul(DAY_MS));
    let repo_names: HashMap<String, String> = repos
        .iter()
        .map(|r| (r.id.clone(), format!("{}/{}", r.owner, r.name)))
        .collect();
    let repo_ids: Vec<String> = repos.iter().map(|r| r.id.clone()).collect();

    let runs = if repo_ids.is_empty() {
        Vec::new()
    } else {
        run::Entity::find()
            .filter(run::Column::RepoId.is_in(repo_ids))
            .filter(run::Column::CreatedAt.gte(cutoff))
            .order_by_asc(run::Column::CreatedAt)
            .order_by_asc(run::Column::Id)
            .all(&state.reader)
            .await?
    };

    let mut runs_succeeded = 0usize;
    let mut runs_failed = 0usize;
    let mut runs_cancelled = 0usize;
    let mut daily: BTreeMap<String, (usize, usize, usize, usize)> = BTreeMap::new();
    let mut run_by_id: HashMap<String, &run::Model> = HashMap::new();
    for r in &runs {
        run_by_id.insert(r.id.clone(), r);
        let entry = daily.entry(utc_date_from_ms(r.created_at)).or_default();
        entry.0 += 1;
        match r.status.as_str() {
            "succeeded" => {
                runs_succeeded += 1;
                entry.1 += 1;
            }
            "failed" => {
                runs_failed += 1;
                entry.2 += 1;
            }
            "cancelled" => {
                runs_cancelled += 1;
                entry.3 += 1;
            }
            _ => {}
        }
    }

    let run_ids: Vec<String> = runs.iter().map(|r| r.id.clone()).collect();
    let jobs = if run_ids.is_empty() {
        Vec::new()
    } else {
        job::Entity::find()
            .filter(job::Column::RunId.is_in(run_ids))
            .all(&state.reader)
            .await?
    };
    let job_ids: Vec<String> = jobs.iter().map(|j| j.id.clone()).collect();
    let reused_ids: HashSet<String> = if job_ids.is_empty() {
        HashSet::new()
    } else {
        job_reuse::Entity::find()
            .filter(job_reuse::Column::Id.is_in(job_ids))
            .all(&state.reader)
            .await?
            .into_iter()
            .map(|r| r.id)
            .collect()
    };

    let mut jobs_succeeded = 0usize;
    let mut jobs_cached = 0usize;
    let mut jobs_failed = 0usize;
    let mut jobs_reused = 0usize;
    let mut durations: Vec<i64> = Vec::new();

    #[derive(Default)]
    struct BuilderStat {
        total: usize,
        succeeded: usize,
        failed: usize,
        duration_sum: i64,
        duration_count: usize,
    }
    let mut builder_stats: HashMap<String, BuilderStat> = HashMap::new();

    // Group completed jobs by (repo_id, attr, system) for flakiness analysis.
    struct OutcomeSample {
        created_at: i64,
        commit: String,
        passed: bool,
    }
    let mut flake_groups: HashMap<(String, String, String), Vec<OutcomeSample>> = HashMap::new();

    for j in &jobs {
        let is_cached =
            j.status == "cached" || matches!(j.cache_status.as_str(), "cached" | "local");
        if is_cached {
            jobs_cached += 1;
        }
        if reused_ids.contains(&j.id) {
            jobs_reused += 1;
        }
        match j.status.as_str() {
            "succeeded" => jobs_succeeded += 1,
            "failed" => jobs_failed += 1,
            _ => {}
        }
        let dur = match (j.started_at, j.finished_at) {
            (Some(s), Some(f)) if f >= s => Some(f - s),
            _ => None,
        };
        if let Some(d) = dur {
            durations.push(d);
        }
        if let Some(bname) = &j.builder {
            let st = builder_stats.entry(bname.clone()).or_default();
            st.total += 1;
            match j.status.as_str() {
                "succeeded" | "cached" => st.succeeded += 1,
                "failed" => st.failed += 1,
                _ => {}
            }
            if let Some(d) = dur {
                st.duration_sum = st.duration_sum.saturating_add(d);
                st.duration_count += 1;
            }
        }
        if matches!(j.status.as_str(), "succeeded" | "cached" | "failed")
            && let Some(parent) = run_by_id.get(&j.run_id)
        {
            flake_groups
                .entry((parent.repo_id.clone(), j.attr.clone(), j.system.clone()))
                .or_default()
                .push(OutcomeSample {
                    created_at: parent.created_at,
                    commit: parent.commit.clone(),
                    passed: matches!(j.status.as_str(), "succeeded" | "cached"),
                });
        }
    }

    durations.sort_unstable();
    let avg_ms = if durations.is_empty() {
        None
    } else {
        Some(durations.iter().sum::<i64>() / durations.len() as i64)
    };
    let p50_ms = percentile(&durations, 50.0);
    let p95_ms = percentile(&durations, 95.0);

    let mut flaky_jobs = Vec::new();
    for ((repo_id, attr, system), mut samples) in flake_groups {
        samples.sort_by_key(|s| s.created_at);
        let pass_count = samples.iter().filter(|s| s.passed).count();
        let fail_count = samples.len() - pass_count;
        if pass_count == 0 || fail_count == 0 {
            continue;
        }
        let mut by_commit: HashMap<&str, (bool, bool)> = HashMap::new();
        for s in &samples {
            let flags = by_commit.entry(s.commit.as_str()).or_insert((false, false));
            if s.passed {
                flags.0 = true;
            } else {
                flags.1 = true;
            }
        }
        let same_commit_flips = by_commit.values().filter(|(p, f)| *p && *f).count();
        let mut transitions = 0usize;
        for pair in samples.windows(2) {
            if pair[0].passed != pair[1].passed {
                transitions += 1;
            }
        }
        if same_commit_flips > 0 || transitions >= 2 {
            let total = samples.len();
            let flake_rate = transitions as f64 / (total.saturating_sub(1).max(1)) as f64;
            flaky_jobs.push((
                same_commit_flips,
                transitions,
                attr.clone(),
                json!({
                    "repo": repo_names.get(&repo_id),
                    "attr": attr,
                    "system": system,
                    "pass_count": pass_count,
                    "fail_count": fail_count,
                    "same_commit_flips": same_commit_flips,
                    "status_transitions": transitions,
                    "flake_rate": flake_rate,
                }),
            ));
        }
    }
    flaky_jobs.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
    let flaky_list: Vec<Value> = flaky_jobs.into_iter().map(|(_, _, _, v)| v).collect();

    let action_cache_entries = action_cache::Entity::find().count(&state.reader).await? as usize;
    let action_cache_recent_hits = action_cache::Entity::find()
        .filter(action_cache::Column::LastHitAt.gte(cutoff))
        .count(&state.reader)
        .await? as usize;

    let active_jobs_rows = job::Entity::find()
        .filter(job::Column::Status.eq("building"))
        .all(&state.reader)
        .await?;
    let mut active_by_builder: HashMap<String, usize> = HashMap::new();
    for j in active_jobs_rows {
        if let Some(b) = j.builder {
            *active_by_builder.entry(b).or_default() += 1;
        }
    }
    let builders_all = builder::Entity::find()
        .order_by_asc(builder::Column::Name)
        .all(&state.reader)
        .await?;
    let mut builders_out = Vec::new();
    let mut seen_builders = HashSet::new();
    for b in builders_all {
        seen_builders.insert(b.name.clone());
        let st = builder_stats.remove(&b.name).unwrap_or_default();
        let active = active_by_builder.get(&b.name).copied().unwrap_or(0);
        let max_jobs = b.jobs.max(0) as usize;
        let utilization = if max_jobs > 0 {
            active as f64 / max_jobs as f64
        } else {
            0.0
        };
        builders_out.push(json!({
            "name": b.name,
            "jobs_total": st.total,
            "jobs_succeeded": st.succeeded,
            "jobs_failed": st.failed,
            "avg_duration_ms": (st.duration_count > 0).then(|| st.duration_sum / st.duration_count as i64),
            "active_jobs": active,
            "max_jobs": max_jobs,
            "utilization": utilization,
        }));
    }
    for (name, st) in builder_stats {
        if seen_builders.contains(&name) {
            continue;
        }
        builders_out.push(json!({
            "name": name,
            "jobs_total": st.total,
            "jobs_succeeded": st.succeeded,
            "jobs_failed": st.failed,
            "avg_duration_ms": (st.duration_count > 0).then(|| st.duration_sum / st.duration_count as i64),
            "active_jobs": 0,
            "max_jobs": 0,
            "utilization": 0.0,
        }));
    }

    let daily_trends: Vec<Value> = daily
        .into_iter()
        .map(|(date, (total, succ, fail, canc))| {
            let decided = succ + fail;
            let pass_rate = if decided > 0 {
                succ as f64 / decided as f64
            } else {
                0.0
            };
            json!({
                "date": date,
                "total": total,
                "succeeded": succ,
                "failed": fail,
                "cancelled": canc,
                "pass_rate": pass_rate,
            })
        })
        .collect();

    let total_jobs = jobs.len();
    let nix_cache_hit_rate = if total_jobs > 0 {
        jobs_cached as f64 / total_jobs as f64
    } else {
        0.0
    };
    let reuse_hit_rate = if total_jobs > 0 {
        jobs_reused as f64 / total_jobs as f64
    } else {
        0.0
    };

    Ok(json!({
        "repo": repo_scope,
        "window_days": days,
        "totals": {
            "runs": runs.len(),
            "runs_succeeded": runs_succeeded,
            "runs_failed": runs_failed,
            "runs_cancelled": runs_cancelled,
            "jobs": total_jobs,
            "jobs_succeeded": jobs_succeeded,
            "jobs_cached": jobs_cached,
            "jobs_failed": jobs_failed,
            "jobs_reused": jobs_reused,
        },
        "daily_trends": daily_trends,
        "duration_ms": {
            "count": durations.len(),
            "avg_ms": avg_ms,
            "p50_ms": p50_ms,
            "p95_ms": p95_ms,
            "min_ms": durations.first().copied(),
            "max_ms": durations.last().copied(),
        },
        "cache_hit_rates": {
            "total_jobs": total_jobs,
            "cached_jobs": jobs_cached,
            "reused_jobs": jobs_reused,
            "nix_cache_hit_rate": nix_cache_hit_rate,
            "reuse_hit_rate": reuse_hit_rate,
            "action_cache_entries": action_cache_entries,
            "action_cache_hits": action_cache_recent_hits,
        },
        "flaky_jobs": flaky_list,
        "builders": builders_out,
    }))
}
