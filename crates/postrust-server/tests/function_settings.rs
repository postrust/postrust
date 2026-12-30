//! What a function sets for itself, `CREATE FUNCTION ... SET`, that only counts
//! where it is set before the statement that calls it: how long it may take, and
//! the isolation level of its transaction.
//!
//! `DATABASE_URL` must name a superuser on a database with
//! `scripts/init-db.sql` loaded (for `web_anon`). Run with:
//!
//! ```text
//! cargo test --package postrust-server --test function_settings -- --ignored
//! cargo test --package postrust-server --features pg-socket --test function_settings -- --ignored
//! ```

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use postrust_core::config::{IsolationLevel, RoleSettings};
use postrust_core::AppConfig;
use postrust_server::{Builder, Host};
use sqlx::postgres::PgPoolOptions;
use sqlx::AssertSqlSafe;
use tower::ServiceExt;

const SCHEMA: &str = "function_settings";

fn database_url() -> String {
    std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/postrust_test".to_string())
}

async fn schema() {
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url())
        .await
        .unwrap();
    for statement in [
        "DROP SCHEMA IF EXISTS {s} CASCADE",
        "CREATE SCHEMA {s}",
        "GRANT USAGE ON SCHEMA {s} TO web_anon",
        "CREATE FUNCTION {s}.hasty() RETURNS void LANGUAGE sql \
         SET statement_timeout = '50ms' AS $$ SELECT pg_sleep(0.2) $$",
        "CREATE FUNCTION {s}.patient() RETURNS text LANGUAGE sql \
         SET statement_timeout = '30s' SET work_mem = '7MB' AS \
         $$ SELECT pg_sleep(0.6); \
            SELECT concat_ws(' ', current_setting('statement_timeout'), current_setting('work_mem')) $$",
        "CREATE FUNCTION {s}.plain() RETURNS void LANGUAGE sql AS $$ SELECT pg_sleep(5) $$",
        "CREATE FUNCTION {s}.level() RETURNS text LANGUAGE sql STABLE AS \
         $$ SELECT current_setting('transaction_isolation') $$",
        "CREATE FUNCTION {s}.strict_level() RETURNS text LANGUAGE sql STABLE \
         SET default_transaction_isolation = 'serializable' AS \
         $$ SELECT current_setting('transaction_isolation') $$",
        "CREATE FUNCTION {s}.loose_level() RETURNS text LANGUAGE sql STABLE \
         SET default_transaction_isolation = 'read committed' AS \
         $$ SELECT current_setting('transaction_isolation') $$",
        "CREATE FUNCTION {s}.loosest_level() RETURNS text LANGUAGE sql STABLE \
         SET default_transaction_isolation = 'read uncommitted' AS \
         $$ SELECT current_setting('transaction_isolation') $$",
        // Of two signatures the one that is called.
        "CREATE FUNCTION {s}.either() RETURNS text LANGUAGE sql STABLE AS \
         $$ SELECT current_setting('transaction_isolation') $$",
        "CREATE FUNCTION {s}.either(a int) RETURNS text LANGUAGE sql STABLE \
         SET default_transaction_isolation = 'serializable' AS \
         $$ SELECT current_setting('transaction_isolation') $$",
        "GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA {s} TO web_anon",
    ] {
        sqlx::query(AssertSqlSafe(statement.replace("{s}", SCHEMA)))
            .execute(&pool)
            .await
            .unwrap();
    }
}

async fn router() -> Router {
    let mut role = RoleSettings::default();
    role.isolation_level = Some(IsolationLevel::RepeatableRead);
    role.statement_timeout = Some(300);
    let mut config = AppConfig::default();
    config.db_uri = database_url();
    config.db_schemas = vec![SCHEMA.to_string()];
    config.db_anon_role = Some("web_anon".to_string());
    config.db_pool_size = 1;
    config.compat_mode = true;
    config.role_settings.insert("web_anon".to_string(), role);
    Builder::new(config, Host::SERVER)
        .build()
        .await
        .unwrap()
        .router
}

async fn call(router: &Router, method: &str, path: &str) -> (StatusCode, String) {
    let request = Request::builder()
        .method(method)
        .uri(format!("/rpc/{path}"))
        .body(Body::empty())
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_functions_own_limits_hold_for_its_call() {
    schema().await;
    let router = router().await;

    // Its timeout stops it, where the role's of 300 ms would not.
    let (_, body) = call(&router, "POST", "hasty").await;
    assert!(body.contains("57014"), "{body}");
    let (status, body) = call(&router, "POST", "patient").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Any other setting is there while it runs, as it always was.
    assert_eq!(body, r#""30s 7MB""#);
    // One without its own has the role's, also after one that had, on the same
    // connection.
    let (_, body) = call(&router, "POST", "plain").await;
    assert!(body.contains("57014"), "{body}");

    for method in ["GET", "POST"] {
        for (path, level) in [
            ("strict_level", "serializable"),
            ("level", "repeatable read"),
            ("loose_level", "read committed"),
            ("loosest_level", "read committed"),
            ("either", "repeatable read"),
        ] {
            let (_, body) = call(&router, method, path).await;
            assert_eq!(body, format!("\"{level}\""), "{method} {path}");
        }
    }
    let (_, body) = call(&router, "GET", "either?a=1").await;
    assert_eq!(body, r#""serializable""#);
}
