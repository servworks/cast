use anyhow::Result;
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/schema.sqlite.sql"
);

async fn dump(db: &DatabaseConnection) -> Result<String> {
    let rows = db
        .query_all(Statement::from_string(
            db.get_database_backend(),
            "SELECT type, name, sql FROM sqlite_schema \
             WHERE name NOT LIKE 'sqlite_%' AND name != 'seaql_migrations' \
             ORDER BY type, name",
        ))
        .await?;
    let mut text = String::new();
    for row in rows {
        let kind: String = row.try_get("", "type")?;
        let name: String = row.try_get("", "name")?;
        let sql: Option<String> = row.try_get("", "sql")?;
        text.push_str(&format!(
            "-- {kind} {name}\n{};\n\n",
            sql.unwrap_or_default()
        ));
    }
    Ok(text)
}

#[tokio::test]
async fn fresh_sqlite_schema_matches_the_frozen_snapshot() -> Result<()> {
    let db = muros::server::database::connect("sqlite::memory:").await?;
    let actual = dump(&db).await?;
    if std::env::var_os("MUROS_UPDATE_SCHEMA").is_some() {
        std::fs::create_dir_all(std::path::Path::new(FIXTURE).parent().unwrap())?;
        std::fs::write(FIXTURE, &actual)?;
    }
    let expected = std::fs::read_to_string(FIXTURE)?;
    assert!(
        actual == expected,
        "schema drifted from {FIXTURE}; migrations must add explicit steps instead of changing \
         existing ones.\n--- actual ---\n{actual}"
    );
    Ok(())
}

const POSTGRES_FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/schema.postgres.sql"
);

/// Columns, constraints and indexes of the current schema, without its name.
async fn dump_postgres(db: &DatabaseConnection, schema: &str) -> Result<String> {
    let queries = [
        "SELECT 'column ' || table_name || '.' || column_name || ' ' || data_type || ' ' || is_nullable || ' ' || coalesce(column_default, '') AS line \
         FROM information_schema.columns WHERE table_schema = current_schema() AND table_name != 'seaql_migrations' \
         ORDER BY table_name, column_name",
        "SELECT 'constraint ' || c.relname || '.' || k.conname || ' ' || pg_get_constraintdef(k.oid) AS line \
         FROM pg_constraint k JOIN pg_class c ON c.oid = k.conrelid \
         WHERE k.connamespace = current_schema()::regnamespace AND c.relname != 'seaql_migrations' ORDER BY c.relname, k.conname",
        "SELECT 'index ' || indexname || ' ' || indexdef AS line FROM pg_indexes \
         WHERE schemaname = current_schema() AND tablename != 'seaql_migrations' ORDER BY indexname",
    ];
    let mut text = String::new();
    for query in queries {
        for row in db
            .query_all(Statement::from_string(db.get_database_backend(), query))
            .await?
        {
            let line: String = row.try_get("", "line")?;
            text.push_str(&line.replace(&format!("{schema}."), ""));
            text.push('\n');
        }
    }
    Ok(text)
}

#[tokio::test]
async fn fresh_postgres_schema_matches_the_frozen_snapshot() -> Result<()> {
    let Ok(base) = std::env::var("MUROS_TEST_SCHEMA_POSTGRES") else {
        return Ok(());
    };
    let admin = sea_orm::Database::connect(&base).await?;
    let schema = format!("schema_test_{}", uuid::Uuid::new_v4().simple());
    admin
        .execute(Statement::from_string(
            admin.get_database_backend(),
            format!("CREATE SCHEMA {schema}"),
        ))
        .await?;
    let mut url = url::Url::parse(&base)?;
    url.query_pairs_mut()
        .append_pair("options", &format!("-c search_path={schema}"));
    let db = muros::server::database::connect(url.as_str()).await?;
    let actual = dump_postgres(&db, &schema).await?;
    if std::env::var_os("MUROS_UPDATE_SCHEMA").is_some() {
        std::fs::write(POSTGRES_FIXTURE, &actual)?;
    }
    let expected = std::fs::read_to_string(POSTGRES_FIXTURE)?;
    assert!(
        actual == expected,
        "schema drifted from {POSTGRES_FIXTURE}; migrations must add explicit steps instead of changing \
         existing ones.\n--- actual ---\n{actual}"
    );
    Ok(())
}
