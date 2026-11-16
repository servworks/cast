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
    let db = muros_server::database::connect("sqlite::memory:").await?;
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
