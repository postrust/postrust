//! `PGRST_GRAPHQL_HASURA_METADATA`: Hasura's metadata read at start-up.
//!
//! One test, in steps, because the setting is an environment variable and the
//! environment is the process's: two tests setting it would be setting it for
//! each other.
//!
//! Needs the `hasura-metadata` feature and `DATABASE_URL` naming a superuser
//! on a database this may create `hdb_catalog` in. There is no default: the
//! test writes to whatever it is pointed at.
//!
//! ```text
//! cargo test --package postrust-server --features hasura-metadata \
//!     --test hasura_metadata -- --include-ignored
//! ```
#![cfg(feature = "hasura-metadata")]

use postrust_core::AppConfig;
use postrust_server::{Builder, Host};
use sqlx::postgres::PgPoolOptions;

const VAR: &str = "PGRST_GRAPHQL_HASURA_METADATA";

fn fixture(name: &str) -> String {
    format!(
        "{}/../postrust-hasura-metadata/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    )
}

async fn start(database_url: &str) -> Result<(), String> {
    let mut config = AppConfig::default();
    config.db_uri = database_url.to_string();
    config.db_pool_size = 2;
    Builder::new(config, Host::LAMBDA)
        .build()
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tokio::test]
#[ignore = "needs DATABASE_URL and writes to that database"]
async fn metadata_is_read_or_the_server_does_not_start() {
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await
        .unwrap();
    sqlx::query("DROP SCHEMA IF EXISTS hdb_catalog CASCADE")
        .execute(&pool)
        .await
        .unwrap();
    std::env::remove_var("PGRST_GRAPHQL_METADATA");
    std::env::remove_var("PGRST_GRAPHQL_NAMES");

    // An export and a directory both start.
    std::env::set_var(VAR, fixture("export/permissions.yaml"));
    start(&database_url).await.expect("an export");
    std::env::set_var(VAR, fixture("directory"));
    start(&database_url).await.expect("a directory");

    // Beside the document it would replace, neither is chosen.
    std::env::set_var("PGRST_GRAPHQL_METADATA", "{}");
    let refused = start(&database_url).await.unwrap_err();
    assert!(refused.contains("both set"), "{refused}");
    std::env::remove_var("PGRST_GRAPHQL_METADATA");

    // A path to nothing is an error, not "no metadata".
    std::env::set_var(VAR, fixture("export/no-such-file.json"));
    let refused = start(&database_url).await.unwrap_err();
    assert!(refused.starts_with(VAR), "{refused}");

    // `database`, with no Hasura catalogue in it.
    std::env::set_var(VAR, "database");
    let refused = start(&database_url).await.unwrap_err();
    assert!(refused.contains("hdb_catalog"), "{refused}");

    // With one, as Hasura creates it, holding metadata that tracks nothing:
    // refused, because it would be served with no permission layer.
    sqlx::raw_sql(
        "CREATE SCHEMA hdb_catalog;
         CREATE TABLE hdb_catalog.hdb_metadata (
             id integer PRIMARY KEY,
             metadata json NOT NULL,
             resource_version integer NOT NULL DEFAULT 1 UNIQUE
         );
         INSERT INTO hdb_catalog.hdb_metadata (id, metadata)
         VALUES (1, '{\"version\": 3, \"sources\": []}');",
    )
    .execute(&pool)
    .await
    .unwrap();
    let refused = start(&database_url).await.unwrap_err();
    assert!(refused.contains("tracks no tables"), "{refused}");

    // And holding real metadata: started.
    let export = std::fs::read_to_string(fixture("export/names.json")).unwrap();
    sqlx::query("UPDATE hdb_catalog.hdb_metadata SET metadata = $1::json WHERE id = 1")
        .bind(&export)
        .execute(&pool)
        .await
        .unwrap();
    start(&database_url)
        .await
        .expect("metadata from the database");

    std::env::remove_var(VAR);
    sqlx::query("DROP SCHEMA hdb_catalog CASCADE")
        .execute(&pool)
        .await
        .unwrap();
}
