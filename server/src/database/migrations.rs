use sea_orm::{ConnectionTrait, EntityTrait, Schema, TransactionTrait};
use sea_orm_migration::prelude::*;

use super::entities::{
    build_attempt, build_observation, builder, forge_cooldown, forge_status, hook_delivery, job,
    job_eval, job_restart, job_reuse, job_runtime, log, oidc_login, pin_generation,
    publish_payload, publish_queue, repo, repo_settings, root_record, root_snapshot, run,
    run_event, run_manifest, run_policy, setting, system_map, token, web_session,
    worker_capability,
};

pub struct Migrator;

#[cfg(test)]
pub(crate) async fn rollback_before(
    db: &sea_orm::DatabaseConnection,
    name: &str,
) -> Result<(), DbErr> {
    let migrations = Migrator::migrations();
    let index = migrations
        .iter()
        .position(|migration| migration.name() == name)
        .ok_or_else(|| DbErr::Custom(format!("unknown migration {name}")))?;
    Migrator::down(db, Some((migrations.len() - index) as u32)).await
}

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(Initial),
            Box::new(EvalMetadata),
            Box::new(BuildRuntime),
            Box::new(JobRestart),
            Box::new(PublishSnapshots),
            Box::new(RootSnapshots),
            Box::new(ResultReuse),
            Box::new(WebSessions),
            Box::new(OidcLogins),
            Box::new(ForgeDeliveries),
            Box::new(ForgeStatuses),
            Box::new(RepositoryRules),
            Box::new(BuildManifests),
            Box::new(WorkerCapabilities),
            Box::new(BuildAttempts),
        ]
    }
}

struct Initial;

struct BuildAttempts;
impl MigrationName for BuildAttempts {
    fn name(&self) -> &str {
        "m0015_build_attempts"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for BuildAttempts {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = Schema::new(manager.get_connection().get_database_backend());
        let mut attempts = schema.create_table_from_entity(build_attempt::Entity);
        attempts.foreign_key(
            ForeignKey::create()
                .from(build_attempt::Entity, build_attempt::Column::JobId)
                .to(job::Entity, job::Column::Id)
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(attempts).await?;
        let mut observations = schema.create_table_from_entity(build_observation::Entity);
        observations.foreign_key(
            ForeignKey::create()
                .from(
                    build_observation::Entity,
                    build_observation::Column::AttemptId,
                )
                .to(build_attempt::Entity, build_attempt::Column::Id)
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(observations).await?;
        manager
            .create_index(
                Index::create()
                    .name("attempt_job_lookup")
                    .table(build_attempt::Entity)
                    .col(build_attempt::Column::JobId)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("observation_attempt_sequence")
                    .table(build_observation::Entity)
                    .col(build_observation::Column::AttemptId)
                    .col(build_observation::Column::Sequence)
                    .unique()
                    .to_owned(),
            )
            .await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(build_observation::Entity).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(build_attempt::Entity).to_owned())
            .await
    }
}

struct WorkerCapabilities;
impl MigrationName for WorkerCapabilities {
    fn name(&self) -> &str {
        "m0014_worker_capabilities"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for WorkerCapabilities {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = Schema::new(manager.get_connection().get_database_backend());
        let mut table = schema.create_table_from_entity(worker_capability::Entity);
        table.foreign_key(
            ForeignKey::create()
                .from(
                    worker_capability::Entity,
                    worker_capability::Column::BuilderId,
                )
                .to(builder::Entity, builder::Column::Id)
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(table).await?;
        manager
            .create_index(
                Index::create()
                    .name("capability_builder_system_unique")
                    .table(worker_capability::Entity)
                    .col(worker_capability::Column::BuilderId)
                    .col(worker_capability::Column::System)
                    .unique()
                    .to_owned(),
            )
            .await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(worker_capability::Entity).to_owned())
            .await
    }
}

struct BuildManifests;
impl MigrationName for BuildManifests {
    fn name(&self) -> &str {
        "m0013_build_manifests"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for BuildManifests {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = Schema::new(manager.get_connection().get_database_backend());
        let mut table = schema.create_table_from_entity(run_manifest::Entity);
        table.foreign_key(
            ForeignKey::create()
                .from(run_manifest::Entity, run_manifest::Column::RunId)
                .to(run::Entity, run::Column::Id)
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(table).await?;
        manager
            .create_index(
                Index::create()
                    .name("manifest_run_lookup")
                    .table(run_manifest::Entity)
                    .col(run_manifest::Column::RunId)
                    .to_owned(),
            )
            .await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(run_manifest::Entity).to_owned())
            .await
    }
}

struct RepositoryRules;
impl MigrationName for RepositoryRules {
    fn name(&self) -> &str {
        "m0012_repository_rules"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for RepositoryRules {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = Schema::new(manager.get_connection().get_database_backend());
        for (mut table, name, parent) in [
            (
                schema.create_table_from_entity(repo_settings::Entity),
                "repo_settings",
                "repo",
            ),
            (
                schema.create_table_from_entity(run_event::Entity),
                "run_event",
                "run",
            ),
        ] {
            table.foreign_key(
                ForeignKey::create()
                    .from(Alias::new(name), Alias::new("id"))
                    .to(Alias::new(parent), Alias::new("id"))
                    .on_delete(ForeignKeyAction::Cascade),
            );
            manager.create_table(table).await?;
        }
        manager
            .create_index(
                Index::create()
                    .name("run_event_unique")
                    .table(run_event::Entity)
                    .col(run_event::Column::Key)
                    .unique()
                    .to_owned(),
            )
            .await?;
        manager
            .drop_index(
                Index::drop()
                    .name("run_commit_unique")
                    .table(run::Entity)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("run_commit_lookup")
                    .table(run::Entity)
                    .col(run::Column::RepoId)
                    .col(run::Column::Branch)
                    .col(run::Column::Commit)
                    .to_owned(),
            )
            .await?;
        Ok(())
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(run_event::Entity).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(repo_settings::Entity).to_owned())
            .await?;
        manager
            .drop_index(
                Index::drop()
                    .name("run_commit_lookup")
                    .table(run::Entity)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("run_commit_unique")
                    .table(run::Entity)
                    .col(run::Column::RepoId)
                    .col(run::Column::Branch)
                    .col(run::Column::Commit)
                    .unique()
                    .to_owned(),
            )
            .await?;
        Ok(())
    }
}

struct ForgeStatuses;
impl MigrationName for ForgeStatuses {
    fn name(&self) -> &str {
        "m0011_forge_statuses"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for ForgeStatuses {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = Schema::new(manager.get_connection().get_database_backend());
        let mut statuses = schema.create_table_from_entity(forge_status::Entity);
        for (name, column, table) in [
            ("forge_status_repo", forge_status::Column::RepoId, "repo"),
            ("forge_status_run", forge_status::Column::RunId, "run"),
        ] {
            statuses.foreign_key(
                ForeignKey::create()
                    .name(name)
                    .from(forge_status::Entity, column)
                    .to(Alias::new(table), Alias::new("id"))
                    .on_delete(ForeignKeyAction::Cascade),
            );
        }
        manager.create_table(statuses).await?;
        manager
            .create_table(schema.create_table_from_entity(forge_cooldown::Entity))
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("forge_status_due")
                    .table(forge_status::Entity)
                    .col(forge_status::Column::Status)
                    .col(forge_status::Column::NextAttemptAt)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("forge_status_run_lookup")
                    .table(forge_status::Entity)
                    .col(forge_status::Column::RunId)
                    .to_owned(),
            )
            .await?;
        Ok(())
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(forge_status::Entity).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(forge_cooldown::Entity).to_owned())
            .await
    }
}

struct ForgeDeliveries;
impl MigrationName for ForgeDeliveries {
    fn name(&self) -> &str {
        "m0010_forge_deliveries"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for ForgeDeliveries {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = Schema::new(manager.get_connection().get_database_backend());
        manager
            .create_table(schema.create_table_from_entity(hook_delivery::Entity))
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("hook_delivery_due")
                    .table(hook_delivery::Entity)
                    .col(hook_delivery::Column::Status)
                    .col(hook_delivery::Column::NextAttemptAt)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("hook_delivery_received")
                    .table(hook_delivery::Entity)
                    .col(hook_delivery::Column::ReceivedAt)
                    .to_owned(),
            )
            .await?;
        Ok(())
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(hook_delivery::Entity).to_owned())
            .await
    }
}

struct OidcLogins;
impl MigrationName for OidcLogins {
    fn name(&self) -> &str {
        "m0009_oidc_logins"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for OidcLogins {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = Schema::new(manager.get_connection().get_database_backend());
        manager
            .create_table(schema.create_table_from_entity(oidc_login::Entity))
            .await?;
        for (name, column) in [
            ("oidc_login_expiry", oidc_login::Column::ExpiresAt),
            ("oidc_login_browser", oidc_login::Column::BrowserHash),
        ] {
            manager
                .create_index(
                    Index::create()
                        .name(name)
                        .table(oidc_login::Entity)
                        .col(column)
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(oidc_login::Entity).to_owned())
            .await
    }
}

struct WebSessions;
impl MigrationName for WebSessions {
    fn name(&self) -> &str {
        "m0008_web_sessions"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for WebSessions {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = Schema::new(manager.get_connection().get_database_backend());
        manager
            .create_table(schema.create_table_from_entity(web_session::Entity))
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("web_session_expiry")
                    .table(web_session::Entity)
                    .col(web_session::Column::ExpiresAt)
                    .to_owned(),
            )
            .await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(web_session::Entity).to_owned())
            .await
    }
}

struct ResultReuse;
impl MigrationName for ResultReuse {
    fn name(&self) -> &str {
        "m0007_result_reuse"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for ResultReuse {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = Schema::new(manager.get_connection().get_database_backend());
        let mut policy = schema.create_table_from_entity(run_policy::Entity);
        policy.foreign_key(
            ForeignKey::create()
                .name("run_policy_fk")
                .from(run_policy::Entity, run_policy::Column::Id)
                .to(run::Entity, run::Column::Id)
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(policy).await?;
        let mut reuse = schema.create_table_from_entity(job_reuse::Entity);
        reuse.foreign_key(
            ForeignKey::create()
                .name("job_reuse_fk")
                .from(job_reuse::Entity, job_reuse::Column::Id)
                .to(job::Entity, job::Column::Id)
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(reuse).await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(job_reuse::Entity).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(run_policy::Entity).to_owned())
            .await
    }
}

struct RootSnapshots;
impl MigrationName for RootSnapshots {
    fn name(&self) -> &str {
        "m0006_root_snapshots"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for RootSnapshots {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = Schema::new(manager.get_connection().get_database_backend());
        let mut table = schema.create_table_from_entity(root_snapshot::Entity);
        table.foreign_key(
            ForeignKey::create()
                .name("root_snapshot_fk")
                .from(root_snapshot::Entity, root_snapshot::Column::Id)
                .to(root_record::Entity, root_record::Column::Id)
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(table).await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(root_snapshot::Entity).to_owned())
            .await
    }
}

struct PublishSnapshots;
impl MigrationName for PublishSnapshots {
    fn name(&self) -> &str {
        "m0005_publish_snapshots"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for PublishSnapshots {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let transaction = manager.get_connection().begin().await?;
        let manager = SchemaManager::new(&transaction);
        let connection = manager.get_connection();
        let schema = Schema::new(connection.get_database_backend());
        manager
            .rename_table(
                Table::rename()
                    .table(
                        Alias::new("publish_queue"),
                        Alias::new("publish_queue_legacy"),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_table(schema.create_table_from_entity(publish_queue::Entity))
            .await?;
        connection
            .execute_unprepared("INSERT INTO publish_queue SELECT * FROM publish_queue_legacy")
            .await?;
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new("publish_queue_legacy"))
                    .to_owned(),
            )
            .await?;
        for index in [
            Index::create()
                .name("publish_job_lookup")
                .table(publish_queue::Entity)
                .col(publish_queue::Column::JobId)
                .to_owned(),
            Index::create()
                .name("publish_due_lookup")
                .table(publish_queue::Entity)
                .col(publish_queue::Column::Status)
                .col(publish_queue::Column::NextAttemptAt)
                .to_owned(),
        ] {
            manager.create_index(index).await?;
        }
        let mut payload = schema.create_table_from_entity(publish_payload::Entity);
        payload.foreign_key(
            ForeignKey::create()
                .name("publish_payload_fk")
                .from(publish_payload::Entity, publish_payload::Column::Id)
                .to(publish_queue::Entity, publish_queue::Column::Id)
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(payload).await?;
        manager
            .create_table(schema.create_table_from_entity(pin_generation::Entity))
            .await?;
        transaction.commit().await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let transaction = manager.get_connection().begin().await?;
        let manager = SchemaManager::new(&transaction);
        if publish_queue::Entity::find()
            .one(manager.get_connection())
            .await?
            .is_some()
        {
            return Err(DbErr::Custom(
                "cannot downgrade a nonempty publication queue".into(),
            ));
        }
        manager
            .drop_table(Table::drop().table(pin_generation::Entity).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(publish_payload::Entity).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(publish_queue::Entity).to_owned())
            .await?;
        let schema = Schema::new(manager.get_connection().get_database_backend());
        let mut queue = schema.create_table_from_entity(publish_queue::Entity);
        queue.foreign_key(
            ForeignKey::create()
                .name("publish_job_fk")
                .from(publish_queue::Entity, publish_queue::Column::JobId)
                .to(job::Entity, job::Column::Id)
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(queue).await?;
        manager
            .create_index(
                Index::create()
                    .name("publish_job_unique")
                    .table(publish_queue::Entity)
                    .col(publish_queue::Column::JobId)
                    .unique()
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("publish_due_lookup")
                    .table(publish_queue::Entity)
                    .col(publish_queue::Column::Status)
                    .col(publish_queue::Column::NextAttemptAt)
                    .to_owned(),
            )
            .await?;
        transaction.commit().await
    }
}

struct JobRestart;
impl MigrationName for JobRestart {
    fn name(&self) -> &str {
        "m0004_job_restart"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for JobRestart {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = Schema::new(manager.get_connection().get_database_backend());
        let mut table = schema.create_table_from_entity(job_restart::Entity);
        table.foreign_key(
            ForeignKey::create()
                .name("job_restart_fk")
                .from(job_restart::Entity, job_restart::Column::Id)
                .to(job::Entity, job::Column::Id)
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(table).await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(job_restart::Entity).to_owned())
            .await
    }
}

struct BuildRuntime;
impl MigrationName for BuildRuntime {
    fn name(&self) -> &str {
        "m0003_build_runtime"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for BuildRuntime {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = Schema::new(manager.get_connection().get_database_backend());
        let mut table = schema.create_table_from_entity(job_runtime::Entity);
        table.foreign_key(
            ForeignKey::create()
                .name("job_runtime_fk")
                .from(job_runtime::Entity, job_runtime::Column::Id)
                .to(job::Entity, job::Column::Id)
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(table).await?;
        manager
            .create_table(schema.create_table_from_entity(root_record::Entity))
            .await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(root_record::Entity).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(job_runtime::Entity).to_owned())
            .await
    }
}

struct EvalMetadata;

impl MigrationName for EvalMetadata {
    fn name(&self) -> &str {
        "m0002_eval_metadata"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for EvalMetadata {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = Schema::new(manager.get_connection().get_database_backend());
        let mut table = schema.create_table_from_entity(job_eval::Entity);
        table.foreign_key(
            ForeignKey::create()
                .name("job_eval_fk")
                .from(job_eval::Entity, job_eval::Column::Id)
                .to(job::Entity, job::Column::Id)
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(table).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(job_eval::Entity).to_owned())
            .await
    }
}

impl MigrationName for Initial {
    fn name(&self) -> &str {
        "m0001_initial"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Initial {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = Schema::new(manager.get_connection().get_database_backend());
        macro_rules! create {
            ($module:ident) => {
                manager
                    .create_table(schema.create_table_from_entity($module::Entity))
                    .await?;
            };
        }
        create!(repo);
        create!(log);
        create!(builder);
        create!(token);
        create!(setting);
        let mut runs = schema.create_table_from_entity(run::Entity);
        runs.foreign_key(
            ForeignKey::create()
                .name("run_repo_fk")
                .from(run::Entity, run::Column::RepoId)
                .to(repo::Entity, repo::Column::Id)
                .on_delete(ForeignKeyAction::Cascade),
        );
        runs.foreign_key(
            ForeignKey::create()
                .name("run_log_fk")
                .from(run::Entity, run::Column::EvalLogId)
                .to(log::Entity, log::Column::Id)
                .on_delete(ForeignKeyAction::SetNull),
        );
        manager.create_table(runs).await?;
        let mut jobs = schema.create_table_from_entity(job::Entity);
        jobs.foreign_key(
            ForeignKey::create()
                .name("job_run_fk")
                .from(job::Entity, job::Column::RunId)
                .to(run::Entity, run::Column::Id)
                .on_delete(ForeignKeyAction::Cascade),
        );
        jobs.foreign_key(
            ForeignKey::create()
                .name("job_log_fk")
                .from(job::Entity, job::Column::LogId)
                .to(log::Entity, log::Column::Id)
                .on_delete(ForeignKeyAction::SetNull),
        );
        manager.create_table(jobs).await?;
        manager
            .create_index(
                Index::create()
                    .name("builder_name_unique")
                    .table(builder::Entity)
                    .col(builder::Column::Name)
                    .unique()
                    .to_owned(),
            )
            .await?;
        let mut systems = schema.create_table_from_entity(system_map::Entity);
        systems.foreign_key(
            ForeignKey::create()
                .name("system_builder_fk")
                .from(system_map::Entity, system_map::Column::BuilderName)
                .to(builder::Entity, builder::Column::Name)
                .on_delete(ForeignKeyAction::Cascade)
                .on_update(ForeignKeyAction::Cascade),
        );
        manager.create_table(systems).await?;
        let mut queue = schema.create_table_from_entity(publish_queue::Entity);
        queue.foreign_key(
            ForeignKey::create()
                .name("publish_job_fk")
                .from(publish_queue::Entity, publish_queue::Column::JobId)
                .to(job::Entity, job::Column::Id)
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(queue).await?;
        for index in [
            Index::create()
                .name("repo_name_unique")
                .table(repo::Entity)
                .col(repo::Column::Owner)
                .col(repo::Column::Name)
                .unique()
                .to_owned(),
            Index::create()
                .name("run_commit_unique")
                .table(run::Entity)
                .col(run::Column::RepoId)
                .col(run::Column::Branch)
                .col(run::Column::Commit)
                .unique()
                .to_owned(),
            Index::create()
                .name("run_tree_lookup")
                .table(run::Entity)
                .col(run::Column::RepoId)
                .col(run::Column::TreeHash)
                .to_owned(),
            Index::create()
                .name("run_status_lookup")
                .table(run::Entity)
                .col(run::Column::Status)
                .to_owned(),
            Index::create()
                .name("job_attr_unique")
                .table(job::Entity)
                .col(job::Column::RunId)
                .col(job::Column::Attr)
                .unique()
                .to_owned(),
            Index::create()
                .name("job_status_lookup")
                .table(job::Entity)
                .col(job::Column::Status)
                .to_owned(),
            Index::create()
                .name("system_unique")
                .table(system_map::Entity)
                .col(system_map::Column::System)
                .unique()
                .to_owned(),
            Index::create()
                .name("publish_job_unique")
                .table(publish_queue::Entity)
                .col(publish_queue::Column::JobId)
                .unique()
                .to_owned(),
            Index::create()
                .name("publish_due_lookup")
                .table(publish_queue::Entity)
                .col(publish_queue::Column::Status)
                .col(publish_queue::Column::NextAttemptAt)
                .to_owned(),
        ] {
            manager.create_index(index).await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for table in [
            "publish_queue",
            "system_map",
            "job",
            "run",
            "setting",
            "token",
            "builder",
            "log",
            "repo",
        ] {
            manager
                .drop_table(Table::drop().table(Alias::new(table)).to_owned())
                .await?;
        }
        Ok(())
    }
}
