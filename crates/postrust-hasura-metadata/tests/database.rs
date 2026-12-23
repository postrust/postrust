//! Metadata read out of the table Hasura keeps it in.
//!
//! The table is declared as Hasura 2.50.1 leaves it, taken from `pg_dump` of a
//! database that version had just initialised.
//!
//! Needs `DATABASE_URL` to name a role that may create databases, on PostgreSQL
//! 13 or later. Each test makes a database of its own and drops it, so that no
//! `hdb_catalog` belonging to a real Hasura is ever touched. There is no
//! default, because databases are created on whichever server it names. Run
//! with:
//!
//! ```text
//! docker run --rm -d --name hasura-metadata-test -p 55447:5432 -e POSTGRES_PASSWORD=postgres postgres:16-alpine
//! DATABASE_URL=postgres://postgres:postgres@localhost:55447/postgres \
//!     cargo test --package postrust-hasura-metadata --features database --test database -- --ignored
//! docker stop hasura-metadata-test
//! ```
#![cfg(feature = "database")]

use postrust_hasura_metadata::{load, load_from_database, source, Error, Source};
use pretty_assertions::assert_eq;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, PgPool};
use std::future::Future;
use std::path::Path;

/// Run `test` in a database made for it, which is dropped even if it fails.
async fn in_new_database<F>(name: &str, test: impl FnOnce(PgPool) -> F)
where
    F: Future<Output = ()> + Send + 'static,
{
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL: see the top of this file");
    let options: PgConnectOptions = url.parse().unwrap();
    let server = PgPool::connect_with(options.clone()).await.unwrap();
    let database = format!("hasura_md_{}_{name}", std::process::id());
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE {database}")))
        .execute(&server)
        .await
        .unwrap();

    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options.database(&database))
        .await
        .unwrap();
    // In a task, so that a panic comes back here rather than past the cleanup.
    let outcome = tokio::spawn(test(pool)).await;

    sqlx::query(AssertSqlSafe(format!(
        "DROP DATABASE {database} WITH (FORCE)"
    )))
    .execute(&server)
    .await
    .unwrap();
    if let Err(failed) = outcome {
        std::panic::resume_unwind(failed.into_panic());
    }
}

/// `hdb_catalog.hdb_metadata`, its column being `json` in Hasura's own.
async fn create_table(pool: &PgPool, column: &str) {
    sqlx::raw_sql(AssertSqlSafe(format!(
        "CREATE SCHEMA hdb_catalog;
         CREATE TABLE hdb_catalog.hdb_metadata (
             id integer PRIMARY KEY,
             metadata {column} NOT NULL,
             resource_version integer NOT NULL DEFAULT 1 UNIQUE
         );"
    )))
    .execute(pool)
    .await
    .unwrap();
}

/// Every export fixture, stored and read back, converts as its file does.
async fn reads_back_as_the_file(pool: PgPool, column: &str) {
    create_table(&pool, column).await;
    for name in [
        "names.json",
        "permissions.yaml",
        "root_fields.yaml",
        "version2.json",
    ] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/export")
            .join(name);
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO hdb_catalog.hdb_metadata (id, metadata) VALUES (1, $1::{column})
             ON CONFLICT (id) DO UPDATE SET metadata = excluded.metadata"
        )))
        .bind(source::from_export(&path).unwrap())
        .execute(&pool)
        .await
        .unwrap();

        assert_eq!(
            load_from_database(&pool, "public").await.unwrap(),
            load(&Source::from_path(&path), "public").unwrap(),
            "{name}"
        );
    }
}

#[tokio::test]
#[ignore = "needs a database"]
async fn a_json_column_as_hasura_makes_it() {
    in_new_database("json", |pool| async move {
        reads_back_as_the_file(pool, "json").await;
    })
    .await;
}

#[tokio::test]
#[ignore = "needs a database"]
async fn a_jsonb_column() {
    in_new_database("jsonb", |pool| async move {
        reads_back_as_the_file(pool, "jsonb").await;
    })
    .await;
}

#[tokio::test]
#[ignore = "needs a database"]
async fn a_database_hasura_was_never_in() {
    in_new_database("no_table", |pool| async move {
        let error = load_from_database(&pool, "public").await.unwrap_err();
        assert!(matches!(error, Error::NoCatalog(_)), "{error:?}");
        assert!(
            error
                .to_string()
                .starts_with("there is no hdb_catalog.hdb_metadata in this database"),
            "{error}"
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "needs a database"]
async fn a_table_with_nothing_in_it() {
    in_new_database("no_row", |pool| async move {
        create_table(&pool, "json").await;
        let error = load_from_database(&pool, "public").await.unwrap_err();
        assert!(matches!(error, Error::NoMetadata), "{error:?}");
    })
    .await;
}
