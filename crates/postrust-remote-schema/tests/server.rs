//! The plugin in a built application, asked over its own routes: what only the
//! server can show, from `init` to the admin secret.
//!
//! Needs `DATABASE_URL` naming a role that may `NOTIFY`. Nothing is created.
//!
//! ```text
//! cargo test --package postrust-remote-schema --test server -- --include-ignored
//! ```

mod stub;

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use postrust_core::AppConfig;
use postrust_remote_schema::{RemoteSchema, RemoteSchemas};
use postrust_server::{Builder, Host};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use std::sync::Once;
use std::time::Duration;
use tower::ServiceExt;

const SECRET: &str = "the admin secret";

/// `reader` and `other` have a schema each. The document is an environment
/// variable, so every test here shares one.
const PERMISSIONS: &str = r#"{"tables": {"public.no_such_table": {"permissions": {
    "reader": {"select": {"columns": "*", "filter": {}}},
    "other": {"select": {"columns": "*", "filter": {}}}}}}}"#;

fn database_url() -> String {
    std::env::var("DATABASE_URL").expect("DATABASE_URL")
}

async fn build(
    remote: RemoteSchema,
    host: Host,
    adjust: impl FnOnce(&mut AppConfig),
) -> anyhow::Result<Router> {
    static DOCUMENT: Once = Once::new();
    DOCUMENT.call_once(|| std::env::set_var("PGRST_GRAPHQL_METADATA", PERMISSIONS));

    let pool = sqlx::PgPool::connect(&database_url()).await?;
    let me: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&pool)
        .await?;
    pool.close().await;

    let mut config = AppConfig::default();
    config.db_uri = database_url();
    config.db_pool_size = 4;
    config.db_anon_role = Some(me);
    config.hasura_admin_secret = Some(SECRET.to_string());
    adjust(&mut config);
    let app = Builder::new(config, host)
        .plugin(RemoteSchemas::new([remote])?)
        .build()
        .await?;
    Ok(app.router)
}

/// Ask as an administrator, or as the role an administrator asks to be.
async fn ask(app: &Router, role: Option<&str>, query: &str) -> Value {
    let mut request = Request::post("/v1/graphql")
        .header("content-type", "application/json")
        .header("x-hasura-admin-secret", SECRET)
        .header("x-hasura-user-id", "42")
        .header("cookie", "session=1");
    if let Some(role) = role {
        request = request.header("x-hasura-role", role);
    }
    let body = Body::from(json!({ "query": query }).to_string());
    let response = app
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn the_server_serves_a_remote_to_an_administrator_and_a_listed_role() {
    let remote = stub::start().await;
    let config = RemoteSchema::new("stub", &remote.url)
        .type_prefix("Stub_")
        .roles(["reader"]);
    let app = build(config, Host::LAMBDA, |_| {}).await.unwrap();

    let query = r#"{ user(id: "1") { __typename name } }"#;
    let data = json!({"data": {"user": {"__typename": "Stub_User", "name": "user 1"}}});
    assert_eq!(ask(&app, None, query).await, data);
    assert_eq!(ask(&app, Some("reader"), query).await, data);
    let received = remote.received();
    assert_eq!(received.len(), 2);
    for request in received {
        for name in request.headers.keys() {
            assert!(
                !name.as_str().starts_with("x-hasura") && name != "cookie",
                "{name} was forwarded"
            );
        }
    }

    for role in ["other", "nobody"] {
        let answer = ask(&app, Some(role), query).await;
        let message = answer["errors"][0]["message"].as_str().unwrap();
        assert!(message.contains("'user' not found"), "{role}: {answer}");
        let types = ask(&app, Some(role), "{ __schema { types { name } } }").await;
        assert!(!types.to_string().contains("Stub_"), "{role}: {types}");
    }
    assert!(remote.received().is_empty());

    let renamed = ask(
        &app,
        Some("reader"),
        r#"mutation { rename(id: "1", name: "n") { name } }"#,
    )
    .await;
    assert_eq!(renamed, json!({"data": {"rename": {"name": "n"}}}));
}

/// The session variable of a request, by way of the server's own headers, in a
/// preset: `ask` sends `x-hasura-user-id: 42`.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn the_server_serves_a_role_its_part_of_a_remote() {
    let remote = stub::start().await;
    let config = RemoteSchema::new("stub", &remote.url).role_schema(
        "reader",
        r#"schema { query: Upstream }
           type Upstream {
               user(id: ID! @preset(value: "x-hasura-user-id")): User
               echo(text: String @preset(value: "x-hasura-org-id")): Json
           }
           type User { name: String }
           scalar Json"#,
    );
    let app = build(config, Host::LAMBDA, |_| {}).await.unwrap();
    assert_eq!(
        ask(&app, Some("reader"), "{ user { name } }").await,
        json!({"data": {"user": {"name": "user 42"}}})
    );
    assert_eq!(
        ask(&app, None, r#"{ user(id: "1") { id } numbers }"#).await["data"]["user"],
        json!({"id": "1"})
    );
    remote.received();
    for (role, query) in [
        ("reader", "{ echo }"),
        ("reader", "{ numbers }"),
        ("reader", "{ user { id } }"),
        ("reader", r#"{ user(id: "1") { name } }"#),
        ("other", "{ numbers }"),
    ] {
        let answer = ask(&app, Some(role), query).await;
        assert!(answer["errors"].is_array(), "{role}: {query}: {answer}");
    }
    assert!(remote.received().is_empty());
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn an_unreachable_remote_stops_the_start_and_is_named() {
    let config = RemoteSchema::new("away", stub::nowhere().await);
    let refused = build(config, Host::SERVER, |_| {}).await.err().unwrap();
    let refused = refused.to_string();
    assert!(refused.contains("plugin \"remote-schemas\""), "{refused}");
    assert!(refused.contains("\"away\""), "{refused}");
}

/// Started without the remote, asked again by the background task, and served
/// after a reload of the schema cache.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn an_optional_remote_that_was_away_is_served_after_a_reload() {
    const CHANNEL: &str = "remote_schema_test";
    let schema = json!({"data": {"__schema": {
        "queryType": {"name": "Query"},
        "types": [{"kind": "OBJECT", "name": "Query", "fields": [
            {"name": "late", "args": [], "type": {"kind": "SCALAR", "name": "String"}}]}]
    }}});
    let url = stub::scripted(vec![
        (503, vec![], String::new()),
        (200, vec![], schema.to_string()),
        (200, vec![], json!({"data": {"late": "here"}}).to_string()),
    ])
    .await;
    let config = RemoteSchema::new("late", url).start_without_it();
    let app = build(config, Host::SERVER, |config| {
        config.db_channel_enabled = true;
        config.db_channel = CHANNEL.to_string();
    })
    .await
    .unwrap();
    let before = ask(&app, None, "{ late }").await;
    assert!(before["errors"].is_array(), "{before}");

    let pool = sqlx::PgPool::connect(&database_url()).await.unwrap();
    let mut after = Value::Null;
    // The first retry is five seconds after the start.
    for _ in 0..60 {
        sqlx::query("SELECT pg_notify($1, 'reload schema')")
            .bind(CHANNEL)
            .execute(&pool)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        after = ask(&app, None, "{ late }").await;
        if after["errors"].is_null() {
            break;
        }
    }
    assert_eq!(after, json!({"data": {"late": "here"}}));
}
