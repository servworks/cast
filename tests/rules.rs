use anyhow::Result;
use cast::server::core::{
    repo_config::RepoConfig,
    triggers::{Mode, TriggerRules},
};
use cast::server::{
    AppState,
    config::Config,
    database::{
        self,
        entities::{repo, run},
    },
    rules,
};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};

async fn git(path: &std::path::Path, args: &[&str]) -> Result<String> {
    let output = cast::server::core::git::Git::default()
        .command()
        .arg("-C")
        .arg(path)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .await?;
    anyhow::ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().into())
}

async fn commit(path: &std::path::Path, file: &str, contents: &str) -> Result<String> {
    std::fs::write(path.join(file), contents)?;
    git(path, &["add", "-A"]).await?;
    git(path, &["commit", "-qm", "test:fixture change"]).await?;
    git(path, &["rev-parse", "HEAD"]).await
}

async fn fixture() -> Result<(tempfile::TempDir, std::path::PathBuf, AppState, repo::Model)> {
    let root = tempfile::tempdir()?;
    let source = root.path().join("origin");
    std::fs::create_dir_all(&source)?;
    git(&source, &["init", "-qb", "main"]).await?;
    commit(&source, "flake.nix", "{ outputs = _: {}; }").await?;
    let mut config = Config::default();
    config.state.path = root.path().join("state");
    config.database.url = "sqlite::memory:".into();
    if let Ok(base) = std::env::var("CAST_TEST_FORGE_POSTGRES") {
        use sea_orm::{ConnectionTrait, Database, Statement};
        let db = Database::connect(&base).await?;
        let schema = format!("rules_test_{}", uuid::Uuid::new_v4().simple());
        db.execute(Statement::from_string(
            db.get_database_backend(),
            format!("CREATE SCHEMA {schema}"),
        ))
        .await?;
        db.close().await?;
        let mut url = url::Url::parse(&base)?;
        url.query_pairs_mut()
            .append_pair("options", &format!("-c search_path={schema}"));
        config.database.url = url.into();
    }
    config.build.gc_roots = root.path().join("roots");
    let state = AppState::new(config).await?;
    let repository = database::add_repo(
        &state.db,
        cast::server::core::api::AddRepo {
            url: url::Url::from_directory_path(&source).unwrap().into(),
            owner: "team".into(),
            name: "project".into(),
            default_branch: "main".into(),
            poll_interval: 60,
            credentials_ref: None,
            private: false,
            forge: None,
            description: None,
            default_priority: None,
            build_timeout_secs: None,
            eval_timeout_secs: None,
            max_concurrent_jobs: None,
            retention_run_age_secs: None,
            retention_runs_per_repo: None,
        },
        "fixture",
    )
    .await?;
    Ok((root, source, state, repository))
}

async fn configure(
    state: &AppState,
    repository: &repo::Model,
    trigger: TriggerRules,
) -> Result<()> {
    let mut record = rules::settings(state, repository).await?;
    let mut config = RepoConfig {
        trigger: Some(trigger),
        ..Default::default()
    };
    config.cache.pin = true;
    config.cache.pin_name = "{name}-{system}".into();
    record.config = config.snapshot()?;
    record.source_head = None;
    record.resolved = None;
    rules::save(state, record).await
}

async fn runs(state: &AppState) -> Result<Vec<run::Model>> {
    Ok(run::Entity::find()
        .order_by_asc(run::Column::CreatedAt)
        .all(&state.db)
        .await?)
}

#[tokio::test]
async fn tag_rules_peel_tags_wait_for_merge_and_do_not_rebuild_release_history() -> Result<()> {
    let (_root, source, state, repository) = fixture().await?;
    git(&source, &["tag", "v0.1"]).await?;
    let first = commit(&source, "first", "first release").await?;
    git(&source, &["tag", "-a", "v0.2", "-m", "second release"]).await?;
    configure(
        &state,
        &repository,
        TriggerRules {
            mode: Mode::Tag,
            branches: vec!["main".into()],
            tags_ignore: vec!["*-rc*".into()],
            ..Default::default()
        },
    )
    .await?;
    rules::poll(&state, &repository).await?;
    let initial = runs(&state).await?;
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].commit, first);
    assert_eq!(
        rules::event(&state, &initial[0].id)
            .await?
            .unwrap()
            .tag
            .as_deref(),
        Some("v0.2")
    );
    git(&source, &["checkout", "-qb", "develop"]).await?;
    let next = commit(&source, "next", "tagged before merge").await?;
    git(&source, &["tag", "v0.3"]).await?;
    rules::poll(&state, &repository).await?;
    assert_eq!(runs(&state).await?.len(), 1);
    git(&source, &["checkout", "-q", "main"]).await?;
    git(
        &source,
        &[
            "merge",
            "--no-ff",
            "develop",
            "-m",
            "test:merge tagged release",
        ],
    )
    .await?;
    rules::poll(&state, &repository).await?;
    let all = runs(&state).await?;
    assert_eq!(all.len(), 2);
    assert!(all.iter().any(|run| run.commit == next));
    assert!(all.iter().all(|run| run.status == "queued"));
    assert_ne!(git(&source, &["rev-parse", "HEAD"]).await?, next);
    let manual = rules::manual(&state, &repository).await?;
    assert_eq!(manual.commit, next);
    assert_eq!(manual.event.tag.as_deref(), Some("v0.3"));
    assert_eq!(manual.event.fallback["cache"]["pin"], true);
    commit(&source, "untagged", "not a release").await?;
    git(&source, &["tag", "v0.4-rc1"]).await?;
    rules::poll(&state, &repository).await?;
    rules::poll(&state, &repository).await?;
    assert_eq!(runs(&state).await?.len(), 2);
    git(&source, &["tag", "v0.4"]).await?;
    git(&source, &["tag", "v0.5"]).await?;
    rules::poll(&state, &repository).await?;
    assert_eq!(runs(&state).await?.len(), 4);
    assert!(runs(&state).await?.iter().all(|run| run.status == "queued"));
    Ok(())
}

#[tokio::test]
async fn path_rules_cover_all_unobserved_commits_and_deletions() -> Result<()> {
    let (_root, source, state, repository) = fixture().await?;
    commit(&source, "code.rs", "first").await?;
    configure(
        &state,
        &repository,
        TriggerRules {
            paths: vec!["*.rs".into()],
            ..Default::default()
        },
    )
    .await?;
    rules::poll(&state, &repository).await?;
    assert_eq!(runs(&state).await?.len(), 1);
    commit(&source, "README.md", "docs only").await?;
    rules::poll(&state, &repository).await?;
    assert_eq!(runs(&state).await?.len(), 1);
    commit(&source, "code.rs", "second").await?;
    let head = commit(&source, "README.md", "last commit only docs").await?;
    rules::poll(&state, &repository).await?;
    assert_eq!(runs(&state).await?.len(), 2);
    let latest = run::Entity::find()
        .filter(run::Column::Commit.eq(head))
        .one(&state.db)
        .await?
        .unwrap();
    assert!(
        rules::event(&state, &latest.id)
            .await?
            .unwrap()
            .changed_files
            .contains(&"code.rs".into())
    );
    std::fs::remove_file(source.join("code.rs"))?;
    commit(&source, "README.md", "deleted source").await?;
    rules::poll(&state, &repository).await?;
    assert_eq!(runs(&state).await?.len(), 3);
    configure(
        &state,
        &repository,
        TriggerRules {
            mode: Mode::Manual,
            manual: false,
            ..Default::default()
        },
    )
    .await?;
    assert!(
        rules::manual(&state, &repository)
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("disabled")
    );
    Ok(())
}

#[tokio::test]
async fn push_and_release_events_keep_distinct_history_for_the_same_commit() -> Result<()> {
    let (_root, source, state, repository) = fixture().await?;
    configure(
        &state,
        &repository,
        TriggerRules {
            mode: Mode::PushOrTag,
            ..Default::default()
        },
    )
    .await?;
    git(&source, &["tag", "v1"]).await?;
    rules::poll(&state, &repository).await?;
    let all = runs(&state).await?;
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].commit, all[1].commit);
    let mut kinds = Vec::new();
    for run in &all {
        kinds.push(rules::event(&state, &run.id).await?.unwrap().kind);
    }
    kinds.sort();
    assert_eq!(kinds, ["push", "tag"]);
    rules::poll(&state, &repository).await?;
    assert_eq!(runs(&state).await?.len(), 2);
    commit(&source, "later", "next push").await?;
    rules::poll(&state, &repository).await?;
    for run in runs(&state).await? {
        if rules::event(&state, &run.id).await?.unwrap().kind == "tag" {
            assert_eq!(run.status, "queued");
        }
    }
    Ok(())
}

#[tokio::test]
async fn failed_policy_loads_never_queue_builds_and_keep_the_last_good_rules() -> Result<()> {
    let (_root, source, state, repository) = fixture().await?;
    commit(&source, ".cast.lua", "this is not a usable policy").await?;
    for _ in 0..2 {
        assert!(rules::poll(&state, &repository).await.is_err());
        assert!(runs(&state).await?.is_empty());
        let record = rules::settings(&state, &repository).await?;
        assert!(record.error.is_some() && record.resolved.is_none());
    }
    git(&source, &["rm", "-q", ".cast.lua"]).await?;
    git(&source, &["commit", "-qm", "test:remove policy"]).await?;
    rules::poll(&state, &repository).await?;
    assert_eq!(runs(&state).await?.len(), 1);
    let good = rules::settings(&state, &repository).await?;
    assert!(good.error.is_none() && good.resolved.is_some());
    commit(&source, ".cast.lua", "this is not a usable policy").await?;
    rules::poll(&state, &repository).await?;
    let record = rules::settings(&state, &repository).await?;
    assert_eq!(record.resolved, good.resolved);
    assert_eq!(record.source_head, good.source_head);
    assert!(record.error.unwrap().contains("last good rules"));
    assert_eq!(record.decision, "Queued 1 matching build(s)");
    Ok(())
}

#[tokio::test]
async fn rule_edits_that_keep_tag_patterns_keep_the_tag_baseline() -> Result<()> {
    let (_root, source, state, repository) = fixture().await?;
    let tag_rules = |paths_ignore: Vec<String>| TriggerRules {
        mode: Mode::Tag,
        paths_ignore,
        ..Default::default()
    };
    configure(&state, &repository, tag_rules(Vec::new())).await?;
    git(&source, &["tag", "v0.1"]).await?;
    rules::poll(&state, &repository).await?;
    assert_eq!(runs(&state).await?.len(), 1);
    commit(&source, "second", "second release").await?;
    git(&source, &["tag", "v0.2"]).await?;
    commit(&source, "third", "third release").await?;
    git(&source, &["tag", "v0.3"]).await?;
    configure(&state, &repository, tag_rules(vec!["docs/**".into()])).await?;
    rules::poll(&state, &repository).await?;
    let mut tags = Vec::new();
    for run in runs(&state).await? {
        tags.push(rules::event(&state, &run.id).await?.unwrap().tag.unwrap());
    }
    tags.sort();
    assert_eq!(tags, ["v0.1", "v0.2", "v0.3"]);
    Ok(())
}

#[tokio::test]
async fn oversized_changes_still_build_and_advance_the_baseline() -> Result<()> {
    for filtered in [false, true] {
        let (_root, source, state, repository) = fixture().await?;
        if filtered {
            configure(
                &state,
                &repository,
                TriggerRules {
                    paths: vec!["src/**".into()],
                    ..Default::default()
                },
            )
            .await?;
        }
        let bulk = source.join("bulk");
        std::fs::create_dir_all(&bulk)?;
        for index in 0..25_000 {
            std::fs::write(bulk.join(format!("{index}.txt")), "x")?;
        }
        let head = commit(&source, "marker", "bulk change").await?;
        rules::poll(&state, &repository).await?;
        let all = runs(&state).await?;
        assert_eq!(all.len(), 1, "filtered={filtered}");
        assert_eq!(all[0].commit, head);
        let record = rules::settings(&state, &repository).await?;
        assert_eq!(record.observed["branch:main"], head);
        assert_eq!(
            record.decision.contains("exceeded the listing limit"),
            filtered,
            "{}",
            record.decision
        );
        let event = rules::event(&state, &all[0].id).await?.unwrap();
        assert_eq!(event.changed_incomplete, filtered);
    }
    Ok(())
}

#[tokio::test]
async fn tag_scans_with_many_tags_stay_fast_and_pick_the_newest() -> Result<()> {
    let (_root, source, state, repository) = fixture().await?;
    configure(
        &state,
        &repository,
        TriggerRules {
            mode: Mode::Tag,
            ..Default::default()
        },
    )
    .await?;
    for index in 0..300 {
        git(
            &source,
            &["tag", "-a", "-m", "release", &format!("v1.{index}")],
        )
        .await?;
    }
    let newest = commit(&source, "newest", "newest release").await?;
    git(&source, &["tag", "v2.0"]).await?;
    let started = std::time::Instant::now();
    rules::poll(&state, &repository).await?;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    let all = runs(&state).await?;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].commit, newest);
    assert_eq!(
        rules::event(&state, &all[0].id)
            .await?
            .unwrap()
            .tag
            .as_deref(),
        Some("v2.0")
    );
    Ok(())
}

#[tokio::test]
async fn schedules_fire_once_per_matching_minute_after_first_sight() -> Result<()> {
    let (_root, _source, state, repository) = fixture().await?;
    rules::poll(&state, &repository).await?;
    let first = runs(&state).await?.len();
    let mut record = rules::settings(&state, &repository).await?;
    let mut config = RepoConfig::from_snapshot(record.resolved.clone().unwrap())?;
    config.schedules = Some(vec![cast::server::core::schedule::Schedule {
        name: "hourly".into(),
        cron: "0 * * * *".into(),
    }]);
    config.inputs = Some(vec![cast::server::core::schedule::Input {
        name: "seconds".into(),
        default: Some("600".into()),
        description: String::new(),
    }]);
    record.resolved = Some(config.snapshot()?);
    rules::save(&state, record).await?;
    let hour = 1_794_844_800_000_i64;
    assert_eq!(
        cast::server::schedules::tick(&state, &repository, hour - 30 * 60_000).await?,
        0
    );
    assert_eq!(
        cast::server::schedules::tick(&state, &repository, hour - 60_000).await?,
        0
    );
    assert_eq!(
        cast::server::schedules::tick(&state, &repository, hour + 5 * 60_000).await?,
        1
    );
    assert_eq!(
        cast::server::schedules::tick(&state, &repository, hour + 6 * 60_000).await?,
        0
    );
    let all = runs(&state).await?;
    assert_eq!(all.len(), first + 1);
    let event = rules::event(&state, &all.last().unwrap().id)
        .await?
        .unwrap();
    assert_eq!(event.kind, "schedule");
    assert_eq!(event.schedule.as_deref(), Some("hourly"));
    assert_eq!(event.inputs["seconds"], "600");
    Ok(())
}
