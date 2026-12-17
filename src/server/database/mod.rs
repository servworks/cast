pub mod entities;
mod frozen;
pub mod migrations;

use anyhow::Result;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectOptions, Database, DatabaseConnection, EntityTrait,
    QueryFilter, Set, TransactionTrait,
};
use sea_orm_migration::MigratorTrait;

use entities::repo;

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock is before Unix epoch")
        .as_millis() as i64
}

pub async fn connect(url: &str) -> Result<DatabaseConnection> {
    let mut options = ConnectOptions::new(url);
    options
        .max_connections(if url.starts_with("sqlite:") { 1 } else { 10 })
        .sqlx_logging(false)
        .map_sqlx_sqlite_opts(|options| {
            use sea_orm::sqlx::sqlite::{SqliteJournalMode, SqliteSynchronous};
            options
                .journal_mode(SqliteJournalMode::Wal)
                .synchronous(SqliteSynchronous::Normal)
                .busy_timeout(std::time::Duration::from_secs(5))
        });
    let db = Database::connect(options).await?;
    let transaction = db.begin().await?;
    migrations::Migrator::up(&transaction, None).await?;
    transaction.commit().await?;
    Ok(db)
}

/// A read-only pool for pages and listings, so heavy reads never wait for the single
/// SQLite writer; other databases and in-memory SQLite share the writer's pool.
pub async fn reader(url: &str, writer: &DatabaseConnection) -> Result<DatabaseConnection> {
    if !url.starts_with("sqlite:") || url.contains(":memory:") || url.contains("mode=memory") {
        return Ok(writer.clone());
    }
    let mut options = ConnectOptions::new(url);
    options
        .max_connections(4)
        .sqlx_logging(false)
        .map_sqlx_sqlite_opts(|options| {
            options
                .read_only(true)
                .busy_timeout(std::time::Duration::from_secs(5))
        });
    Ok(Database::connect(options).await?)
}

pub async fn add_repo(
    db: &DatabaseConnection,
    input: crate::server::core::api::AddRepo,
    added_by: &str,
) -> Result<repo::Model> {
    input.validate()?;
    Ok(repo::ActiveModel {
        id: Set(uuid::Uuid::new_v4().to_string()),
        url: Set(input.url),
        owner: Set(input.owner),
        name: Set(input.name),
        default_branch: Set(input.default_branch),
        enabled: Set(true),
        poll_interval: Set(input.poll_interval as i64),
        credentials_ref: Set(input.credentials_ref),
        added_by: Set(added_by.into()),
        created_at: Set(now()),
        private: Set(input.private),
        forge: Set(input.forge),
        description: Set(input.description),
        default_priority: Set(input.default_priority),
        build_timeout_secs: Set(input.build_timeout_secs),
        eval_timeout_secs: Set(input.eval_timeout_secs),
        max_concurrent_jobs: Set(input.max_concurrent_jobs),
        retention_run_age_secs: Set(input.retention_run_age_secs),
        retention_runs_per_repo: Set(input.retention_runs_per_repo),
    }
    .insert(db)
    .await?)
}

pub async fn find_repo(
    db: &DatabaseConnection,
    owner: &str,
    name: &str,
) -> Result<Option<repo::Model>> {
    Ok(repo::Entity::find()
        .filter(repo::Column::Owner.eq(owner))
        .filter(repo::Column::Name.eq(name))
        .one(db)
        .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, DbBackend, Statement};

    fn input() -> crate::server::core::api::AddRepo {
        crate::server::core::api::AddRepo {
            url: "https://example.org/team/project.git".into(),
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
        }
    }

    #[tokio::test]
    async fn migration_is_idempotent_and_repo_names_are_unique() -> Result<()> {
        let db = connect("sqlite::memory:").await?;
        migrations::Migrator::up(&db, None).await?;
        let repo = add_repo(&db, input(), "test").await?;
        assert_eq!(
            find_repo(&db, "team", "project").await?.unwrap().id,
            repo.id
        );
        assert!(add_repo(&db, input(), "test").await.is_err());
        let fk = db
            .query_one(Statement::from_string(
                DbBackend::Sqlite,
                "PRAGMA foreign_keys",
            ))
            .await?
            .unwrap();
        assert_eq!(fk.try_get::<i32>("", "foreign_keys")?, 1);
        migrations::Migrator::down(&db, None).await?;
        migrations::Migrator::up(&db, None).await?;
        assert!(find_repo(&db, "team", "project").await?.is_none());
        Ok(())
    }

    async fn schema(db: &DatabaseConnection) -> Result<Vec<(String, String, Option<String>)>> {
        let rows = db
            .query_all(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT type, name, sql FROM sqlite_schema \
                 WHERE name NOT LIKE 'sqlite_%' AND name != 'seaql_migrations' ORDER BY type, name",
            ))
            .await?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    row.try_get("", "type")?,
                    row.try_get("", "name")?,
                    row.try_get("", "sql")?,
                ))
            })
            .collect()
    }

    #[tokio::test]
    async fn every_migration_rolls_back_and_reapplies_to_the_same_schema() -> Result<()> {
        use sea_orm_migration::MigratorTrait;
        let fresh = schema(&connect("sqlite::memory:").await?).await?;
        for migration in migrations::Migrator::migrations() {
            let db = connect("sqlite::memory:").await?;
            migrations::rollback_before(&db, migration.name()).await?;
            migrations::Migrator::up(&db, None).await?;
            assert_eq!(schema(&db).await?, fresh, "{}", migration.name());
        }
        Ok(())
    }

    /// Inserts one row of placeholder values into every table, ignoring foreign keys.
    async fn populate(db: &DatabaseConnection) -> Result<()> {
        db.execute_unprepared("PRAGMA foreign_keys = OFF").await?;
        let tables = db
            .query_all(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT name FROM sqlite_schema WHERE type = 'table' \
                 AND name NOT LIKE 'sqlite_%' AND name != 'seaql_migrations'",
            ))
            .await?;
        for table in tables {
            let table: String = table.try_get("", "name")?;
            let columns = db
                .query_all(Statement::from_string(
                    DbBackend::Sqlite,
                    format!("PRAGMA table_info(\"{table}\")"),
                ))
                .await?;
            let (mut names, mut values) = (Vec::new(), Vec::new());
            for column in columns {
                let name: String = column.try_get("", "name")?;
                let kind: String = column.try_get("", "type")?;
                let primary: i32 = column.try_get("", "pk")?;
                let kind = kind.to_lowercase();
                let value = if primary == 1 && kind.contains("int") && name == "seq" {
                    continue;
                } else if kind.contains("int") || kind.contains("bool") {
                    "1".to_owned()
                } else if kind.contains("json") {
                    "'{}'".to_owned()
                } else {
                    format!("'{table}-{name}'")
                };
                names.push(format!("\"{name}\""));
                values.push(value);
            }
            db.execute_unprepared(&format!(
                "INSERT INTO \"{table}\" ({}) VALUES ({})",
                names.join(", "),
                values.join(", ")
            ))
            .await?;
        }
        db.execute_unprepared("PRAGMA foreign_keys = ON").await?;
        Ok(())
    }

    #[tokio::test]
    async fn every_migration_applies_over_populated_tables() -> Result<()> {
        use sea_orm_migration::MigratorTrait;
        let fresh = schema(&connect("sqlite::memory:").await?).await?;
        for migration in migrations::Migrator::migrations().iter().skip(1) {
            let db = connect("sqlite::memory:").await?;
            migrations::rollback_before(&db, migration.name()).await?;
            populate(&db).await?;
            migrations::Migrator::up(&db, None)
                .await
                .map_err(|error| anyhow::anyhow!("{} over data: {error}", migration.name()))?;
            assert_eq!(schema(&db).await?, fresh, "{}", migration.name());
        }
        Ok(())
    }

    #[tokio::test]
    async fn root_snapshot_migration_preserves_legacy_records() -> Result<()> {
        use super::entities::{root_record, root_snapshot};
        let db = connect("sqlite::memory:").await?;
        migrations::rollback_before(&db, "m0006_root_snapshots").await?;
        let row = root_record::ActiveModel {
            id: Set(format!("repo/{}", "a".repeat(64))),
            run_created_at: Set(123),
            job_id: Set("old-job".into()),
        }
        .insert(&db)
        .await?;
        migrations::Migrator::up(&db, None).await?;
        assert_eq!(
            root_record::Entity::find_by_id(&row.id).one(&db).await?,
            Some(row)
        );
        assert!(root_snapshot::Entity::find().all(&db).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn file_databases_use_write_ahead_logging_and_wait_for_locks() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let url = format!("sqlite://{}?mode=rwc", temp.path().join("wal.db").display());
        let db = connect(&url).await?;
        for (pragma, expected) in [
            ("journal_mode", "wal"),
            ("busy_timeout", "5000"),
            ("synchronous", "1"),
        ] {
            let row = db
                .query_one(Statement::from_string(
                    DbBackend::Sqlite,
                    format!("PRAGMA {pragma}"),
                ))
                .await?
                .unwrap();
            let value = row.try_get_by_index::<String>(0).or_else(|_| {
                row.try_get_by_index::<i32>(0)
                    .map(|value| value.to_string())
            })?;
            assert_eq!(value, expected, "{pragma}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn database_survives_reopen() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let url = format!(
            "sqlite://{}?mode=rwc",
            temp.path().join("test.db").display()
        );
        let db = connect(&url).await?;
        add_repo(&db, input(), "test").await?;
        db.close().await?;
        let reopened = connect(&url).await?;
        assert!(find_repo(&reopened, "team", "project").await?.is_some());
        Ok(())
    }
}
