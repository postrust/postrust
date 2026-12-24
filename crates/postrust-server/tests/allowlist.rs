//! An enforced allowlist: every role but an administrator runs only the
//! operations the metadata lists.
//!
//! One test, because the list and the switch reach `build` through the
//! process environment. The database must have `scripts/init-db.sql` and
//! `scripts/test-fixtures.sql` loaded:
//!
//! ```text
//! cargo test --package postrust-server --features graphql --test allowlist -- --ignored
//! ```

#![cfg(feature = "graphql")]

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use postrust_core::AppConfig;
use postrust_server::{build, Host};
use serde_json::{json, Value};
use tower::ServiceExt;

const ADMIN: &str = "s3cret";
const DOCUMENT: &str = r#"{
  "tables": {"public.orders": {"permissions": {
    "user": {"select": {"columns": "*", "filter": {}}},
    "editor": {"select": {"columns": "*", "filter": {}}}}}},
  "allowlist": [
    {"name": "mine", "query": "query Mine($n: Int) { orders(limit: $n) { id } }"},
    {"name": "staff", "query": "{ orders { id user_id } }", "roles": ["editor"]}]}"#;

fn config() -> AppConfig {
    let mut config = AppConfig::default();
    config.db_uri = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/postrust_test".into());
    config.db_schemas = vec!["public".to_string()];
    config.db_anon_role = Some("postgres".to_string());
    config.hasura_admin_secret = Some(ADMIN.to_string());
    config
}

async fn ask(app: &Router, role: &str, body: Value) -> Value {
    let request = Request::post("/v1/graphql")
        .header("content-type", "application/json")
        .header("x-hasura-admin-secret", ADMIN)
        .header("x-hasura-role", role);
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

fn not_allowed(answered: &Value) -> bool {
    answered
        == &json!({"errors": [{"message": "query is not allowed",
            "extensions": {"path": "$", "code": "validation-failed"}}]})
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn only_what_is_listed_runs_for_a_role_that_is_not_an_administrator() {
    std::env::set_var("PGRST_GRAPHQL_METADATA", DOCUMENT);
    std::env::set_var("PGRST_GRAPHQL_ENABLE_ALLOWLIST", "true");
    let app = build(config(), Host::SERVER).await.expect("build").router;

    // Listed, however it is spaced, with whatever variables, and with the
    // `__typename` a client adds.
    let listed = "query Mine($n:Int){orders(limit:$n){id __typename}}";
    let answered = ask(
        &app,
        "user",
        json!({"query": listed, "variables": {"n": 2}}),
    )
    .await;
    assert_eq!(
        answered["data"]["orders"].as_array().map(Vec::len),
        Some(2),
        "{answered}"
    );

    // Not listed: another field, no limit, an introspection query, a
    // mutation, and what is not a document at all. Each is told the same.
    for query in [
        "query Mine($n: Int) { orders(limit: $n) { id user_id } }",
        "query Mine { orders { id } }",
        "{ orders { id } }",
        "{ __schema { types { name } } }",
        "{ __typename }",
        "mutation { delete_orders(where: {}) { affected_rows } }",
        "{ orders { id }",
    ] {
        let answered = ask(&app, "user", json!({"query": query})).await;
        assert!(not_allowed(&answered), "{query}: {answered}");
    }

    // An entry for a role is that role's.
    let staff = json!({"query": "{ orders { id user_id } }"});
    assert!(not_allowed(&ask(&app, "user", staff.clone()).await));
    let answered = ask(&app, "editor", staff).await;
    assert!(answered["data"]["orders"].is_array(), "{answered}");

    // In a batch each operation is held to the list on its own.
    let request = Request::post("/v1/graphql")
        .header("content-type", "application/json")
        .header("x-hasura-admin-secret", ADMIN)
        .header("x-hasura-role", "user");
    let batch = json!([{"query": listed}, {"query": "{ orders { user_id } }"}]);
    let response = app
        .clone()
        .oneshot(request.body(Body::from(batch.to_string())).unwrap())
        .await
        .unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let answered: Value = serde_json::from_slice(&body).unwrap();
    assert!(answered[0]["data"]["orders"].is_array(), "{answered}");
    assert!(not_allowed(&answered[1]), "{answered}");

    // An administrator is not held to it.
    let answered = ask(&app, "admin", json!({"query": "{ orders { user_id } }"})).await;
    assert!(answered["data"]["orders"].is_array(), "{answered}");

    // Without the switch the list is only a list.
    std::env::remove_var("PGRST_GRAPHQL_ENABLE_ALLOWLIST");
    let app = build(config(), Host::SERVER).await.expect("build").router;
    let answered = ask(&app, "user", json!({"query": "{ orders { user_id } }"})).await;
    assert!(answered["data"]["orders"].is_array(), "{answered}");

    // Hasura's spelling of the switch is read. With no list at all, nothing
    // is listed, and that is what is enforced.
    std::env::set_var("HASURA_GRAPHQL_ENABLE_ALLOWLIST", "true");
    std::env::set_var(
        "PGRST_GRAPHQL_METADATA",
        r#"{"tables": {"public.orders": {"permissions": {
            "user": {"select": {"columns": "*", "filter": {}}}}}}}"#,
    );
    let app = build(config(), Host::SERVER).await.expect("build").router;
    assert!(not_allowed(
        &ask(&app, "user", json!({"query": listed})).await
    ));

    // A listed query that is not a query stops the start.
    std::env::set_var(
        "PGRST_GRAPHQL_METADATA",
        r#"{"allowlist": [{"name": "broken", "query": "{ orders"}]}"#,
    );
    assert!(build(config(), Host::SERVER).await.is_err());

    std::env::remove_var("HASURA_GRAPHQL_ENABLE_ALLOWLIST");
    std::env::remove_var("PGRST_GRAPHQL_METADATA");
}
