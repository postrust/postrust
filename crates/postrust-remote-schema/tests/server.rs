//! The plugin in a built application, asked over its own routes: what only the
//! server can show, from `init` to the admin secret.
//!
//! Needs `DATABASE_URL` naming a role that may `NOTIFY` and create a table. The
//! tables made here are called `remote_schema_...`, and are dropped at the end.
//!
//! ```text
//! cargo test --package postrust-remote-schema --test server -- --include-ignored
//! ```

mod stub;

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use postrust_core::AppConfig;
use postrust_remote_schema::{
    RemoteRelationship, RemoteSchema, RemoteSchemas, RemoteToRemoteRelationship,
    RemoteTypeRelationship,
};
use postrust_server::{Builder, Host};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use std::sync::Once;
use std::time::Duration;
use tower::ServiceExt;

const SECRET: &str = "the admin secret";

/// `reader` and `other` have a schema each. So has `blind`, which may not read
/// the column that orders are joined by, and `part`. `few` may read two of the
/// orders, and `tableless` none. The document is an environment variable, so every
/// test here shares one.
const PERMISSIONS: &str = r#"{"tables": {"public.no_such_table": {"permissions": {
    "reader": {"select": {"columns": "*", "filter": {}}},
    "other": {"select": {"columns": "*", "filter": {}}},
    "tableless": {"select": {"columns": "*", "filter": {}}}}},
  "public.remote_schema_orders": {"permissions": {
    "reader": {"select": {"columns": "*", "filter": {}}},
    "other": {"select": {"columns": "*", "filter": {}}},
    "part": {"select": {"columns": "*", "filter": {}}},
    "few": {"select": {"columns": "*", "filter": {"id": {"_lte": 2}}}},
    "blind": {"select": {"columns": ["id"], "filter": {}}}}}}}"#;

fn database_url() -> String {
    std::env::var("DATABASE_URL").expect("DATABASE_URL")
}

async fn build(
    remote: RemoteSchema,
    host: Host,
    adjust: impl FnOnce(&mut AppConfig),
) -> anyhow::Result<Router> {
    build_with(vec![remote], host, adjust).await
}

async fn build_with(
    remotes: Vec<RemoteSchema>,
    host: Host,
    adjust: impl FnOnce(&mut AppConfig),
) -> anyhow::Result<Router> {
    static DOCUMENT: Once = Once::new();
    DOCUMENT.call_once(|| {
        std::env::set_var("PGRST_GRAPHQL_METADATA", PERMISSIONS);
        // Seconds between two looks at the rows of a live query.
        std::env::set_var("PGRST_SUBSCRIPTION_REFRESH", "1");
    });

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
        .plugin(RemoteSchemas::new(remotes)?)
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

/// Out of the server's own reading of a request: the session of a caller whose
/// role comes from the server, and the headers it came with.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn the_server_tells_a_remote_who_is_asking_when_told_to() {
    const ANONYMOUS: &str = "reader";
    let remote = stub::start().await;
    let config = RemoteSchema::new("stub", &remote.url)
        .send_session_variables()
        .forward_client_headers()
        .roles(["reader"]);
    let app = build(config, Host::LAMBDA, |config| {
        config.hasura_unauthorized_role = Some(ANONYMOUS.to_string());
    })
    .await
    .unwrap();
    let told = |name: &str| -> Option<String> {
        let received = remote.received();
        assert_eq!(received.len(), 1);
        let headers = &received[0].headers;
        assert_eq!(headers["cookie"], "session=1");
        for (name, value) in headers {
            assert!(value != SECRET, "the admin secret went out as {name}");
        }
        assert_eq!(headers["x-hasura-role"], "reader");
        headers
            .get(name)
            .map(|value| value.to_str().unwrap().to_string())
    };

    // With the admin secret the headers are the session.
    let numbers = json!({"data": {"numbers": [1, null, 3]}});
    assert_eq!(ask(&app, Some("reader"), "{ numbers }").await, numbers);
    assert_eq!(told("x-hasura-user-id").as_deref(), Some("42"));

    // Without it they are only what the client says.
    let request = Request::post("/v1/graphql")
        .header("content-type", "application/json")
        .header("x-hasura-user-id", "999")
        .header("x-hasura-role", "admin")
        .header("x_hasura_user_id", "999")
        .header("cookie", "session=1")
        .body(Body::from(r#"{"query": "{ numbers }"}"#))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), numbers);
    assert_eq!(told("x-hasura-user-id"), None);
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

const ORDERS: &str = "remote_schema_orders";
const ITEMS: &str = "remote_schema_items";

/// Orders with a customer each, but for the fourth, and an item in each order.
/// Held for as long as a test uses them, since the tests share the tables.
async fn orders(pool: &sqlx::PgPool) -> tokio::sync::MutexGuard<'static, ()> {
    static USED: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let used = USED.lock().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TABLE IF EXISTS public.{ITEMS}, public.{ORDERS};
         CREATE TABLE public.{ORDERS} (
             id int PRIMARY KEY, customer_id int, amount numeric, note text);
         CREATE TABLE public.{ITEMS} (
             id int PRIMARY KEY, order_id int NOT NULL REFERENCES public.{ORDERS});
         INSERT INTO public.{ORDERS} VALUES
             (1, 11, 7, 'a'), (2, 12, 8, 'b'), (3, 11, 9, 'c'), (4, NULL, NULL, NULL);
         INSERT INTO public.{ITEMS} SELECT id, id FROM public.{ORDERS};"
    )))
    .execute(pool)
    .await
    .unwrap();
    used
}

async fn drop_orders(pool: &sqlx::PgPool) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TABLE public.{ITEMS}, public.{ORDERS}"
    )))
    .execute(pool)
    .await
    .unwrap();
}

/// `customer`, `said` and `label` on the orders.
fn related(url: &str) -> RemoteSchema {
    let on = |name: &str, field: &str| RemoteRelationship::new("public", ORDERS, name, field);
    RemoteSchema::new("stub", url)
        .type_prefix("Stub_")
        .relationship(on("customer", "user").column("id", "customer_id"))
        .relationship(on("said", "echo").column("number", "amount"))
        .relationship(on("label", "echo").column("text", "note"))
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn the_rows_of_a_table_have_a_field_from_the_remote() {
    let pool = sqlx::PgPool::connect(&database_url()).await.unwrap();
    let _used = orders(&pool).await;
    let remote = stub::start().await;
    let app = build(related(&remote.url), Host::LAMBDA, |_| {})
        .await
        .unwrap();
    remote.received();

    // The columns it is answered from are not asked for.
    let query = format!(
        "{{ {ORDERS}(order_by: {{id: asc}}) {{ customer {{ __typename name }} said(any: 1) }} }}"
    );
    let customer = |id: u32| json!({"__typename": "Stub_User", "name": format!("user {id}")});
    assert_eq!(
        ask(&app, None, &query).await["data"][ORDERS],
        json!([
            {"customer": customer(11), "said": {"number": 7, "any": 1}},
            {"customer": customer(12), "said": {"number": 8, "any": 1}},
            {"customer": customer(11), "said": {"number": 9, "any": 1}},
            {"customer": null, "said": null},
        ])
    );
    let received = remote.received();
    assert_eq!(received.len(), 2, "one for each of the two fields");
    assert_eq!(
        received[0].body["variables"],
        json!({"postrust__0_0": "11", "postrust__1_0": "12"})
    );

    // Through a relationship between two tables.
    let fields = ask(
        &app,
        None,
        &format!("{{ __type(name: \"{ITEMS}\") {{ fields {{ name type {{ name ofType {{ name }} }} }} }} }}"),
    )
    .await;
    let order = fields["data"]["__type"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["type"]["name"] == ORDERS || field["type"]["ofType"]["name"] == ORDERS)
        .unwrap_or_else(|| panic!("no relationship to the order in {fields}"))["name"]
        .as_str()
        .unwrap()
        .to_string();
    remote.received();
    let query =
        format!("{{ {ITEMS}(order_by: {{id: asc}}) {{ {order} {{ customer {{ id }} }} }} }}");
    let answer = ask(&app, None, &query).await;
    let ids: Vec<&Value> = answer["data"][ITEMS]
        .as_array()
        .unwrap_or_else(|| panic!("{answer}"))
        .iter()
        .map(|item| &item[&order]["customer"]["id"])
        .collect();
    assert_eq!(
        ids,
        [&json!("11"), &json!("12"), &json!("11"), &Value::Null]
    );
    assert_eq!(remote.received().len(), 1);

    drop_orders(&pool).await;
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_role_has_a_relationship_if_it_may_use_the_field_and_read_the_columns() {
    let pool = sqlx::PgPool::connect(&database_url()).await.unwrap();
    let _used = orders(&pool).await;
    let remote = stub::start().await;
    let config = related(&remote.url).roles(["reader", "blind"]).role_schema(
        "part",
        r#"schema { query: Upstream }
               type Upstream {
                   user(id: ID!): User
                   echo(number: Float, text: String @preset(value: "x-hasura-user-id")): Json
               }
               type User { name: String }
               scalar Json"#,
    );
    let app = build(config, Host::LAMBDA, |_| {}).await.unwrap();

    let query = format!("{{ __type(name: \"{ORDERS}\") {{ fields {{ name }} }} }}");
    for (role, expected) in [
        (None, vec!["customer", "said", "label"]),
        (Some("reader"), vec!["customer", "said", "label"]),
        // `label` gives the argument that this role has a preset for.
        (Some("part"), vec!["customer", "said"]),
        // May use the remote, and may not read what is sent to it.
        (Some("blind"), vec![]),
        // The other way about.
        (Some("other"), vec![]),
    ] {
        let answer = ask(&app, role, &query).await;
        let fields = answer["data"]["__type"]["fields"].as_array();
        let names: Vec<&str> = fields
            .unwrap_or_else(|| panic!("{role:?}: {answer}"))
            .iter()
            .filter_map(|field| field["name"].as_str())
            .collect();
        assert!(names.contains(&"id"), "{role:?}: {names:?}");
        for name in ["customer", "said", "label"] {
            let is_there = names.contains(&name);
            assert_eq!(is_there, expected.contains(&name), "{role:?}: {name}");
        }
    }

    remote.received();
    let first = |fields: &str| format!("{{ {ORDERS}(where: {{id: {{_eq: 1}}}}) {{ {fields} }} }}");
    // `ask` sends `x-hasura-user-id: 42`.
    assert_eq!(
        ask(&app, Some("part"), &first("customer { name } said")).await["data"][ORDERS],
        json!([{"customer": {"name": "user 11"}, "said": {"number": 7, "text": "42"}}])
    );
    assert_eq!(remote.received().len(), 2);
    for (role, fields) in [
        ("part", "customer { id }"),
        ("part", "said(text: \"1\")"),
        ("part", "label"),
        ("blind", "customer { name }"),
        ("other", "customer { name }"),
    ] {
        let answer = ask(&app, Some(role), &first(fields)).await;
        assert!(answer["errors"].is_array(), "{role}: {fields}: {answer}");
    }
    assert!(remote.received().is_empty());

    drop_orders(&pool).await;
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_relationship_in_what_a_write_returns_fails_the_write_with_it() {
    let pool = sqlx::PgPool::connect(&database_url()).await.unwrap();
    let _used = orders(&pool).await;
    let remote = stub::start().await;
    let app = build(related(&remote.url), Host::LAMBDA, |_| {})
        .await
        .unwrap();
    remote.received();
    let insert = |rows: &str| {
        format!(
            "mutation {{ insert_{ORDERS}(objects: [{rows}]) \
             {{ returning {{ id customer {{ name }} }} }} }}"
        )
    };
    let answer = ask(
        &app,
        None,
        &insert("{id: 5, customer_id: 15}, {id: 6, customer_id: 16}"),
    )
    .await;
    assert_eq!(
        answer["data"][format!("insert_{ORDERS}")]["returning"],
        json!([{"id": 5, "customer": {"name": "user 15"}},
               {"id": 6, "customer": {"name": "user 16"}}]),
        "{answer}"
    );
    assert_eq!(remote.received().len(), 1);

    let answer = ask(&app, None, &insert("{id: 7, customer_id: 666}")).await;
    assert!(answer["errors"].is_array(), "{answer}");
    assert!(answer.to_string().contains("no such user"), "{answer}");
    let written: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM public.{ORDERS} WHERE id = 7"
    )))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(written, 0, "the write stayed");

    drop_orders(&pool).await;
}

/// The remote is asked for the first answer, and again when the rows are
/// others. Between the two it is left alone.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_live_query_asks_the_remote_again_when_its_rows_change() {
    let pool = sqlx::PgPool::connect(&database_url()).await.unwrap();
    let _used = orders(&pool).await;
    let remote = stub::start().await;
    let app = build(related(&remote.url), Host::SERVER, |_| {})
        .await
        .unwrap();
    remote.received();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    let mut socket = WebSocket::open(address).await;
    socket
        .send(json!({"type": "connection_init",
                     "payload": {"headers": {"x-hasura-admin-secret": SECRET}}}))
        .await;
    assert_eq!(socket.next().await["type"], "connection_ack");
    let query = format!(
        "subscription {{ {ORDERS}(where: {{id: {{_lte: 2}}}}, order_by: {{id: asc}}) \
         {{ customer {{ id }} }} }}"
    );
    socket
        .send(json!({"id": "1", "type": "subscribe", "payload": {"query": query}}))
        .await;
    let customers = |first: &str| json!([{"customer": {"id": first}}, {"customer": {"id": "12"}}]);
    let answer = socket.next().await;
    assert_eq!(
        answer["payload"]["data"][ORDERS],
        customers("11"),
        "{answer}"
    );
    assert_eq!(remote.received().len(), 1);

    // More than one refresh, with nothing changed.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(remote.received().is_empty());

    // The column it is answered from, which the client does not ask for.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE public.{ORDERS} SET customer_id = 21 WHERE id = 1"
    )))
    .execute(&pool)
    .await
    .unwrap();
    let answer = socket.next().await;
    assert_eq!(
        answer["payload"]["data"][ORDERS],
        customers("21"),
        "{answer}"
    );
    assert_eq!(remote.received().len(), 1);

    drop(socket);
    server.abort();
    drop_orders(&pool).await;
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_relationship_on_a_table_that_is_not_there_stops_the_start() {
    let remote = stub::start().await;
    let config = RemoteSchema::new("stub", &remote.url).relationship(
        RemoteRelationship::new("public", "remote_schema_nothing", "customer", "user")
            .column("id", "customer_id"),
    );
    let refused = build(config, Host::LAMBDA, |_| {}).await.err().unwrap();
    let refused = format!("{refused:#}");
    assert!(refused.contains("remote_schema_nothing"), "{refused}");
}

/// `orders` and `ranked` on the remote's user, and `customer` on the orders.
fn joined(url: &str) -> RemoteSchema {
    RemoteSchema::new("stub", url)
        .type_prefix("Stub_")
        .type_relationship(
            RemoteTypeRelationship::array("User", "orders", "public", ORDERS)
                .on("id", "customer_id"),
        )
        .type_relationship(
            RemoteTypeRelationship::object("User", "ranked", "public", ORDERS).on("rank", "amount"),
        )
        .type_relationship(
            RemoteTypeRelationship::aggregate("User", "orders_aggregate", "public", ORDERS)
                .on("id", "customer_id"),
        )
        .relationship(
            RemoteRelationship::new("public", ORDERS, "customer", "user")
                .column("id", "customer_id"),
        )
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_remotes_object_is_joined_to_the_rows_of_a_table() {
    let pool = sqlx::PgPool::connect(&database_url()).await.unwrap();
    let _used = orders(&pool).await;
    let remote = stub::start().await;
    let app = build(joined(&remote.url), Host::LAMBDA, |_| {})
        .await
        .unwrap();
    remote.received();

    // What is joined on is asked for and is not in the answer.
    let answer = ask(
        &app,
        None,
        r#"{ user(id: "11") { name orders(order_by: {id: asc}) { id note } ranked { id } } }"#,
    )
    .await;
    assert_eq!(
        answer,
        json!({"data": {"user": {
            "name": "user 11",
            "orders": [{"id": 1, "note": "a"}, {"id": 3, "note": "c"}],
            "ranked": {"id": 1}
        }}})
    );
    let received = remote.received();
    assert_eq!(received.len(), 1);
    let query = received[0].query();
    for part in ["postrust__join_id: id", "postrust__join_rank: rank"] {
        assert!(query.contains(part), "{part}: {query}");
    }
    for part in ["orders", "ranked", "note"] {
        assert!(!query.contains(part), "{part}: {query}");
    }

    // The table's own arguments, on several at once.
    let answer = ask(
        &app,
        None,
        r#"{ user(id: "11") { id
               last: orders(order_by: {id: desc}, limit: 1) { id }
               b: orders(where: {note: {_eq: "c"}}) { id }
               none: orders(where: {customer_id: {_eq: 12}}) { id } } }"#,
    )
    .await;
    assert_eq!(
        answer,
        json!({"data": {"user": {"id": "11", "last": [{"id": 3}], "b": [{"id": 3}], "none": []}}})
    );

    // Numbers about them, for each of a list in one statement.
    let answer = ask(
        &app,
        None,
        r#"{ user(id: "11") { orders_aggregate { aggregate { count } nodes { id } }
               friends { orders_aggregate(where: {id: {_gt: 0}}) { aggregate { count } } } } }"#,
    )
    .await;
    assert_eq!(
        answer["data"]["user"]["orders_aggregate"],
        json!({"aggregate": {"count": 2}, "nodes": [{"id": 1}, {"id": 3}]}),
        "{answer}"
    );
    assert!(answer["errors"].is_null(), "{answer}");
    for friend in answer["data"]["user"]["friends"].as_array().unwrap() {
        assert!(
            friend["orders_aggregate"]["aggregate"]["count"].is_number(),
            "{answer}"
        );
    }

    // By way of a fragment, on what is behind a union, and with no row.
    let answer = ask(
        &app,
        None,
        r#"{ user(id: "12") { ...F friends { ...F } } things { ... on Stub_User { ...F } } }
           fragment F on Stub_User { ... { orders { id } } }"#,
    )
    .await;
    let nothing = json!({"orders": []});
    assert_eq!(
        answer,
        json!({"data": {
            "user": {"orders": [{"id": 2}], "friends": [nothing, nothing]},
            "things": [nothing, {}]
        }})
    );
    drop_orders(&pool).await;
}

/// From the table to the remote and back, and on.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn the_two_kinds_of_relationship_lead_into_each_other() {
    let pool = sqlx::PgPool::connect(&database_url()).await.unwrap();
    let _used = orders(&pool).await;
    let remote = stub::start().await;
    let app = build(joined(&remote.url), Host::LAMBDA, |_| {})
        .await
        .unwrap();
    remote.received();
    let query = format!(
        "{{ {ORDERS}(order_by: {{id: asc}}) {{ id customer {{
             orders(order_by: {{id: asc}}) {{ id customer {{ name }} }} }} }} }}"
    );
    let of = |id: u32, orders: &[u32]| {
        let orders: Vec<Value> = orders
            .iter()
            .map(|order| json!({"id": order, "customer": {"name": format!("user {id}")}}))
            .collect();
        json!({ "orders": orders })
    };
    let answer = ask(&app, None, &query).await;
    assert_eq!(
        answer["data"][ORDERS],
        json!([
            {"id": 1, "customer": of(11, &[1, 3])},
            {"id": 2, "customer": of(12, &[2])},
            {"id": 3, "customer": of(11, &[1, 3])},
            {"id": 4, "customer": null},
        ]),
        "{answer}"
    );
    let received = remote.received();
    assert!(
        received[0].query().contains("postrust__join_id: id"),
        "{}",
        received[0].query()
    );

    // In what a write returns, the rows are read in the write's transaction.
    let answer = ask(
        &app,
        None,
        &format!(
            "mutation {{ insert_{ORDERS}(objects: [{{id: 5, customer_id: 11}}]) \
             {{ returning {{ id customer {{ orders(order_by: {{id: asc}}) {{ id }} }} }} }} }}"
        ),
    )
    .await;
    assert_eq!(
        answer["data"][format!("insert_{ORDERS}")]["returning"],
        json!([{"id": 5, "customer": {"orders": [{"id": 1}, {"id": 3}, {"id": 5}]}}]),
        "{answer}"
    );
    drop_orders(&pool).await;
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_role_is_joined_to_the_rows_it_may_read() {
    let pool = sqlx::PgPool::connect(&database_url()).await.unwrap();
    let _used = orders(&pool).await;
    let remote = stub::start().await;
    let roles = ["reader", "few", "blind", "tableless"];
    let config = joined(&remote.url).roles(roles).role_schema(
        "part",
        // Without the `rank` that `ranked` joins on.
        "schema { query: Upstream } type Upstream { user(id: ID!): User }
         type User { id: ID! name: String }",
    );
    let app = build(config, Host::LAMBDA, |_| {}).await.unwrap();
    remote.received();

    let user = |fields: &str| format!(r#"{{ user(id: "11") {{ {fields} }} }}"#);
    let all = "orders(order_by: {id: asc}) { id }";
    let widened = "orders(where: {_or: [{id: {_gt: 0}}, {customer_id: {_eq: 12}}]}) { id }";
    for (role, fields, expected) in [
        ("reader", all, json!([{"id": 1}, {"id": 3}])),
        ("part", all, json!([{"id": 1}, {"id": 3}])),
        ("few", all, json!([{"id": 1}])),
        ("few", widened, json!([{"id": 1}])),
    ] {
        let answer = ask(&app, Some(role), &user(fields)).await;
        assert_eq!(
            answer,
            json!({"data": {"user": {"orders": expected}}}),
            "{role}"
        );
    }

    remote.received();
    for (role, fields) in [
        // May read the table, and not the column joined on.
        ("blind", all),
        ("tableless", all),
        ("tableless", "ranked { id }"),
        ("part", "ranked { id }"),
    ] {
        let answer = ask(&app, Some(role), &user(fields)).await;
        assert_eq!(
            answer["errors"][0]["extensions"]["code"], "validation-failed",
            "{role}: {fields}: {answer}"
        );
    }
    assert!(remote.received().is_empty());
    // They have the rest of it.
    for role in roles {
        let answer = ask(&app, Some(role), &user("name")).await;
        assert_eq!(answer, json!({"data": {"user": {"name": "user 11"}}}));
    }
    drop_orders(&pool).await;
}

/// From one remote to another, from there to a table, and from its rows back to
/// the first: remote, remote, table, remote.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_relationship_between_remotes_leads_on_through_a_table() {
    let pool = sqlx::PgPool::connect(&database_url()).await.unwrap();
    let _used = orders(&pool).await;
    let (first, second) = (stub::start().await, stub::start().await);
    let remotes = vec![
        RemoteSchema::new("first", &first.url)
            .roles(["reader", "few", "tableless"])
            .remote_relationship(
                RemoteToRemoteRelationship::new("User", "peer", "second", "user").field("id", "id"),
            )
            .relationship(
                RemoteRelationship::new("public", ORDERS, "customer", "user")
                    .column("id", "customer_id"),
            ),
        RemoteSchema::new("second", &second.url)
            .type_prefix("Second_")
            .namespace("second")
            .roles(["reader", "few", "tableless"])
            .type_relationship(
                RemoteTypeRelationship::array("User", "orders", "public", ORDERS)
                    .on("id", "customer_id"),
            ),
    ];
    let app = build_with(remotes, Host::LAMBDA, |_| {}).await.unwrap();
    first.received();
    second.received();

    let query = r#"{ user(id: "11") { name peer { __typename
        orders(order_by: {id: asc}) { id customer { name peer { id } } } } } }"#;
    let of = |orders: &[u32]| {
        let orders: Vec<Value> = orders
            .iter()
            .map(|id| json!({"id": id, "customer": {"name": "user 11", "peer": {"id": "11"}}}))
            .collect();
        json!({"data": {"user": {"name": "user 11",
            "peer": {"__typename": "Second_User", "orders": orders}}}})
    };
    assert_eq!(ask(&app, None, query).await, of(&[1, 3]));
    // One request each time a remote is come to, for however many orders.
    let (to_first, to_second) = (first.received(), second.received());
    assert_eq!((to_first.len(), to_second.len()), (2, 2));
    assert!(to_second[0].query().contains("postrust__join_id: id"));
    for part in ["orders", "customer", "peer"] {
        for sent in to_first.iter().chain(&to_second) {
            assert!(!sent.query().contains(part), "{part}: {}", sent.query());
        }
    }

    assert_eq!(ask(&app, Some("reader"), query).await, of(&[1, 3]));
    assert_eq!(ask(&app, Some("few"), query).await, of(&[1]));
    let answer = ask(&app, Some("tableless"), query).await;
    assert!(answer["errors"].is_array(), "{answer}");
    let answer = ask(
        &app,
        Some("tableless"),
        r#"{ user(id: "1") { peer { id } } }"#,
    )
    .await;
    assert_eq!(answer, json!({"data": {"user": {"peer": {"id": "1"}}}}));

    // From the table's side, and a customer that is null.
    let answer = ask(
        &app,
        None,
        &format!("{{ {ORDERS}(order_by: {{id: asc}}) {{ customer {{ peer {{ name }} }} }} }}"),
    )
    .await;
    let peer = |id: u32| json!({"customer": {"peer": {"name": format!("user {id}")}}});
    assert_eq!(
        answer["data"][ORDERS],
        json!([peer(11), peer(12), peer(11), {"customer": null}]),
        "{answer}"
    );
    drop_orders(&pool).await;
}

/// PostgreSQL's types are not GraphQL's, and what the remote gave may not be a
/// value of the column's at all.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_key_is_compared_as_the_columns_type() {
    let pool = sqlx::PgPool::connect(&database_url()).await.unwrap();
    let _used = orders(&pool).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "UPDATE public.{ORDERS} SET note = '7' WHERE id = 2"
    )))
    .execute(&pool)
    .await
    .unwrap();
    let remote = stub::start().await;
    let to = |name: &str| RemoteTypeRelationship::object("User", name, "public", ORDERS);
    let config = RemoteSchema::new("stub", &remote.url)
        .type_relationship(to("by_text").on("rank", "note"))
        .type_relationship(to("by_both").on("rank", "note").on("id", "customer_id"))
        .type_relationship(to("by_word").on("name", "customer_id"));
    let app = build(config, Host::LAMBDA, |_| {}).await.unwrap();

    let query = r#"{ a: user(id: "11") { by_text { id } by_both { id } }
                     b: user(id: "12") { by_both { id } } }"#;
    assert_eq!(
        ask(&app, None, query).await,
        json!({"data": {"a": {"by_text": {"id": 2}, "by_both": null},
                        "b": {"by_both": {"id": 2}}}})
    );
    let answer = ask(&app, None, r#"{ user(id: "11") { by_word { id } } }"#).await;
    assert!(answer["errors"].is_array(), "{answer}");
    assert!(answer["data"].is_null(), "{answer}");
    drop_orders(&pool).await;
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_relationship_to_a_table_that_is_not_there_stops_the_start() {
    let remote = stub::start().await;
    let config = RemoteSchema::new("stub", &remote.url).type_relationship(
        RemoteTypeRelationship::array("User", "orders", "public", "remote_schema_nothing")
            .on("id", "customer_id"),
    );
    let refused = build(config, Host::LAMBDA, |_| {}).await.err().unwrap();
    let refused = format!("{refused:#}");
    assert!(
        refused.contains("remote_schema_nothing") && refused.contains("User.orders"),
        "{refused}"
    );
}

/// As much of a WebSocket client as a live query takes.
struct WebSocket(tokio::net::TcpStream);

impl WebSocket {
    async fn open(address: std::net::SocketAddr) -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let handshake = format!(
            "GET /v1/graphql/ws HTTP/1.1\r\nHost: {address}\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: graphql-transport-ws\r\n\r\n"
        );
        stream.write_all(handshake.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
        }
        assert!(head.starts_with(b"HTTP/1.1 101"));
        Self(stream)
    }

    async fn send(&mut self, message: Value) {
        use tokio::io::AsyncWriteExt;
        let payload = message.to_string();
        // Text, whole; masked with zeroes, its length in two bytes.
        let mut frame = vec![0x81, 0x80 | 126];
        frame.extend_from_slice(&u16::try_from(payload.len()).unwrap().to_be_bytes());
        frame.extend_from_slice(&[0; 4]);
        frame.extend_from_slice(payload.as_bytes());
        self.0.write_all(&frame).await.unwrap();
    }

    /// The next message, which has to come within a while.
    async fn next(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(20), self.read())
            .await
            .expect("no message came")
    }

    async fn read(&mut self) -> Value {
        use tokio::io::AsyncReadExt;
        loop {
            let opcode = self.0.read_u8().await.unwrap() & 0x0f;
            let length = match self.0.read_u8().await.unwrap() & 0x7f {
                126 => u64::from(self.0.read_u16().await.unwrap()),
                127 => self.0.read_u64().await.unwrap(),
                length => u64::from(length),
            };
            let mut body = vec![0; usize::try_from(length).unwrap()];
            self.0.read_exact(&mut body).await.unwrap();
            assert_ne!(opcode, 0x8, "the server closed the connection");
            if opcode == 0x1 {
                return serde_json::from_slice(&body).unwrap();
            }
        }
    }
}
