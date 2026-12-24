use sea_orm::{ConnectionTrait, TransactionTrait};
use sea_orm_migration::prelude::*;

use super::frozen;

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
            Box::new(RepositoryIsolation),
            Box::new(QueryIndexes),
            Box::new(RunLocks),
            Box::new(JobPolicy),
            Box::new(CiFeed),
            Box::new(ForgeExtraction),
            Box::new(WorkerJobs),
            Box::new(ForgeFree),
            Box::new(SshKeys),
            Box::new(RunPriority),
            Box::new(GenericExec),
            Box::new(PlatformMaturity),
            Box::new(ProvenanceAndWebhooks),
            Box::new(SshKeyParentJti),
            Box::new(TokenParentJtiAndAdmin),
            Box::new(SystemFallbacks),
        ]
    }
}

struct SystemFallbacks;
impl MigrationName for SystemFallbacks {
    fn name(&self) -> &str {
        "m0031_system_fallbacks"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for SystemFallbacks {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let mut table = frozen::system_fallback();
        table.foreign_key(
            ForeignKey::create()
                .name("fallback_builder_fk")
                .from(Alias::new("system_fallback"), Alias::new("builder_name"))
                .to(Alias::new("builder"), Alias::new("name"))
                .on_delete(ForeignKeyAction::Cascade)
                .on_update(ForeignKeyAction::Cascade),
        );
        manager.create_table(table).await?;
        manager
            .create_index(
                Index::create()
                    .name("fallback_system_builder_unique")
                    .table(Alias::new("system_fallback"))
                    .col(Alias::new("system"))
                    .col(Alias::new("builder_name"))
                    .unique()
                    .to_owned(),
            )
            .await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new("system_fallback"))
                    .to_owned(),
            )
            .await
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
        let mut attempts = frozen::build_attempt();
        attempts.foreign_key(
            ForeignKey::create()
                .from(Alias::new("build_attempt"), Alias::new("job_id"))
                .to(Alias::new("job"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(attempts).await?;
        let mut observations = frozen::build_observation();
        observations.foreign_key(
            ForeignKey::create()
                .from(Alias::new("build_observation"), Alias::new("attempt_id"))
                .to(Alias::new("build_attempt"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(observations).await?;
        manager
            .create_index(
                Index::create()
                    .name("attempt_job_lookup")
                    .table(Alias::new("build_attempt"))
                    .col(Alias::new("job_id"))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("observation_attempt_sequence")
                    .table(Alias::new("build_observation"))
                    .col(Alias::new("attempt_id"))
                    .col(Alias::new("sequence"))
                    .unique()
                    .to_owned(),
            )
            .await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new("build_observation"))
                    .to_owned(),
            )
            .await?;
        manager
            .drop_table(Table::drop().table(Alias::new("build_attempt")).to_owned())
            .await
    }
}

/// Renames the delivery queue table together with its two indexes.
async fn rename_queue(manager: &SchemaManager<'_>, from: &str, to: &str) -> Result<(), DbErr> {
    for suffix in ["due", "received"] {
        manager
            .drop_index(
                Index::drop()
                    .name(format!("{from}_{suffix}"))
                    .table(Alias::new(from))
                    .to_owned(),
            )
            .await?;
    }
    manager
        .rename_table(
            Table::rename()
                .table(Alias::new(from), Alias::new(to))
                .to_owned(),
        )
        .await?;
    manager
        .create_index(
            Index::create()
                .name(format!("{to}_due"))
                .table(Alias::new(to))
                .col(Alias::new("status"))
                .col(Alias::new("next_attempt_at"))
                .to_owned(),
        )
        .await?;
    manager
        .create_index(
            Index::create()
                .name(format!("{to}_received"))
                .table(Alias::new(to))
                .col(Alias::new("received_at"))
                .to_owned(),
        )
        .await
}

struct RunPriority;
impl MigrationName for RunPriority {
    fn name(&self) -> &str {
        "m0025_run_priority"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for RunPriority {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE \"run\" ADD COLUMN \"priority\" integer NOT NULL DEFAULT 0",
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("run_queue_priority")
                    .table(Alias::new("run"))
                    .col(Alias::new("status"))
                    .col(Alias::new("priority"))
                    .col(Alias::new("created_at"))
                    .to_owned(),
            )
            .await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_index(
                Index::drop()
                    .name("run_queue_priority")
                    .table(Alias::new("run"))
                    .to_owned(),
            )
            .await?;
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE \"run\" DROP COLUMN \"priority\"")
            .await?;
        Ok(())
    }
}

struct GenericExec;
impl MigrationName for GenericExec {
    fn name(&self) -> &str {
        "m0026_generic_exec"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for GenericExec {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.create_table(frozen::cas_blob()).await?;
        manager
            .create_index(
                Index::create()
                    .name("cas_blob_lru")
                    .table(Alias::new("cas_blob"))
                    .col(Alias::new("last_used_at"))
                    .to_owned(),
            )
            .await?;

        let mut adhoc = frozen::adhoc_run();
        adhoc.foreign_key(
            ForeignKey::create()
                .name("adhoc_run_fk")
                .from(Alias::new("adhoc_run"), Alias::new("id"))
                .to(Alias::new("run"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(adhoc).await?;
        for (name, col) in [
            ("adhoc_run_owner", Alias::new("owner_sub")),
            ("adhoc_run_expiry", Alias::new("expires_at")),
        ] {
            manager
                .create_index(
                    Index::create()
                        .name(name)
                        .table(Alias::new("adhoc_run"))
                        .col(col)
                        .to_owned(),
                )
                .await?;
        }

        manager.create_table(frozen::action_cache()).await?;
        manager
            .create_index(
                Index::create()
                    .name("action_cache_lru")
                    .table(Alias::new("action_cache"))
                    .col(Alias::new("last_hit_at"))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for table in ["action_cache", "adhoc_run", "cas_blob"] {
            manager
                .drop_table(Table::drop().table(Alias::new(table)).to_owned())
                .await?;
        }
        Ok(())
    }
}

struct PlatformMaturity;
impl MigrationName for PlatformMaturity {
    fn name(&self) -> &str {
        "m0027_platform_maturity"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for PlatformMaturity {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for sql in [
            "ALTER TABLE \"repo\" ADD COLUMN \"private\" boolean NOT NULL DEFAULT false",
            "ALTER TABLE \"repo\" ADD COLUMN \"forge\" text",
            "ALTER TABLE \"repo\" ADD COLUMN \"description\" text",
            "ALTER TABLE \"repo\" ADD COLUMN \"default_priority\" integer",
            "ALTER TABLE \"repo\" ADD COLUMN \"build_timeout_secs\" bigint",
            "ALTER TABLE \"repo\" ADD COLUMN \"eval_timeout_secs\" bigint",
            "ALTER TABLE \"repo\" ADD COLUMN \"max_concurrent_jobs\" integer",
            "ALTER TABLE \"repo\" ADD COLUMN \"retention_run_age_secs\" bigint",
            "ALTER TABLE \"repo\" ADD COLUMN \"retention_runs_per_repo\" integer",
            "ALTER TABLE \"builder\" ADD COLUMN \"draining\" boolean NOT NULL DEFAULT false",
            "ALTER TABLE \"secret\" ADD COLUMN \"environment\" text",
            "ALTER TABLE \"secret\" ADD COLUMN \"description\" text",
            "ALTER TABLE \"secret\" ADD COLUMN \"key_id\" text",
            "ALTER TABLE \"run\" ADD COLUMN \"parent_run_id\" text",
            "ALTER TABLE \"run\" ADD COLUMN \"run_number\" integer",
            "ALTER TABLE \"run\" ADD COLUMN \"attempt\" integer NOT NULL DEFAULT 1",
            "ALTER TABLE \"run\" ADD COLUMN \"pr_number\" integer",
        ] {
            db.execute_unprepared(sql).await?;
        }
        manager
            .create_index(
                Index::create()
                    .name("run_parent_lookup")
                    .table(Alias::new("run"))
                    .col(Alias::new("parent_run_id"))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("run_repo_number_lookup")
                    .table(Alias::new("run"))
                    .col(Alias::new("repo_id"))
                    .col(Alias::new("run_number"))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for name in ["run_repo_number_lookup", "run_parent_lookup"] {
            manager
                .drop_index(Index::drop().name(name).table(Alias::new("run")).to_owned())
                .await?;
        }
        let db = manager.get_connection();
        for sql in [
            "ALTER TABLE \"run\" DROP COLUMN \"pr_number\"",
            "ALTER TABLE \"run\" DROP COLUMN \"attempt\"",
            "ALTER TABLE \"run\" DROP COLUMN \"run_number\"",
            "ALTER TABLE \"run\" DROP COLUMN \"parent_run_id\"",
            "ALTER TABLE \"secret\" DROP COLUMN \"key_id\"",
            "ALTER TABLE \"secret\" DROP COLUMN \"description\"",
            "ALTER TABLE \"secret\" DROP COLUMN \"environment\"",
            "ALTER TABLE \"builder\" DROP COLUMN \"draining\"",
            "ALTER TABLE \"repo\" DROP COLUMN \"retention_runs_per_repo\"",
            "ALTER TABLE \"repo\" DROP COLUMN \"retention_run_age_secs\"",
            "ALTER TABLE \"repo\" DROP COLUMN \"max_concurrent_jobs\"",
            "ALTER TABLE \"repo\" DROP COLUMN \"eval_timeout_secs\"",
            "ALTER TABLE \"repo\" DROP COLUMN \"build_timeout_secs\"",
            "ALTER TABLE \"repo\" DROP COLUMN \"default_priority\"",
            "ALTER TABLE \"repo\" DROP COLUMN \"description\"",
            "ALTER TABLE \"repo\" DROP COLUMN \"forge\"",
            "ALTER TABLE \"repo\" DROP COLUMN \"private\"",
        ] {
            db.execute_unprepared(sql).await?;
        }
        Ok(())
    }
}

struct ProvenanceAndWebhooks;
impl MigrationName for ProvenanceAndWebhooks {
    fn name(&self) -> &str {
        "m0028_provenance_and_webhooks"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for ProvenanceAndWebhooks {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let mut prov = frozen::provenance();
        prov.foreign_key(
            ForeignKey::create()
                .name("provenance_job_fk")
                .from(Alias::new("provenance"), Alias::new("job_id"))
                .to(Alias::new("job"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(prov).await?;
        for (name, col) in [
            ("provenance_job_lookup", Alias::new("job_id")),
            ("provenance_run_lookup", Alias::new("run_id")),
        ] {
            manager
                .create_index(
                    Index::create()
                        .name(name)
                        .table(Alias::new("provenance"))
                        .col(col)
                        .to_owned(),
                )
                .await?;
        }

        manager.create_table(frozen::webhook()).await?;
        manager
            .create_index(
                Index::create()
                    .name("webhook_repo_lookup")
                    .table(Alias::new("webhook"))
                    .col(Alias::new("repo_owner"))
                    .col(Alias::new("repo_name"))
                    .to_owned(),
            )
            .await?;

        let mut deliveries = frozen::webhook_delivery();
        deliveries.foreign_key(
            ForeignKey::create()
                .name("webhook_delivery_webhook_fk")
                .from(Alias::new("webhook_delivery"), Alias::new("webhook_id"))
                .to(Alias::new("webhook"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(deliveries).await?;
        manager
            .create_index(
                Index::create()
                    .name("webhook_delivery_webhook_lookup")
                    .table(Alias::new("webhook_delivery"))
                    .col(Alias::new("webhook_id"))
                    .col(Alias::new("created_at"))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for table in ["webhook_delivery", "webhook", "provenance"] {
            manager
                .drop_table(Table::drop().table(Alias::new(table)).to_owned())
                .await?;
        }
        Ok(())
    }
}

struct SshKeyParentJti;
impl MigrationName for SshKeyParentJti {
    fn name(&self) -> &str {
        "m0029_ssh_key_parent_jti"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for SshKeyParentJti {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        if !manager.has_column("ssh_key", "parent_jti").await? {
            db.execute_unprepared("ALTER TABLE \"ssh_key\" ADD COLUMN \"parent_jti\" text")
                .await?;
        }
        if !manager.has_column("ssh_key", "expires_at").await? {
            db.execute_unprepared("ALTER TABLE \"ssh_key\" ADD COLUMN \"expires_at\" bigint")
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        if manager.has_column("ssh_key", "expires_at").await? {
            db.execute_unprepared("ALTER TABLE \"ssh_key\" DROP COLUMN \"expires_at\"")
                .await?;
        }
        if manager.has_column("ssh_key", "parent_jti").await? {
            db.execute_unprepared("ALTER TABLE \"ssh_key\" DROP COLUMN \"parent_jti\"")
                .await?;
        }
        Ok(())
    }
}

struct TokenParentJtiAndAdmin;
impl MigrationName for TokenParentJtiAndAdmin {
    fn name(&self) -> &str {
        "m0030_token_parent_jti_and_admin"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for TokenParentJtiAndAdmin {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        if !manager.has_column("token", "parent_jti").await? {
            db.execute_unprepared("ALTER TABLE \"token\" ADD COLUMN \"parent_jti\" text")
                .await?;
        }
        if !manager.has_column("token", "admin").await? {
            db.execute_unprepared("ALTER TABLE \"token\" ADD COLUMN \"admin\" boolean")
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        if manager.has_column("token", "admin").await? {
            db.execute_unprepared("ALTER TABLE \"token\" DROP COLUMN \"admin\"")
                .await?;
        }
        if manager.has_column("token", "parent_jti").await? {
            db.execute_unprepared("ALTER TABLE \"token\" DROP COLUMN \"parent_jti\"")
                .await?;
        }
        Ok(())
    }
}

struct SshKeys;
impl MigrationName for SshKeys {
    fn name(&self) -> &str {
        "m0024_ssh_keys"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for SshKeys {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.create_table(frozen::ssh_key()).await?;
        manager
            .create_index(
                Index::create()
                    .name("ssh_key_subject_lookup")
                    .table(Alias::new("ssh_key"))
                    .col(Alias::new("subject"))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("ssh_key_fingerprint_unique")
                    .table(Alias::new("ssh_key"))
                    .col(Alias::new("fingerprint"))
                    .unique()
                    .to_owned(),
            )
            .await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(Alias::new("ssh_key")).to_owned())
            .await
    }
}

struct ForgeFree;
impl MigrationName for ForgeFree {
    fn name(&self) -> &str {
        "m0023_forge_free"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for ForgeFree {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("ALTER TABLE \"repo\" DROP COLUMN \"forge\"")
            .await?;
        rename_queue(manager, "hook_delivery", "trigger_delivery").await?;
        db.execute_unprepared("DELETE FROM \"setting\" WHERE \"id\" = 'forge-hook-admission'")
            .await?;
        Ok(())
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        rename_queue(manager, "trigger_delivery", "hook_delivery").await?;
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE \"repo\" ADD COLUMN \"forge\" varchar NOT NULL DEFAULT 'plain'",
            )
            .await?;
        Ok(())
    }
}

struct WorkerJobs;
impl MigrationName for WorkerJobs {
    fn name(&self) -> &str {
        "m0022_worker_jobs"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for WorkerJobs {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let mut table = frozen::worker_jobs();
        table.foreign_key(
            ForeignKey::create()
                .from(Alias::new("worker_jobs"), Alias::new("id"))
                .to(Alias::new("builder"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(table).await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(Alias::new("worker_jobs")).to_owned())
            .await
    }
}

struct ForgeExtraction;
impl MigrationName for ForgeExtraction {
    fn name(&self) -> &str {
        "m0021_forge_extraction"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for ForgeExtraction {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        ForgeStatuses.down(manager).await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        ForgeStatuses.up(manager).await
    }
}

struct CiFeed;
impl MigrationName for CiFeed {
    fn name(&self) -> &str {
        "m0020_ci_feed"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for CiFeed {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let mut context = frozen::run_context();
        context.foreign_key(
            ForeignKey::create()
                .from(Alias::new("run_context"), Alias::new("id"))
                .to(Alias::new("run"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(context).await?;
        let mut feed = frozen::feed();
        feed.foreign_key(
            ForeignKey::create()
                .from(Alias::new("feed"), Alias::new("repo_id"))
                .to(Alias::new("repo"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(feed).await?;
        manager
            .create_index(
                Index::create()
                    .name("feed_created_lookup")
                    .table(Alias::new("feed"))
                    .col(Alias::new("created_at"))
                    .to_owned(),
            )
            .await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for table in ["feed", "run_context"] {
            manager
                .drop_table(Table::drop().table(Alias::new(table)).to_owned())
                .await?;
        }
        Ok(())
    }
}

struct JobPolicy;
impl MigrationName for JobPolicy {
    fn name(&self) -> &str {
        "m0019_job_policy"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for JobPolicy {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let mut secrets = frozen::secret();
        secrets.foreign_key(
            ForeignKey::create()
                .from(Alias::new("secret"), Alias::new("repo_id"))
                .to(Alias::new("repo"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(secrets).await?;
        let mut policy = frozen::worker_policy();
        policy.foreign_key(
            ForeignKey::create()
                .from(Alias::new("worker_policy"), Alias::new("id"))
                .to(Alias::new("builder"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(policy).await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for table in ["worker_policy", "secret"] {
            manager
                .drop_table(Table::drop().table(Alias::new(table)).to_owned())
                .await?;
        }
        Ok(())
    }
}

struct RunLocks;
impl MigrationName for RunLocks {
    fn name(&self) -> &str {
        "m0018_run_locks"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for RunLocks {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let mut table = frozen::run_lock();
        table.foreign_key(
            ForeignKey::create()
                .from(Alias::new("run_lock"), Alias::new("id"))
                .to(Alias::new("run"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(table).await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(Alias::new("run_lock")).to_owned())
            .await
    }
}

struct QueryIndexes;
impl MigrationName for QueryIndexes {
    fn name(&self) -> &str {
        "m0017_query_indexes"
    }
}
const QUERY_INDEXES: [(&str, &str, &[&str]); 3] = [
    ("run_created_lookup", "run", &["created_at"]),
    (
        "run_branch_created_lookup",
        "run",
        &["repo_id", "branch", "created_at"],
    ),
    ("job_run_status_lookup", "job", &["run_id", "status"]),
];
#[async_trait::async_trait]
impl MigrationTrait for QueryIndexes {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for (name, table, columns) in QUERY_INDEXES {
            let mut index = Index::create();
            index.name(name).table(Alias::new(table));
            for column in columns {
                index.col(Alias::new(*column));
            }
            manager.create_index(index.to_owned()).await?;
        }
        Ok(())
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for (name, table, _) in QUERY_INDEXES {
            manager
                .drop_index(Index::drop().name(name).table(Alias::new(table)).to_owned())
                .await?;
        }
        Ok(())
    }
}

struct RepositoryIsolation;
impl MigrationName for RepositoryIsolation {
    fn name(&self) -> &str {
        "m0016_repository_isolation"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for RepositoryIsolation {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for (table, mut statement) in [
            ("pin_owner", frozen::pin_owner()),
            ("repo_cache", frozen::repo_cache()),
        ] {
            let column = if table == "pin_owner" {
                "repo_id"
            } else {
                "id"
            };
            statement.foreign_key(
                ForeignKey::create()
                    .from(Alias::new(table), Alias::new(column))
                    .to(Alias::new("repo"), Alias::new("id"))
                    .on_delete(ForeignKeyAction::Cascade),
            );
            manager.create_table(statement).await?;
        }
        manager
            .create_index(
                Index::create()
                    .name("pin_owner_name_lookup")
                    .table(Alias::new("pin_owner"))
                    .col(Alias::new("name"))
                    .to_owned(),
            )
            .await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for table in ["repo_cache", "pin_owner"] {
            manager
                .drop_table(Table::drop().table(Alias::new(table)).to_owned())
                .await?;
        }
        Ok(())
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
        let mut table = frozen::worker_capability();
        table.foreign_key(
            ForeignKey::create()
                .from(Alias::new("worker_capability"), Alias::new("builder_id"))
                .to(Alias::new("builder"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(table).await?;
        manager
            .create_index(
                Index::create()
                    .name("capability_builder_system_unique")
                    .table(Alias::new("worker_capability"))
                    .col(Alias::new("builder_id"))
                    .col(Alias::new("system"))
                    .unique()
                    .to_owned(),
            )
            .await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new("worker_capability"))
                    .to_owned(),
            )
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
        let mut table = frozen::run_manifest();
        table.foreign_key(
            ForeignKey::create()
                .from(Alias::new("run_manifest"), Alias::new("run_id"))
                .to(Alias::new("run"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(table).await?;
        manager
            .create_index(
                Index::create()
                    .name("manifest_run_lookup")
                    .table(Alias::new("run_manifest"))
                    .col(Alias::new("run_id"))
                    .to_owned(),
            )
            .await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(Alias::new("run_manifest")).to_owned())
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
        for (mut table, name, parent) in [
            (frozen::repo_settings(), "repo_settings", "repo"),
            (frozen::run_event(), "run_event", "run"),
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
                    .table(Alias::new("run_event"))
                    .col(Alias::new("key"))
                    .unique()
                    .to_owned(),
            )
            .await?;
        manager
            .drop_index(
                Index::drop()
                    .name("run_commit_unique")
                    .table(Alias::new("run"))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("run_commit_lookup")
                    .table(Alias::new("run"))
                    .col(Alias::new("repo_id"))
                    .col(Alias::new("branch"))
                    .col(Alias::new("commit"))
                    .to_owned(),
            )
            .await?;
        Ok(())
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(Alias::new("run_event")).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(Alias::new("repo_settings")).to_owned())
            .await?;
        manager
            .drop_index(
                Index::drop()
                    .name("run_commit_lookup")
                    .table(Alias::new("run"))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("run_commit_unique")
                    .table(Alias::new("run"))
                    .col(Alias::new("repo_id"))
                    .col(Alias::new("branch"))
                    .col(Alias::new("commit"))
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
        let mut statuses = frozen::forge_status();
        for (name, column, table) in [
            ("forge_status_repo", Alias::new("repo_id"), "repo"),
            ("forge_status_run", Alias::new("run_id"), "run"),
        ] {
            statuses.foreign_key(
                ForeignKey::create()
                    .name(name)
                    .from(Alias::new("forge_status"), column)
                    .to(Alias::new(table), Alias::new("id"))
                    .on_delete(ForeignKeyAction::Cascade),
            );
        }
        manager.create_table(statuses).await?;
        manager.create_table(frozen::forge_cooldown()).await?;
        manager
            .create_index(
                Index::create()
                    .name("forge_status_due")
                    .table(Alias::new("forge_status"))
                    .col(Alias::new("status"))
                    .col(Alias::new("next_attempt_at"))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("forge_status_run_lookup")
                    .table(Alias::new("forge_status"))
                    .col(Alias::new("run_id"))
                    .to_owned(),
            )
            .await?;
        Ok(())
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(Alias::new("forge_status")).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(Alias::new("forge_cooldown")).to_owned())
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
        manager.create_table(frozen::hook_delivery()).await?;
        manager
            .create_index(
                Index::create()
                    .name("hook_delivery_due")
                    .table(Alias::new("hook_delivery"))
                    .col(Alias::new("status"))
                    .col(Alias::new("next_attempt_at"))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("hook_delivery_received")
                    .table(Alias::new("hook_delivery"))
                    .col(Alias::new("received_at"))
                    .to_owned(),
            )
            .await?;
        Ok(())
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(Alias::new("hook_delivery")).to_owned())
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
        manager.create_table(frozen::oidc_login()).await?;
        for (name, column) in [
            ("oidc_login_expiry", Alias::new("expires_at")),
            ("oidc_login_browser", Alias::new("browser_hash")),
        ] {
            manager
                .create_index(
                    Index::create()
                        .name(name)
                        .table(Alias::new("oidc_login"))
                        .col(column)
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(Alias::new("oidc_login")).to_owned())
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
        manager.create_table(frozen::web_session()).await?;
        manager
            .create_index(
                Index::create()
                    .name("web_session_expiry")
                    .table(Alias::new("web_session"))
                    .col(Alias::new("expires_at"))
                    .to_owned(),
            )
            .await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(Alias::new("web_session")).to_owned())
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
        let mut policy = frozen::run_policy();
        policy.foreign_key(
            ForeignKey::create()
                .name("run_policy_fk")
                .from(Alias::new("run_policy"), Alias::new("id"))
                .to(Alias::new("run"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(policy).await?;
        let mut reuse = frozen::job_reuse();
        reuse.foreign_key(
            ForeignKey::create()
                .name("job_reuse_fk")
                .from(Alias::new("job_reuse"), Alias::new("id"))
                .to(Alias::new("job"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(reuse).await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(Alias::new("job_reuse")).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(Alias::new("run_policy")).to_owned())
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
        let mut table = frozen::root_snapshot();
        table.foreign_key(
            ForeignKey::create()
                .name("root_snapshot_fk")
                .from(Alias::new("root_snapshot"), Alias::new("id"))
                .to(Alias::new("root_record"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(table).await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(Alias::new("root_snapshot")).to_owned())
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
        manager.create_table(frozen::publish_queue()).await?;
        connection
            .execute_unprepared(
                "INSERT INTO publish_queue (id, job_id, target_cache, pin_name, attempts, \
                 last_error, next_attempt_at, status) SELECT id, job_id, target_cache, pin_name, \
                 attempts, last_error, next_attempt_at, status FROM publish_queue_legacy",
            )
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
                .table(Alias::new("publish_queue"))
                .col(Alias::new("job_id"))
                .to_owned(),
            Index::create()
                .name("publish_due_lookup")
                .table(Alias::new("publish_queue"))
                .col(Alias::new("status"))
                .col(Alias::new("next_attempt_at"))
                .to_owned(),
        ] {
            manager.create_index(index).await?;
        }
        let mut payload = frozen::publish_payload();
        payload.foreign_key(
            ForeignKey::create()
                .name("publish_payload_fk")
                .from(Alias::new("publish_payload"), Alias::new("id"))
                .to(Alias::new("publish_queue"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(payload).await?;
        manager.create_table(frozen::pin_generation()).await?;
        transaction.commit().await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let transaction = manager.get_connection().begin().await?;
        let manager = SchemaManager::new(&transaction);
        let connection = manager.get_connection();
        if connection
            .query_one(sea_orm::Statement::from_string(
                connection.get_database_backend(),
                "SELECT 1 FROM publish_queue LIMIT 1",
            ))
            .await?
            .is_some()
        {
            return Err(DbErr::Custom(
                "cannot downgrade a nonempty publication queue".into(),
            ));
        }
        manager
            .drop_table(Table::drop().table(Alias::new("pin_generation")).to_owned())
            .await?;
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new("publish_payload"))
                    .to_owned(),
            )
            .await?;
        manager
            .drop_table(Table::drop().table(Alias::new("publish_queue")).to_owned())
            .await?;
        let mut queue = frozen::publish_queue();
        queue.foreign_key(
            ForeignKey::create()
                .name("publish_job_fk")
                .from(Alias::new("publish_queue"), Alias::new("job_id"))
                .to(Alias::new("job"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(queue).await?;
        manager
            .create_index(
                Index::create()
                    .name("publish_job_unique")
                    .table(Alias::new("publish_queue"))
                    .col(Alias::new("job_id"))
                    .unique()
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("publish_due_lookup")
                    .table(Alias::new("publish_queue"))
                    .col(Alias::new("status"))
                    .col(Alias::new("next_attempt_at"))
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
        let mut table = frozen::job_restart();
        table.foreign_key(
            ForeignKey::create()
                .name("job_restart_fk")
                .from(Alias::new("job_restart"), Alias::new("id"))
                .to(Alias::new("job"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(table).await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(Alias::new("job_restart")).to_owned())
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
        let mut table = frozen::job_runtime();
        table.foreign_key(
            ForeignKey::create()
                .name("job_runtime_fk")
                .from(Alias::new("job_runtime"), Alias::new("id"))
                .to(Alias::new("job"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(table).await?;
        manager.create_table(frozen::root_record()).await
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(Alias::new("root_record")).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(Alias::new("job_runtime")).to_owned())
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
        let mut table = frozen::job_eval();
        table.foreign_key(
            ForeignKey::create()
                .name("job_eval_fk")
                .from(Alias::new("job_eval"), Alias::new("id"))
                .to(Alias::new("job"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(table).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(Alias::new("job_eval")).to_owned())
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
        macro_rules! create {
            ($module:ident) => {
                manager.create_table(frozen::$module()).await?;
            };
        }
        create!(repo);
        create!(log);
        create!(builder);
        create!(token);
        create!(setting);
        let mut runs = frozen::run();
        runs.foreign_key(
            ForeignKey::create()
                .name("run_repo_fk")
                .from(Alias::new("run"), Alias::new("repo_id"))
                .to(Alias::new("repo"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        runs.foreign_key(
            ForeignKey::create()
                .name("run_log_fk")
                .from(Alias::new("run"), Alias::new("eval_log_id"))
                .to(Alias::new("log"), Alias::new("id"))
                .on_delete(ForeignKeyAction::SetNull),
        );
        manager.create_table(runs).await?;
        let mut jobs = frozen::job();
        jobs.foreign_key(
            ForeignKey::create()
                .name("job_run_fk")
                .from(Alias::new("job"), Alias::new("run_id"))
                .to(Alias::new("run"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        jobs.foreign_key(
            ForeignKey::create()
                .name("job_log_fk")
                .from(Alias::new("job"), Alias::new("log_id"))
                .to(Alias::new("log"), Alias::new("id"))
                .on_delete(ForeignKeyAction::SetNull),
        );
        manager.create_table(jobs).await?;
        manager
            .create_index(
                Index::create()
                    .name("builder_name_unique")
                    .table(Alias::new("builder"))
                    .col(Alias::new("name"))
                    .unique()
                    .to_owned(),
            )
            .await?;
        let mut systems = frozen::system_map();
        systems.foreign_key(
            ForeignKey::create()
                .name("system_builder_fk")
                .from(Alias::new("system_map"), Alias::new("builder_name"))
                .to(Alias::new("builder"), Alias::new("name"))
                .on_delete(ForeignKeyAction::Cascade)
                .on_update(ForeignKeyAction::Cascade),
        );
        manager.create_table(systems).await?;
        let mut queue = frozen::publish_queue();
        queue.foreign_key(
            ForeignKey::create()
                .name("publish_job_fk")
                .from(Alias::new("publish_queue"), Alias::new("job_id"))
                .to(Alias::new("job"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        );
        manager.create_table(queue).await?;
        for index in [
            Index::create()
                .name("repo_name_unique")
                .table(Alias::new("repo"))
                .col(Alias::new("owner"))
                .col(Alias::new("name"))
                .unique()
                .to_owned(),
            Index::create()
                .name("run_commit_unique")
                .table(Alias::new("run"))
                .col(Alias::new("repo_id"))
                .col(Alias::new("branch"))
                .col(Alias::new("commit"))
                .unique()
                .to_owned(),
            Index::create()
                .name("run_tree_lookup")
                .table(Alias::new("run"))
                .col(Alias::new("repo_id"))
                .col(Alias::new("tree_hash"))
                .to_owned(),
            Index::create()
                .name("run_status_lookup")
                .table(Alias::new("run"))
                .col(Alias::new("status"))
                .to_owned(),
            Index::create()
                .name("job_attr_unique")
                .table(Alias::new("job"))
                .col(Alias::new("run_id"))
                .col(Alias::new("attr"))
                .unique()
                .to_owned(),
            Index::create()
                .name("job_status_lookup")
                .table(Alias::new("job"))
                .col(Alias::new("status"))
                .to_owned(),
            Index::create()
                .name("system_unique")
                .table(Alias::new("system_map"))
                .col(Alias::new("system"))
                .unique()
                .to_owned(),
            Index::create()
                .name("publish_job_unique")
                .table(Alias::new("publish_queue"))
                .col(Alias::new("job_id"))
                .unique()
                .to_owned(),
            Index::create()
                .name("publish_due_lookup")
                .table(Alias::new("publish_queue"))
                .col(Alias::new("status"))
                .col(Alias::new("next_attempt_at"))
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
