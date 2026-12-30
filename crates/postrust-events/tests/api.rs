//! Changes made through the API, and not in SQL as the other tests make them:
//! what an event says of a write by REST and by GraphQL, that one is captured
//! exactly when its row is written, and that delivery outlives its connections.
//! With the actions plugin beside it, which keeps its calls in the same schema.
//!
//! Needs `DATABASE_URL` to name a superuser on PostgreSQL 13 or later:
//!
//! ```text
//! cargo test --package postrust-events --test api -- --include-ignored
//! ```

use axum::body::Body;
use axum::extract::State;
use axum::http::Request;
use axum::routing::post;
use axum::{Json, Router};
use jsonwebtoken::{encode, EncodingKey, Header as TokenHeader};
use postrust_actions::{Action, Actions, ObjectType};
use postrust_core::AppConfig;
use postrust_events::{sql, EventTrigger, EventTriggers, Operation};
use postrust_server::{Builder, Host};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use sqlx::{AssertSqlSafe, PgPool};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tower::ServiceExt;

const SECRET: &str = "reallyreallyreallyreallyverysafe";
const ALL: [Operation; 3] = [Operation::Insert, Operation::Update, Operation::Delete];

/// The document reaches the server through the environment, and roles and the
/// outbox are the whole database's.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

type Received = Arc<Mutex<Vec<Value>>>;

/// A webhook for events and a handler for actions: it answers both.
async fn webhook() -> (String, Received) {
    let received = Received::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let router = Router::new()
        .route(
            "/",
            post(
                |State(seen): State<Received>, Json(body): Json<Value>| async move {
                    seen.lock().unwrap().push(body);
                    Json(json!({"id": "7"}))
                },
            ),
        )
        .with_state(received.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (url, received)
}

struct Server {
    app: Router,
    pool: PgPool,
    schema: &'static str,
    received: Received,
    _used: tokio::sync::MutexGuard<'static, ()>,
}

impl Server {
    /// `shops` and the `orders` of each, both watched. The server connects as
    /// `events_api`, which may do what the SQL of the two crates grants it.
    async fn new(schema: &'static str) -> Self {
        let used = ONE_AT_A_TIME.lock().await;
        let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
        let pool = PgPool::connect(&url).await.unwrap();
        let (hook, received) = webhook().await;
        let triggers: Vec<EventTrigger> = ["shops", "orders"]
            .iter()
            .map(|table| {
                let mut trigger =
                    EventTrigger::new(format!("{schema}-{table}"), *table, ALL.to_vec(), &hook);
                trigger.schema = schema.to_string();
                trigger
            })
            .collect();

        let mut script = format!(
            "BEGIN; SELECT pg_advisory_xact_lock(8100081);
             DO $$ BEGIN
                 IF to_regrole('events_api') IS NULL THEN
                     CREATE ROLE events_api LOGIN NOINHERIT PASSWORD 'api';
                     CREATE ROLE events_api_user NOLOGIN;
                     GRANT events_api_user TO events_api;
                 END IF;
             END $$;
             {}{}{}{}
             DROP SCHEMA IF EXISTS {schema} CASCADE; CREATE SCHEMA {schema};
             CREATE TABLE {schema}.shops (id int PRIMARY KEY, name text NOT NULL);
             CREATE TABLE {schema}.orders (
                 id int PRIMARY KEY, shop_id int NOT NULL REFERENCES {schema}.shops ON DELETE CASCADE,
                 code text CONSTRAINT orders_code_key UNIQUE, total numeric CHECK (total >= 0));
             INSERT INTO {schema}.shops VALUES (1, 'one');
             INSERT INTO {schema}.orders VALUES (1, 1, 'a', 1), (2, 1, 'b', 2);
             GRANT USAGE ON SCHEMA {schema} TO events_api_user;
             GRANT ALL ON ALL TABLES IN SCHEMA {schema} TO events_api_user;
             DELETE FROM postrust.event_log WHERE schema_name = '{schema}';
             DELETE FROM postrust.action_log;",
            postrust_actions::sql::install_sql(),
            sql::install_sql(),
            sql::grant_sql("events_api").unwrap(),
            postrust_actions::sql::grant_sql("events_api").unwrap(),
        );
        for trigger in &triggers {
            script.push_str(&sql::create_trigger_sql(trigger).unwrap());
        }
        script.push_str("COMMIT;");
        sqlx::raw_sql(AssertSqlSafe(script))
            .execute(&pool)
            .await
            .unwrap();

        let all = json!({"select": {"columns": "*", "filter": {}}, "insert": {"columns": "*", "check": {}},
                         "update": {"columns": "*", "filter": {}}, "delete": {"filter": {}}});
        let document = json!({"tables": {
            format!("{schema}.shops"): {"name": "shops", "permissions": {"clerk": all}},
            format!("{schema}.orders"): {"name": "orders", "permissions": {"clerk": all}},
        }});
        std::env::set_var("PGRST_GRAPHQL_METADATA", document.to_string());
        let mut config = AppConfig::default();
        let at = url.split_once('@').expect("a user in DATABASE_URL").1;
        config.db_uri = format!("postgres://events_api:api@{at}");
        config.db_schemas = vec![schema.to_string()];
        config.db_anon_role = Some("events_api_user".to_string());
        config.jwt_secret = Some(SECRET.to_string());
        config.db_pool_size = 5;
        let made = ObjectType::new("Made").field("id", "ID!");
        let actions = Actions::new(
            [
                Action::asynchronous("later", &hook)
                    .argument("n", "Int")
                    .returns("Made!")
                    .roles(["clerk"]),
                Action::mutation("at_once", &hook)
                    .argument("n", "Int")
                    .returns("Made!")
                    .roles(["clerk"]),
            ],
            [made.into()],
        )
        .unwrap();
        let app = Builder::new(config, Host::SERVER)
            .plugin(EventTriggers::new(triggers).unwrap())
            .plugin(actions)
            .build()
            .await
            .unwrap()
            .router;
        std::env::remove_var("PGRST_GRAPHQL_METADATA");
        Self {
            app,
            pool,
            schema,
            received,
            _used: used,
        }
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        prefer: &str,
        user: Option<&str>,
        body: Value,
    ) -> (u16, String) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .header("prefer", prefer);
        if let Some(user) = user {
            request = request.header("authorization", format!("Bearer {}", token(user)));
        }
        let request = request.body(Body::from(body.to_string())).unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    async fn rest(&self, method: &str, path: &str, user: Option<&str>, body: Value) {
        let (status, answer) = self
            .send(
                method,
                &format!("/api/{path}"),
                "return=minimal",
                user,
                body,
            )
            .await;
        assert!(
            (200..300).contains(&status),
            "{method} {path}: {status} {answer}"
        );
    }

    async fn graphql(&self, user: &str, query: &str) -> Value {
        let (_, body) = self
            .send(
                "POST",
                "/v1/graphql",
                "",
                Some(user),
                json!({ "query": query }),
            )
            .await;
        serde_json::from_str(&body).unwrap()
    }

    /// The events delivered since the last call, once there are `count`, and
    /// after long enough for one too many to have come.
    async fn events(&self, count: usize) -> Vec<Value> {
        let since = Instant::now();
        let is_event = |body: &Value| body.get("event").is_some();
        while self
            .received
            .lock()
            .unwrap()
            .iter()
            .filter(|b| is_event(b))
            .count()
            < count
            && since.elapsed() < Duration::from_secs(20)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut events: Vec<Value> = Vec::new();
        self.received.lock().unwrap().retain(|body| {
            if is_event(body) {
                events.push(body.clone());
            }
            !is_event(body)
        });
        assert_eq!(events.len(), count, "{events:#?}");
        // Delivery is in no order.
        events.sort_by_key(what);
        events
    }

    async fn count(&self, table: &str) -> i64 {
        let query = format!("SELECT count(*) FROM {table}");
        sqlx::query_scalar(AssertSqlSafe(query))
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

fn token(user: &str) -> String {
    let claims = json!({
        "role": "events_api_user", "sub": user, "exp": 4_102_444_800_u64,
        "x-hasura-default-role": "clerk", "x-hasura-allowed-roles": ["clerk"], "x-hasura-user-id": user,
    });
    encode(
        &TokenHeader::default(),
        &claims,
        &EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .unwrap()
}

/// `INSERT orders 3`, of an event.
fn what(event: &Value) -> String {
    let data = &event["event"]["data"];
    let row = if data["new"].is_null() {
        &data["old"]
    } else {
        &data["new"]
    };
    let (op, table) = (&event["event"]["op"], &event["table"]["name"]);
    format!(
        "{} {} {}",
        op.as_str().unwrap(),
        table.as_str().unwrap(),
        row["id"]
    )
}

fn whats(events: &[Value]) -> Vec<String> {
    events.iter().map(what).collect()
}

fn user(event: &Value) -> &Value {
    &event["event"]["session_variables"]["x-hasura-user-id"]
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn every_write_of_the_api_is_an_event_with_who_made_it() {
    let server = Server::new("events_api_writes").await;

    server
        .rest(
            "POST",
            "orders",
            Some("2"),
            json!([{"id": 3, "shop_id": 1, "total": "1.50"}, {"id": 4, "shop_id": 1, "total": null}]),
        )
        .await;
    let events = server.events(2).await;
    assert_eq!(whats(&events), ["INSERT orders 3", "INSERT orders 4"]);
    assert_eq!(
        events[0]["event"]["data"]["new"]["total"].to_string(),
        "1.50"
    );
    assert!(events.iter().all(|event| user(event) == "2"), "{events:#?}");
    // No credential goes with them.
    assert!(!json!(events).to_string().contains(&token("2")));

    // On the same few connections, with nothing left over from the last caller.
    server
        .rest("PATCH", "orders?id=eq.3", None, json!({"total": 5}))
        .await;
    let events = server.events(1).await;
    assert_eq!(whats(&events), ["UPDATE orders 3"]);
    assert!(user(&events[0]).is_null(), "{events:#?}");
    assert_eq!(
        events[0]["event"]["data"]["old"]["total"].to_string(),
        "1.50"
    );

    let answer = server
        .graphql("3", "mutation { insert_shops_one(object: {id: 2, name: \"two\", orders: {data: [{id: 5}, {id: 6}]}}) { id } }")
        .await;
    assert!(answer["errors"].is_null(), "{answer}");
    let events = server.events(3).await;
    assert_eq!(
        whats(&events),
        ["INSERT orders 5", "INSERT orders 6", "INSERT shops 2"]
    );
    for event in &events {
        assert_eq!(
            event["event"]["session_variables"],
            json!({"x-hasura-role": "clerk", "x-hasura-user-id": "3"})
        );
    }

    let answer = server
        .graphql("3", "mutation { update_orders_many(updates: [{where: {id: {_eq: 5}}, _set: {total: 1}}, {where: {id: {_eq: 6}}, _set: {total: 2}}]) { affected_rows } }")
        .await;
    assert!(answer["errors"].is_null(), "{answer}");
    assert_eq!(
        whats(&server.events(2).await),
        ["UPDATE orders 5", "UPDATE orders 6"]
    );

    // Over a row that is there an upsert is an update, and one that leaves it
    // alone is nothing.
    for (columns, expected) in [("[total]", vec!["UPDATE orders 1"]), ("[]", vec![])] {
        let answer = server
            .graphql("3", &format!("mutation {{ insert_orders(objects: [{{id: 9, shop_id: 1, code: \"a\", total: 8}}], on_conflict: {{constraint: orders_code_key, update_columns: {columns}}}) {{ affected_rows }} }}"))
            .await;
        assert!(answer["errors"].is_null(), "{answer}");
        assert_eq!(whats(&server.events(expected.len()).await), expected);
    }
    let merge = "resolution=merge-duplicates";
    let row = json!([{"id": 2, "shop_id": 1, "code": "b", "total": 9}]);
    assert!(
        server
            .send("POST", "/api/orders", merge, Some("2"), row)
            .await
            .0
            < 300
    );
    assert_eq!(whats(&server.events(1).await), ["UPDATE orders 2"]);

    // What a delete cascades to is deleted by the same caller.
    server
        .rest("DELETE", "shops?id=eq.2", Some("4"), Value::Null)
        .await;
    let events = server.events(3).await;
    assert_eq!(
        whats(&events),
        ["DELETE orders 5", "DELETE orders 6", "DELETE shops 2"]
    );
    assert!(events.iter().all(|event| user(event) == "4"), "{events:#?}");
}

/// An event, a queued call and the row are one transaction's: all or none.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_write_that_is_undone_leaves_no_event_and_no_call() {
    let server = Server::new("events_api_undone").await;
    let good = "ok: insert_orders_one(object: {id: 3, shop_id: 1}) { id } later(n: 1)";
    let bad = "bad: insert_orders_one(object: {id: 4, shop_id: 1, total: -1}) { id }";
    for query in [
        format!("mutation {{ {good} {bad} }}"),
        format!("mutation {{ {good} at_once(n: 1) {{ id }} {bad} }}"),
    ] {
        let answer = server.graphql("2", &query).await;
        assert!(answer["errors"].is_array(), "{query}: {answer}");
    }
    let rows = json!([{"id": 3, "shop_id": 1, "total": 1}, {"id": 4, "shop_id": 1, "total": -1}]);
    assert_eq!(
        server
            .send("POST", "/api/orders", "", Some("2"), rows)
            .await
            .0,
        400
    );
    // Asked not to be kept, and answered as if it had been.
    server.events(0).await;
    assert_eq!(
        server
            .count(&format!(
                "postrust.event_log WHERE schema_name = '{}'",
                server.schema
            ))
            .await,
        0
    );
    assert_eq!(server.count("postrust.action_log").await, 0);

    // The control: without the bad one there is one of each.
    let answer = server.graphql("2", &format!("mutation {{ {good} }}")).await;
    let id = answer["data"]["later"]
        .as_str()
        .unwrap_or_else(|| panic!("{answer}"))
        .to_string();
    assert_eq!(whats(&server.events(1).await), ["INSERT orders 3"]);
    settled(&server, &id).await;
}

async fn settled(server: &Server, id: &str) {
    let since = Instant::now();
    loop {
        let answer = server
            .graphql(
                "2",
                &format!("{{ later(id: \"{id}\") {{ output {{ id }} errors }} }}"),
            )
            .await;
        if answer["data"]["later"]["output"] == json!({"id": "7"}) {
            return;
        }
        assert!(since.elapsed() < Duration::from_secs(30), "{answer}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The database going away for a moment costs time, and no event or call.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn delivery_goes_on_after_every_connection_is_lost() {
    let server = Server::new("events_api_lost").await;
    server
        .rest("POST", "orders", Some("2"), json!({"id": 3, "shop_id": 1}))
        .await;
    server.events(1).await;

    for id in 4..7 {
        let gone: i64 = sqlx::query_scalar(
            "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE usename = 'events_api'",
        )
        .fetch_one(&server.pool)
        .await
        .unwrap();
        assert!(gone > 0);
        // Written while the server has nobody listening.
        let insert = format!("INSERT INTO {}.orders VALUES ({id}, 1)", server.schema);
        sqlx::raw_sql(AssertSqlSafe(insert))
            .execute(&server.pool)
            .await
            .unwrap();
        assert_eq!(
            whats(&server.events(1).await),
            [format!("INSERT orders {id}")]
        );
    }
    let answer = server.graphql("2", "mutation { later(n: 1) }").await;
    let id = answer["data"]["later"]
        .as_str()
        .unwrap_or_else(|| panic!("{answer}"))
        .to_string();
    settled(&server, &id).await;
}
