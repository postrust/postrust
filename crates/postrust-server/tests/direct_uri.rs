//! `PGRST_DB_DIRECT_URI`: listening on one address, and queries on another.
//!
//! The database must have `scripts/init-db.sql` loaded, and `DATABASE_URL`
//! must name a superuser of it, not through a pooler:
//!
//! ```text
//! cargo test --package postrust-server --test direct_uri -- --ignored
//! ```
//!
//! With `POOLER_URL` set to the same database through PgBouncer with
//! `pool_mode = transaction`, the last test shows what the setting is for.
//! Without it that test says so and passes, except in CI, where it fails.

#![cfg(feature = "graphql")]

mod socket;

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use postrust_core::AppConfig;
use postrust_graphql::subscription::create_notify_trigger_sql;
use postrust_server::{build, Host};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use socket::Socket;
use sqlx::{AssertSqlSafe, PgPool};
use std::time::Duration;
use tower::ServiceExt;

fn database_url() -> String {
    std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/postrust_test".into())
}

/// `url`, with connections that PostgreSQL lists under `name`.
fn named(url: &str, name: &str) -> String {
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}application_name={name}")
}

async fn run(admin: &PgPool, sql: String) {
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(admin)
        .await
        .unwrap();
}

/// The last statement of each connection there is under `name`.
async fn connections(admin: &PgPool, name: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT query FROM pg_stat_activity WHERE application_name = $1")
        .bind(name)
        .fetch_all(admin)
        .await
        .unwrap()
}

/// `schema`, with an empty table `first` that announces its changes.
async fn install(admin: &PgPool, schema: &str) {
    run(
        admin,
        format!(
            "DROP SCHEMA IF EXISTS {schema} CASCADE;
             CREATE SCHEMA {schema};
             GRANT USAGE ON SCHEMA {schema} TO web_anon;"
        ),
    )
    .await;
    add_table(admin, schema, "first").await;
}

async fn add_table(admin: &PgPool, schema: &str, table: &str) {
    run(
        admin,
        format!(
            "CREATE TABLE {schema}.{table} (id int PRIMARY KEY);
             GRANT SELECT ON {schema}.{table} TO web_anon;
             {}",
            create_notify_trigger_sql(schema, table)
        ),
    )
    .await;
}

/// `schema` served, reloading on `NOTIFY` to a channel of the same name.
fn config(schema: &str, uri: String, direct: Option<String>) -> AppConfig {
    let mut config = AppConfig::default();
    config.db_uri = uri;
    config.db_direct_uri = direct;
    config.db_schemas = vec![schema.to_string()];
    config.db_anon_role = Some("web_anon".to_string());
    config.db_channel_enabled = true;
    config.db_channel = schema.to_string();
    config
}

async fn query(app: &Router, document: &str) -> Value {
    let request = Request::post("/v1/graphql")
        .header("content-type", "application/json")
        .body(Body::from(json!({ "query": document }).to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await;
    serde_json::from_slice(&body.unwrap()).unwrap()
}

/// Ask for a reload until `table` is served, or give up.
async fn appears(admin: &PgPool, app: &Router, channel: &str, table: &str) -> bool {
    for _ in 0..30 {
        run(admin, format!("NOTIFY {channel}, 'reload schema'")).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let answer = query(app, &format!("{{ {table} {{ id }} }}")).await;
        if answer["data"][table].is_array() {
            return true;
        }
    }
    false
}

/// Whether a subscriber to `table` is told of a row added to it.
async fn is_pushed(admin: &PgPool, app: &Router, schema: &str, table: &str) -> bool {
    let mut socket = Socket::ready(socket::listen(app).await, json!({})).await;
    let document = format!("subscription {{ {table} {{ id }} }}");
    socket.subscribe("1", json!({ "query": document })).await;
    let current = socket.message().await;
    assert_eq!(current["payload"]["data"][table], json!([]), "{current}");
    // The periodic refresh begins with a read of its own, straight after the
    // first answer. A row it found would pass for a notification.
    tokio::time::sleep(Duration::from_millis(500)).await;
    run(admin, format!("INSERT INTO {schema}.{table} VALUES (1)")).await;
    match tokio::time::timeout(Duration::from_secs(3), socket.message()).await {
        Ok(pushed) => {
            assert_eq!(pushed["payload"]["data"][table], json!([{"id": 1}]));
            true
        }
        Err(_) => false,
    }
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn listening_and_nothing_else_uses_the_direct_uri() {
    const SCHEMA: &str = "direct_uri_used";
    let admin = PgPool::connect(&database_url()).await.unwrap();
    install(&admin, SCHEMA).await;
    let direct = named(&database_url(), "direct_uri_direct");
    let config = config(
        SCHEMA,
        named(&database_url(), "direct_uri_main"),
        Some(direct),
    );
    let app = build(config, Host::SERVER).await.unwrap().router;

    assert!(is_pushed(&admin, &app, SCHEMA, "first").await);
    // More tables than the direct pool has connections, each found by a
    // reload that adds a channel.
    for n in 0..6 {
        let table = format!("later_{n}");
        add_table(&admin, SCHEMA, &table).await;
        assert!(appears(&admin, &app, SCHEMA, &table).await, "{table}");
    }
    assert!(is_pushed(&admin, &app, SCHEMA, "later_5").await);

    // One for the reloads, and one for every subscription.
    let direct = connections(&admin, "direct_uri_direct").await;
    assert_eq!(direct.len(), 2, "{direct:?}");
    assert!(direct.iter().all(|q| q.starts_with("LISTEN")), "{direct:?}");
    let main = connections(&admin, "direct_uri_main").await;
    assert!(!main.is_empty());
    assert!(!main.iter().any(|q| q.starts_with("LISTEN")), "{main:?}");

    run(&admin, format!("DROP SCHEMA {SCHEMA} CASCADE")).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn without_a_direct_uri_the_main_one_listens() {
    const SCHEMA: &str = "direct_uri_unset";
    let admin = PgPool::connect(&database_url()).await.unwrap();
    install(&admin, SCHEMA).await;
    let config = config(SCHEMA, named(&database_url(), "direct_uri_only"), None);
    let built = build(config, Host::SERVER).await.unwrap();

    assert!(built.state.direct_pool.is_none());
    assert!(is_pushed(&admin, &built.router, SCHEMA, "first").await);
    let main = connections(&admin, "direct_uri_only").await;
    assert!(main.iter().any(|q| q.starts_with("LISTEN")), "{main:?}");

    run(&admin, format!("DROP SCHEMA {SCHEMA} CASCADE")).await;
}

/// A host that runs nothing between requests has nothing to listen with. The
/// address is still checked, and a plugin can still use it.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_host_without_background_work_opens_no_direct_connection() {
    const SCHEMA: &str = "direct_uri_idle";
    let admin = PgPool::connect(&database_url()).await.unwrap();
    install(&admin, SCHEMA).await;
    let direct = named(&database_url(), "direct_uri_idle");
    let served = config(SCHEMA, database_url(), Some(direct));
    let built = build(served, Host::LAMBDA).await.unwrap();

    assert_eq!(connections(&admin, "direct_uri_idle").await.len(), 0);
    let mut session = built.state.session_pool().acquire().await.unwrap();
    let name: String = sqlx::query_scalar("SHOW application_name")
        .fetch_one(&mut *session)
        .await
        .unwrap();
    assert_eq!(name, "direct_uri_idle");

    let bad = config(SCHEMA, database_url(), Some("mysql://db/x".into()));
    assert!(build(bad, Host::LAMBDA).await.is_err());
    run(&admin, format!("DROP SCHEMA {SCHEMA} CASCADE")).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_direct_uri_that_does_not_connect_stops_the_start_and_is_masked() {
    let direct = "postgres://postgres:THE-PASSWORD@127.0.0.1:1/postrust_test";
    let config = config("public", database_url(), Some(direct.into()));
    let started = std::time::Instant::now();
    let refused = match build(config, Host::SERVER).await {
        Ok(_) => panic!("it started"),
        Err(e) => format!("{e} {e:?}"),
    };
    assert!(refused.contains("PGRST_DB_DIRECT_URI"), "{refused}");
    assert!(!refused.contains("THE-PASSWORD"), "{refused}");
    // Said at once, and not after the pool has run out of patience.
    assert!(started.elapsed() < Duration::from_secs(8), "{refused}");
}

/// Through a real pooler: queries work either way, and notifications arrive
/// only with the direct URI.
#[tokio::test]
#[ignore = "requires PostgreSQL, and PgBouncer to test anything"]
async fn notifications_arrive_past_a_pooler_in_transaction_mode() {
    let Ok(pooler) = std::env::var("POOLER_URL") else {
        // There it is always meant to be, and a pass would say it was tested.
        assert!(std::env::var_os("CI").is_none(), "POOLER_URL is not set");
        eprintln!("POOLER_URL is not set: nothing was tested");
        return;
    };
    const SCHEMA: &str = "direct_uri_pooled";
    let admin = PgPool::connect(&database_url()).await.unwrap();

    for direct in [None, Some(database_url())] {
        let is_direct = direct.is_some();
        install(&admin, SCHEMA).await;
        let mut config = config(SCHEMA, pooler.clone(), direct);
        config.db_prepared_statements = false;
        let app = build(config, Host::SERVER).await.unwrap().router;

        let answer = query(&app, "{ first { id } }").await;
        assert_eq!(answer, json!({"data": {"first": []}}));
        assert_eq!(is_pushed(&admin, &app, SCHEMA, "first").await, is_direct);
        add_table(&admin, SCHEMA, "later").await;
        assert_eq!(appears(&admin, &app, SCHEMA, "later").await, is_direct);
    }
    run(&admin, format!("DROP SCHEMA {SCHEMA} CASCADE")).await;
}
