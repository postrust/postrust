//! An enforced allowlist over a WebSocket: every operation on the connection
//! is held to the list, as each HTTP request is (`allowlist.rs`).
//!
//! `DATABASE_URL` must name a superuser on a database this may create tables
//! in:
//!
//! ```text
//! cargo test --package postrust-server --features graphql --test allowlist_socket -- --ignored
//! ```

#![cfg(feature = "graphql")]

mod socket;

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use postrust_core::AppConfig;
use postrust_server::{build, Host};
use serde_json::{json, Value};
use socket::{listen, Socket};
use tower::ServiceExt;

const ADMIN: &str = "s3cret";

/// The list and the switch reach `build` through the environment, which the
/// tests of this process share.
///
/// Tables are made and dropped under it too: a table dropped while another
/// test's application reads the catalog leaves that application with no
/// GraphQL schema.
static ENVIRONMENT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// An application enforcing a list over `table`, which holds one row.
async fn enforcing(table: &str, secret: Option<&str>) -> (Router, sqlx::PgPool) {
    let mut config = AppConfig::default();
    config.db_uri = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    config.db_schemas = vec!["public".to_string()];
    config.db_anon_role = Some("postgres".to_string());
    config.db_pool_size = 4;
    config.hasura_admin_secret = secret.map(str::to_string);

    let _held = ENVIRONMENT.lock().await;
    let pool = sqlx::PgPool::connect(&config.db_uri).await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TABLE IF EXISTS public.{table};
         CREATE TABLE public.{table} (id int PRIMARY KEY, note text);
         INSERT INTO public.{table} VALUES (1, 'one');"
    )))
    .execute(&pool)
    .await
    .unwrap();

    let everything = json!({
        "select": {"columns": "*", "filter": {}},
        "insert": {"columns": "*", "check": {}},
        "delete": {"filter": {}},
    });
    let document = json!({
        "tables": {format!("public.{table}"): {"permissions": {
            "user": everything, "editor": everything,
        }}},
        "allowlist": [
            {"name": "mine", "query": format!("query Mine($n: Int) {{ {table}(limit: $n) {{ id }} }}")},
            {"name": "live", "query": format!("subscription {{ {table} {{ id }} }}")},
            {"name": "add", "query": format!(
                "mutation Add($id: Int!) {{ insert_{table}_one(object: {{id: $id}}) {{ id }} }}")},
            {"name": "staff", "query": format!("{{ {table} {{ id note }} }}"), "roles": ["editor"]},
        ],
    });
    std::env::set_var("PGRST_GRAPHQL_METADATA", document.to_string());
    std::env::set_var("HASURA_GRAPHQL_ENABLE_ALLOWLIST", "true");
    let app = build(config, Host::SERVER).await.expect("build").router;
    std::env::remove_var("HASURA_GRAPHQL_ENABLE_ALLOWLIST");
    std::env::remove_var("PGRST_GRAPHQL_METADATA");
    (app, pool)
}

fn as_role(role: &str) -> Value {
    json!({"x-hasura-admin-secret": ADMIN, "x-hasura-role": role})
}

async fn over_http(app: &Router, role: &str, body: &Value) -> Value {
    let request = Request::post("/v1/graphql")
        .header("content-type", "application/json")
        .header("x-hasura-admin-secret", ADMIN)
        .header("x-hasura-role", role)
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

/// The refusal, and nothing else: no data, and no hint of what was wrong.
fn assert_not_allowed(payload: &Value, query: &str) {
    assert_eq!(
        payload["errors"],
        json!([{"message": "query is not allowed",
                "extensions": {"path": "$", "code": "validation-failed"}}]),
        "{query}: {payload}"
    );
    assert!(payload["data"].is_null(), "{query}: {payload}");
}

async fn ids(pool: &sqlx::PgPool, table: &str) -> Vec<i32> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT id FROM public.{table} ORDER BY id"
    )))
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn drop_table(pool: &sqlx::PgPool, table: &str) {
    let _held = ENVIRONMENT.lock().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP TABLE public.{table}")))
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn an_operation_that_is_not_listed_is_refused_over_a_websocket_as_over_http() {
    let table = "allowlist_socket_refused";
    let (app, pool) = enforcing(table, Some(ADMIN)).await;
    let mut user = Socket::ready(listen(&app).await, as_role("user")).await;

    // One connection throughout: a refusal is that operation's answer, and
    // does not end the connection.
    for query in [
        format!("query Mine($n: Int) {{ {table}(limit: $n) {{ id note }} }}"),
        format!("{{ {table} {{ id }} }}"),
        format!("subscription {{ {table} {{ id note }} }}"),
        "{ __schema { types { name } } }".to_string(),
        "{ __typename }".to_string(),
        format!("mutation {{ delete_{table}(where: {{}}) {{ affected_rows }} }}"),
        format!("mutation {{ insert_{table}_one(object: {{id: 9}}) {{ id }} }}"),
        // Not a document at all.
        format!("{{ {table} {{ id }}"),
        // A listed operation with another beside it, the listed one asked for.
        format!(
            "query Mine($n: Int) {{ {table}(limit: $n) {{ id }} }} \
             query Other {{ {table} {{ note }} }}"
        ),
    ] {
        let body = json!({"query": query, "operationName": "Mine"});
        let refused = user.run("refused", body.clone()).await;
        assert_not_allowed(&refused, &query);
        let http = over_http(&app, "user", &body).await;
        assert_eq!(refused["errors"], http["errors"], "{query}");
    }
    assert_eq!(ids(&pool, table).await, [1], "a refused write was made");
    drop_table(&pool, table).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn an_operation_that_is_listed_is_served_over_a_websocket() {
    let table = "allowlist_socket_served";
    let (app, pool) = enforcing(table, Some(ADMIN)).await;
    let mut user = Socket::ready(listen(&app).await, as_role("user")).await;

    // Spaced differently, with the `__typename` a client adds.
    let query = format!("query Mine($n:Int){{{table}(limit:$n){{id __typename}}}}");
    let answer = user
        .run("query", json!({"query": query, "variables": {"n": 5}}))
        .await;
    assert_eq!(answer["data"][table][0]["id"], 1, "{answer}");

    let mutation =
        format!("mutation Add($id: Int!) {{ insert_{table}_one(object: {{id: $id}}) {{ id }} }}");
    let answer = user
        .run("add", json!({"query": mutation, "variables": {"id": 2}}))
        .await;
    assert_eq!(
        answer,
        json!({"data": {format!("insert_{table}_one"): {"id": 2}}})
    );
    assert_eq!(ids(&pool, table).await, [1, 2]);

    let live = json!({"query": format!("subscription {{ {table} {{ id }} }}")});
    user.subscribe("live", live).await;
    let first = user.message().await;
    assert_eq!(
        first,
        json!({"type": "next", "id": "live",
               "payload": {"data": {table: [{"id": 1}, {"id": 2}]}}})
    );
    drop_table(&pool, table).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn an_entry_for_a_role_is_that_roles_over_a_websocket() {
    let table = "allowlist_socket_roles";
    let (app, pool) = enforcing(table, Some(ADMIN)).await;
    let address = listen(&app).await;
    let staff = json!({"query": format!("{{ {table} {{ id note }} }}")});
    let rows = json!({"data": {table: [{"id": 1, "note": "one"}]}});

    let mut user = Socket::ready(address, as_role("user")).await;
    assert_not_allowed(&user.run("1", staff.clone()).await, "staff, as user");
    let mut editor = Socket::ready(address, as_role("editor")).await;
    assert_eq!(editor.run("1", staff.clone()).await, rows);
    // The role is the connection's. A header an operation carries in its
    // extensions is not one.
    let mut claimed = staff.clone();
    claimed["extensions"] = json!({"headers": {"x-hasura-role": "editor"}});
    assert_not_allowed(&user.run("2", claimed).await, "staff, claimed by user");

    // What an entry for one role allows is only that entry.
    let unlisted = json!({"query": format!("{{ {table} {{ note }} }}")});
    assert_not_allowed(
        &editor.run("2", unlisted.clone()).await,
        "unlisted, as editor",
    );

    // An administrator is not held to the list.
    let mut admin = Socket::ready(address, json!({"x-hasura-admin-secret": ADMIN})).await;
    assert_eq!(
        admin.run("1", unlisted).await,
        json!({"data": {table: [{"note": "one"}]}})
    );
    drop_table(&pool, table).await;
}

/// On a server with no admin secret nobody has a role to be exempt by, and
/// having none is not a way around the list.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_connection_without_a_role_is_held_to_the_list() {
    let table = "allowlist_socket_nobody";
    let (app, pool) = enforcing(table, None).await;
    let address = listen(&app).await;
    let unlisted = json!({"query": format!("{{ {table} {{ note }} }}")});
    let staff = json!({"query": format!("{{ {table} {{ id note }} }}")});

    for headers in [
        json!({}),
        json!({"x-hasura-role": "admin"}),
        json!({"x-hasura-role": "editor"}),
    ] {
        let mut nobody = Socket::ready(address, headers.clone()).await;
        for query in [&unlisted, &staff] {
            let answer = nobody.run("1", query.clone()).await;
            assert_not_allowed(&answer, &format!("{query} with {headers}"));
        }
    }
    drop_table(&pool, table).await;
}
