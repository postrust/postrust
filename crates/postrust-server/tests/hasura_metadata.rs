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

    // Strict: metadata asking for something this server does not enforce
    // (here `validate_input`) is refused, and what it was is said.
    std::env::set_var(VAR, fixture("export/permissions.yaml"));
    std::env::set_var("PGRST_GRAPHQL_HASURA_METADATA_STRICT", "true");
    let refused = start(&database_url).await.unwrap_err();
    assert!(refused.contains("would not be enforced"), "{refused}");
    assert!(refused.contains("validate_input"), "{refused}");
    std::env::remove_var("PGRST_GRAPHQL_HASURA_METADATA_STRICT");

    sqlx::query("DROP SCHEMA hdb_catalog CASCADE")
        .execute(&pool)
        .await
        .unwrap();

    reloaded(&database_url, &pool).await;
    std::env::remove_var(VAR);
}

/// A table `user` may read, or may not.
fn metadata(readable: bool) -> String {
    let select = if readable {
        r#""select_permissions": [{"role": "user", "permission": {"columns": "*", "filter": {}}}]"#
    } else {
        r#""select_permissions": []"#
    };
    format!(
        r#"{{"version": 3, "sources": [{{"name": "default", "kind": "postgres", "tables": [
            {{"table": {{"schema": "public", "name": "{PROBE}"}}, {select}}}
        ]}}]}}"#
    )
}

const PROBE: &str = "hasura_metadata_probe";
const CHANNEL: &str = "hasura_metadata_test";
/// The database role requests run as. The Hasura role `user` is not one: it
/// decides which permissions apply, not who the transaction is.
const ROLE: &str = "hasura_metadata_anon";
const SECRET: &str = "hasura-metadata-test-secret";

async fn as_user(app: &axum::Router) -> serde_json::Value {
    use tower::ServiceExt;
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::post("/v1/graphql")
                .header("content-type", "application/json")
                .header("x-hasura-admin-secret", SECRET)
                .header("x-hasura-role", "user")
                .body(axum::body::Body::from(
                    serde_json::json!({ "query": format!("{{ {PROBE} {{ id }} }}") }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

/// Notify until `user` is answered the way `wanted` says, or give up.
async fn until(app: &axum::Router, pool: &sqlx::PgPool, wanted: fn(&serde_json::Value) -> bool) {
    let mut last = serde_json::Value::Null;
    for _ in 0..50 {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "NOTIFY {CHANNEL}, 'reload schema'"
        )))
        .execute(pool)
        .await
        .unwrap();
        last = as_user(app).await;
        if wanted(&last) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("never answered as wanted; last answer: {last}");
}

fn readable(answer: &serde_json::Value) -> bool {
    answer["data"][PROBE] == serde_json::json!([{ "id": 1 }])
}

fn refused(answer: &serde_json::Value) -> bool {
    answer["data"].is_null() && answer["errors"].is_array()
}

/// The metadata is read again when the schema is: a permission taken away is
/// gone after a notification, and metadata that can no longer be read leaves
/// the last readable one in force rather than none.
async fn reloaded(database_url: &str, pool: &sqlx::PgPool) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TABLE IF EXISTS public.{PROBE};
         CREATE TABLE public.{PROBE} (id int PRIMARY KEY);
         INSERT INTO public.{PROBE} VALUES (1);
         DO $$ BEGIN
             CREATE ROLE {ROLE} NOLOGIN;
         EXCEPTION WHEN duplicate_object THEN NULL;
         END $$;
         GRANT SELECT ON public.{PROBE} TO {ROLE};"
    )))
    .execute(pool)
    .await
    .unwrap();

    let file = std::env::temp_dir().join(format!("{PROBE}-{}.json", std::process::id()));
    std::fs::write(&file, metadata(true)).unwrap();
    std::env::set_var(VAR, &file);

    let mut config = AppConfig::default();
    config.db_uri = database_url.to_string();
    config.db_pool_size = 4;
    config.db_channel_enabled = true;
    config.db_channel = CHANNEL.to_string();
    config.hasura_admin_secret = Some(SECRET.to_string());
    config.db_anon_role = Some(ROLE.to_string());
    let app = Builder::new(config, Host::SERVER)
        .build()
        .await
        .expect("build")
        .router;
    let first = as_user(&app).await;
    assert!(readable(&first), "{first}");

    // Taken away.
    std::fs::write(&file, metadata(false)).unwrap();
    until(&app, pool, refused).await;

    // Unreadable: the last one read stays, so `user` is still refused. Given
    // back afterwards, which also shows the reloads in between were heard.
    std::fs::write(&file, "{ not metadata").unwrap();
    for _ in 0..5 {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "NOTIFY {CHANNEL}, 'reload schema'"
        )))
        .execute(pool)
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let answer = as_user(&app).await;
        assert!(refused(&answer), "{answer}");
    }
    std::fs::write(&file, metadata(true)).unwrap();
    until(&app, pool, readable).await;

    let _ = std::fs::remove_file(&file);
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP TABLE public.{PROBE}")))
        .execute(pool)
        .await
        .unwrap();
}
