//! A JSON `null` RPC argument reaches PostgreSQL as SQL NULL.
//!
//! `DATABASE_URL` must name a superuser on a database with
//! `scripts/init-db.sql` loaded (for `web_anon`). Run with:
//!
//! ```text
//! cargo test --package postrust-server --test rpc_null_arguments -- --ignored
//! ```

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use postrust_core::AppConfig;
use postrust_server::{Builder, Host};
use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use sqlx::AssertSqlSafe;
use tower::ServiceExt;

const SCHEMA: &str = "rpc_null_arguments";

fn database_url() -> String {
    std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/postrust_test".to_string())
}

async fn schema() {
    let s = SCHEMA;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url())
        .await
        .unwrap();
    for statement in [
        format!("DROP SCHEMA IF EXISTS {s} CASCADE"),
        format!("CREATE SCHEMA {s}"),
        format!("GRANT USAGE ON SCHEMA {s} TO web_anon"),
        format!(
            "CREATE FUNCTION {s}.accepts_null(p_uuid uuid, p_ts timestamptz) RETURNS boolean \
             LANGUAGE sql AS $$ SELECT p_uuid IS NULL AND p_ts IS NULL $$"
        ),
        format!(
            "CREATE FUNCTION {s}.json_is_sql_null(p jsonb) RETURNS boolean LANGUAGE sql AS \
             $$ SELECT p IS NULL $$"
        ),
        format!(
            "CREATE FUNCTION {s}.echo_uuid(p_uuid uuid) RETURNS text LANGUAGE sql AS \
             $$ SELECT p_uuid::text $$"
        ),
        format!("GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA {s} TO web_anon"),
    ] {
        sqlx::query(AssertSqlSafe(statement))
            .execute(&pool)
            .await
            .unwrap();
    }
}

async fn router() -> Router {
    let mut config = AppConfig::default();
    config.db_uri = database_url();
    config.db_schemas = vec![SCHEMA.to_string()];
    config.db_anon_role = Some("web_anon".to_string());
    config.db_pool_size = 2;
    Builder::new(config, Host::SERVER)
        .build()
        .await
        .unwrap()
        .router
}

async fn post(router: &Router, function: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(format!("/api/rpc/{function}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn rpc_json_null_arguments_are_sql_null() {
    schema().await;
    let router = router().await;

    let (status, body) = post(
        &router,
        "accepts_null",
        json!({"p_uuid": null, "p_ts": null}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!([{"accepts_null": true}]));

    let (status, body) = post(
        &router,
        "accepts_null",
        json!({"p_uuid": null, "p_ts": "2026-12-16T00:00:00Z"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!([{"accepts_null": false}]));

    let (status, body) = post(&router, "json_is_sql_null", json!({"p": null})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!([{"json_is_sql_null": true}]));

    let (status, body) = post(
        &router,
        "echo_uuid",
        json!({"p_uuid": "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!([{"echo_uuid": "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"}])
    );
}
