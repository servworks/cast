use std::{
    collections::{BTreeMap, BTreeSet},
    fs::OpenOptions,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use crate::server::core::{
    api::AddRepo,
    builder::{Builder, validate_word},
};
use anyhow::{Context, Result, ensure};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, IsolationLevel, QueryFilter,
    Set, TransactionTrait,
};
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};

use crate::server::database::{
    self,
    entities::{builder, repo, system_map},
};

const FILE_LIMIT: u64 = 8 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyRepo {
    name: String,
    url: String,
    default_branch: String,
    poll_interval: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyBuilders {
    #[serde(deserialize_with = "unique_map")]
    machines: BTreeMap<String, LegacyBuilder>,
    #[serde(deserialize_with = "unique_map")]
    systems: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyBuilder {
    address: String,
    user: String,
    jobs: u32,
    speed: u32,
    features: String,
    #[serde(default, rename = "hostKey")]
    host_key: String,
    #[serde(default = "enabled")]
    enabled: bool,
}

fn enabled() -> bool {
    true
}

fn unique_map<'de, D, V>(deserializer: D) -> std::result::Result<BTreeMap<String, V>, D::Error>
where
    D: Deserializer<'de>,
    V: Deserialize<'de>,
{
    struct Visitor<V>(std::marker::PhantomData<V>);
    impl<'de, V: Deserialize<'de>> serde::de::Visitor<'de> for Visitor<V> {
        type Value = BTreeMap<String, V>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("an object with unique keys")
        }
        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> std::result::Result<Self::Value, M::Error> {
            let mut values = BTreeMap::new();
            while let Some((key, value)) = map.next_entry::<String, V>()? {
                if values.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate object key"));
                }
            }
            Ok(values)
        }
    }
    deserializer.deserialize_map(Visitor(std::marker::PhantomData))
}

#[derive(Deserialize)]
#[serde(transparent)]
struct LegacyRepos(#[serde(deserialize_with = "unique_map")] BTreeMap<String, LegacyRepo>);

#[derive(Serialize)]
pub struct Snapshot {
    repositories: Vec<AddRepo>,
    builders: Vec<Builder>,
    unassigned_systems: BTreeSet<String>,
    warnings: Vec<String>,
}

#[derive(Default, Debug, Serialize, PartialEq)]
pub struct Counts {
    pub repositories: usize,
    pub builders: usize,
    pub systems: usize,
}

#[derive(Default, Debug, Serialize)]
pub struct Report {
    pub inserted: Counts,
    pub unchanged: Counts,
    pub warnings: Vec<String>,
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    ensure!(file.metadata()?.is_file(), "input must be a regular file");
    let mut bytes = Vec::new();
    file.take(FILE_LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= FILE_LIMIT, "input exceeds 8 MiB");
    serde_json::from_slice(&bytes).map_err(|error| {
        anyhow::anyhow!(
            "invalid JSON or snapshot schema in {} at line {}, column {}",
            path.display(),
            error.line(),
            error.column()
        )
    })
}

fn repo_url(value: &str) -> Result<String> {
    ensure!(value.len() <= 4096, "repository URL exceeds 4096 bytes");
    ensure!(
        !value.chars().any(|c| c.is_control() || c.is_whitespace()),
        "repository URL contains whitespace"
    );
    let url = crate::server::core::git::remote_url(value)?;
    ensure!(
        matches!(url.scheme(), "https" | "http" | "ssh" | "git")
            && url.host_str().is_some()
            && url.port() != Some(0)
            && url.path().split('/').any(|part| !part.is_empty())
            && url.query().is_none()
            && url.fragment().is_none(),
        "expected a network Git URL without query or fragment"
    );
    Ok(value.into())
}

impl Snapshot {
    pub fn load(directory: &Path) -> Result<Self> {
        let LegacyRepos(repos) = read_json(&directory.join("repos.json"))?;
        let legacy: LegacyBuilders = read_json(&directory.join("builders.json"))?;
        ensure!(
            repos.len() <= 10_000,
            "at most 10000 repositories can be imported"
        );
        ensure!(
            legacy.machines.len() <= 1000,
            "at most 1000 builders can be imported"
        );
        ensure!(
            legacy.systems.len() <= 10_000,
            "at most 10000 systems can be imported"
        );
        let mut snapshot = Self {
            repositories: vec![],
            builders: vec![],
            unassigned_systems: BTreeSet::new(),
            warnings: vec![
                "Repositories are staged disabled; JSON exports do not contain their runtime enabled state.".into(),
                "History, secrets, forge bindings and the NixOS CI_SEED fallback are not imported.".into(),
            ],
        };
        for (key, legacy) in repos {
            ensure!(key == legacy.name, "repository key differs from its name");
            let (owner, name) = key
                .split_once('/')
                .context("repository name must be owner/name")?;
            let input = AddRepo {
                owner: owner.into(),
                name: name.into(),
                url: repo_url(&legacy.url).context("invalid repository URL")?,
                default_branch: legacy.default_branch,
                poll_interval: legacy.poll_interval,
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
            };
            input
                .validate()
                .with_context(|| format!("repository {key}"))?;
            snapshot.repositories.push(input);
        }
        for (system, name) in &legacy.systems {
            validate_word(system)?;
            if name.is_empty() {
                snapshot.unassigned_systems.insert(system.clone());
            } else {
                ensure!(
                    legacy.machines.contains_key(name),
                    "system {system} refers to an unknown builder"
                );
            }
        }
        for (name, legacy_builder) in legacy.machines {
            let enabled = legacy_builder.enabled && !legacy_builder.host_key.is_empty();
            if legacy_builder.enabled && !enabled {
                snapshot
                    .warnings
                    .push(format!("Builder {name} is disabled: no pinned host key."));
            }
            let features = if legacy_builder.features.is_empty() || legacy_builder.features == "-" {
                BTreeSet::new()
            } else {
                legacy_builder
                    .features
                    .split(',')
                    .map(str::to_string)
                    .collect()
            };
            let input = Builder {
                address: legacy_builder.address,
                user: legacy_builder.user,
                jobs: legacy_builder.jobs,
                speed: legacy_builder.speed,
                features,
                host_key: legacy_builder.host_key,
                enabled,
                systems: legacy
                    .systems
                    .iter()
                    .filter(|(_, on)| **on == name)
                    .map(|(system, _)| system.clone())
                    .collect(),
                name,
            };
            input
                .validate()
                .with_context(|| format!("builder {}", input.name))?;
            snapshot.builders.push(input);
        }
        Ok(snapshot)
    }

    pub async fn apply(&self, db: &DatabaseConnection) -> Result<Report> {
        let tx = db
            .begin_with_config(Some(IsolationLevel::Serializable), None)
            .await?;
        let mut report = Report {
            warnings: self.warnings.clone(),
            ..Default::default()
        };
        for input in &self.repositories {
            let previous = repo::Entity::find()
                .filter(repo::Column::Owner.eq(&input.owner))
                .filter(repo::Column::Name.eq(&input.name))
                .one(&tx)
                .await?;
            if let Some(row) = previous {
                ensure!(
                    row.url == input.url
                        && row.default_branch == input.default_branch
                        && row.poll_interval == input.poll_interval as i64
                        && row.credentials_ref == input.credentials_ref,
                    "repository {}/{} conflicts with existing configuration; nothing imported",
                    input.owner,
                    input.name
                );
                report.unchanged.repositories += 1;
            } else {
                repo::ActiveModel {
                    id: Set(uuid::Uuid::new_v4().to_string()),
                    url: Set(input.url.clone()),
                    owner: Set(input.owner.clone()),
                    name: Set(input.name.clone()),
                    default_branch: Set(input.default_branch.clone()),
                    enabled: Set(false),
                    poll_interval: Set(input.poll_interval as i64),
                    credentials_ref: Set(None),
                    added_by: Set("cast admin:import-state".into()),
                    created_at: Set(database::now()),
                    private: Set(false),
                    forge: Set(None),
                    description: Set(None),
                    default_priority: Set(None),
                    build_timeout_secs: Set(None),
                    eval_timeout_secs: Set(None),
                    max_concurrent_jobs: Set(None),
                    retention_run_age_secs: Set(None),
                    retention_runs_per_repo: Set(None),
                }
                .insert(&tx)
                .await?;
                report.inserted.repositories += 1;
            }
        }
        for input in &self.builders {
            let previous = builder::Entity::find()
                .filter(builder::Column::Name.eq(&input.name))
                .one(&tx)
                .await?;
            if let Some(row) = previous {
                let features: BTreeSet<String> = serde_json::from_value(row.features)?;
                ensure!(
                    row.address == input.address
                        && row.user == input.user
                        && row.jobs == input.jobs as i32
                        && row.speed == input.speed as i32
                        && features == input.features
                        && row.host_key == input.host_key
                        && row.enabled == input.enabled,
                    "builder {} conflicts with existing configuration; nothing imported",
                    input.name
                );
                report.unchanged.builders += 1;
            } else {
                builder::ActiveModel {
                    id: Set(uuid::Uuid::new_v4().to_string()),
                    name: Set(input.name.clone()),
                    address: Set(input.address.clone()),
                    user: Set(input.user.clone()),
                    jobs: Set(input.jobs as i32),
                    speed: Set(input.speed as i32),
                    features: Set(serde_json::to_value(&input.features)?),
                    host_key: Set(input.host_key.clone()),
                    enabled: Set(input.enabled),
                    last_check: Set(None),
                    last_error: Set(None),
                    draining: Set(false),
                }
                .insert(&tx)
                .await?;
                report.inserted.builders += 1;
            }
            for system in &input.systems {
                let previous = system_map::Entity::find()
                    .filter(system_map::Column::System.eq(system))
                    .one(&tx)
                    .await?;
                if let Some(row) = previous {
                    ensure!(
                        row.builder_name == input.name,
                        "system {system} conflicts with existing assignment; nothing imported"
                    );
                    report.unchanged.systems += 1;
                } else {
                    system_map::ActiveModel {
                        id: Set(uuid::Uuid::new_v4().to_string()),
                        system: Set(system.clone()),
                        builder_name: Set(input.name.clone()),
                    }
                    .insert(&tx)
                    .await?;
                    report.inserted.systems += 1;
                }
            }
        }
        for system in &self.unassigned_systems {
            ensure!(
                system_map::Entity::find()
                    .filter(system_map::Column::System.eq(system))
                    .one(&tx)
                    .await?
                    .is_none(),
                "system {system} is unassigned in the snapshot but assigned in the target; nothing imported"
            );
        }
        tx.commit().await?;
        Ok(report)
    }
}
