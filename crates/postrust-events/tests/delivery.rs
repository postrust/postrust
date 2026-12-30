//! Row changes delivered to a webhook, end to end: the generated SQL applied to
//! a database, the plugin built into an application, and an HTTP server in this
//! process as the webhook.
//!
//! Needs `DATABASE_URL` to name a superuser on PostgreSQL 13 or later. Each
//! test has a schema and trigger names of its own, and they share the outbox
//! in the `postrust` schema. Run with:
//!
//! ```text
//! cargo test --package postrust-events --test delivery -- --include-ignored
//! ```

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use postrust_core::AppConfig;
use postrust_events::{
    sql, ConfigError, CronTrigger, EventTrigger, EventTriggers, Header, Operation, Worker,
};
use postrust_server::{Builder, Host};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use sqlx::{AssertSqlSafe, PgPool};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn database_url() -> String {
    std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/postrust_test".to_string())
}

/// What the webhook answers to its nth request, counted from 0.
type Answer = fn(usize) -> Response;

/// An HTTP server that remembers what it was sent.
#[derive(Clone)]
struct Webhook {
    received: Arc<Mutex<Vec<(HeaderMap, Value)>>>,
    answer: Answer,
    url: String,
}

impl Webhook {
    async fn start(answer: Answer) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let webhook = Webhook {
            received: Arc::default(),
            answer,
            url: format!("http://{}/hook", listener.local_addr().unwrap()),
        };
        let router = Router::new()
            .route("/hook", post(Self::receive))
            // Where a redirect points. Nothing should arrive.
            .route("/elsewhere", post(Self::receive).get(Self::followed))
            .with_state(webhook.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        webhook
    }

    async fn receive(
        State(webhook): State<Webhook>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Response {
        let mut received = webhook.received.lock().unwrap();
        received.push((headers, body));
        (webhook.answer)(received.len() - 1)
    }

    async fn followed(State(webhook): State<Webhook>) {
        let mut received = webhook.received.lock().unwrap();
        received.push((HeaderMap::new(), json!("a redirect was followed")));
    }

    fn received(&self) -> Vec<(HeaderMap, Value)> {
        self.received.lock().unwrap().clone()
    }
}

fn ok(_: usize) -> Response {
    "thanks".into_response()
}

async fn admin() -> PgPool {
    PgPoolOptions::new()
        .max_connections(3)
        .connect(&database_url())
        .await
        .unwrap()
}

async fn run(pool: &PgPool, sql: String) {
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

/// The outbox, and `schema` holding only an `orders` table watched by
/// `triggers`, with nothing left over from an earlier run.
async fn install(pool: &PgPool, schema: &str, triggers: &[EventTrigger]) {
    let mut script = format!(
        // Tests run at once, and two `CREATE ... IF NOT EXISTS` can collide.
        "BEGIN; SELECT pg_advisory_xact_lock(8100081);
         {}
         DROP SCHEMA IF EXISTS {schema} CASCADE;
         CREATE SCHEMA {schema};
         CREATE TABLE {schema}.orders (id int PRIMARY KEY, total numeric, note text);\n",
        sql::install_sql()
    );
    for trigger in triggers {
        script.push_str(&sql::create_trigger_sql(trigger).unwrap());
        script.push_str(&format!(
            "DELETE FROM postrust.event_log WHERE trigger_name = '{}';\n",
            trigger.name
        ));
    }
    script.push_str("COMMIT;");
    run(pool, script).await;
}

fn trigger(name: &str, schema: &str, operations: Vec<Operation>, hook: &Webhook) -> EventTrigger {
    let mut trigger = EventTrigger::new(name, "orders", operations, &hook.url);
    trigger.schema = schema.to_string();
    trigger
}

/// Build an application with the plugin. Its worker runs until the test's
/// runtime is dropped.
async fn serve(url: String, schema: &str, triggers: Vec<EventTrigger>) {
    try_serve(url, schema, triggers).await.unwrap();
}

/// The same, for a start that may be refused.
async fn try_serve(url: String, schema: &str, triggers: Vec<EventTrigger>) -> anyhow::Result<()> {
    let mut config = AppConfig::default();
    config.db_uri = url;
    config.db_schemas = vec![schema.to_string()];
    config.db_pool_size = 5;
    Builder::new(config, Host::SERVER)
        .plugin(EventTriggers::new(triggers).unwrap())
        .build()
        .await
        .map(drop)
}

/// The status and tries of each event of `trigger`, oldest first.
async fn events(pool: &PgPool, trigger: &str) -> Vec<(String, i32)> {
    sqlx::query_as(
        "SELECT status, tries FROM postrust.event_log WHERE trigger_name = $1
         ORDER BY created_at, id",
    )
    .bind(trigger)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The attempt number, status and response of each attempt for `trigger`.
async fn attempts(pool: &PgPool, trigger: &str) -> Vec<(i32, Option<i32>, String)> {
    sqlx::query_as(
        "SELECT i.attempt, i.status_code, i.response
         FROM postrust.event_invocation_log i
         JOIN postrust.event_log e ON e.id = i.event_id
         WHERE e.trigger_name = $1 ORDER BY i.id",
    )
    .bind(trigger)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Wait until the events of `trigger` are exactly `expected`.
async fn settled(pool: &PgPool, trigger: &str, expected: &[(&str, i32)]) {
    let expected: Vec<(String, i32)> = expected.iter().map(|(s, n)| (s.to_string(), *n)).collect();
    let started = Instant::now();
    loop {
        let now = events(pool, trigger).await;
        if now == expected {
            return;
        }
        if started.elapsed() > Duration::from_secs(40) {
            assert_eq!(now, expected, "still so after {:?}", started.elapsed());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn an_insert_is_delivered() {
    let (schema, name) = ("events_insert", "it-insert");
    let hook = Webhook::start(ok).await;
    let mut trigger = trigger(name, schema, vec![Operation::Insert], &hook);
    trigger.headers = vec![Header::new("x-token", "sesame")];
    let pool = admin().await;
    install(&pool, schema, std::slice::from_ref(&trigger)).await;
    // Applying it again changes nothing.
    run(&pool, sql::create_trigger_sql(&trigger).unwrap()).await;

    serve(database_url(), schema, vec![trigger]).await;
    // Past the look every loop takes when it starts, so that what finds the
    // event is the notification.
    tokio::time::sleep(Duration::from_secs(1)).await;

    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('hasura.session', $1, true)")
        .bind(r#"{"x-hasura-role": "user", "x-hasura-user-id": "7"}"#)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::raw_sql("INSERT INTO events_insert.orders VALUES (1, 12.50, 'a')")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let committed = Instant::now();

    settled(&pool, name, &[("delivered", 1)]).await;
    assert!(
        committed.elapsed() < Duration::from_secs(3),
        "found by the poll and not the notification: {:?}",
        committed.elapsed()
    );

    let received = hook.received();
    assert_eq!(received.len(), 1);
    let (headers, body) = &received[0];
    assert_eq!(headers["x-token"], "sesame");
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(body["trigger"], json!({"name": name}));
    assert_eq!(body["table"], json!({"schema": schema, "name": "orders"}));
    assert_eq!(body["event"]["op"], "INSERT");
    assert_eq!(body["event"]["data"]["old"], Value::Null);
    assert_eq!(body["event"]["data"]["new"]["note"], "a");
    // The digits PostgreSQL holds, trailing zero included.
    assert_eq!(body["event"]["data"]["new"]["total"].to_string(), "12.50");
    assert_eq!(
        body["event"]["session_variables"],
        json!({"x-hasura-role": "user", "x-hasura-user-id": "7"})
    );
    assert_eq!(
        body["delivery_info"],
        json!({"current_retry": 0, "max_retries": 0})
    );
    assert_eq!(
        attempts(&pool, name).await,
        [(1, Some(200), "thanks".into())]
    );

    // The log has the header's name and not its value.
    let logged: String = sqlx::query_scalar(
        "SELECT i.request::text FROM postrust.event_invocation_log i
         JOIN postrust.event_log e ON e.id = i.event_id WHERE e.trigger_name = $1",
    )
    .bind(name)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(logged.contains("x-token"), "{logged}");
    assert!(!logged.contains("sesame"), "{logged}");
}

/// The roles a deployment has: one that writes and knows nothing of the
/// outbox, and one the server connects as that can only deliver.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn neither_role_needs_more_than_it_is_granted() {
    let (schema, name) = ("events_roles", "it-roles");
    let hook = Webhook::start(ok).await;
    let trigger = trigger(
        name,
        schema,
        vec![Operation::Update, Operation::Delete],
        &hook,
    );
    let pool = admin().await;
    install(&pool, schema, std::slice::from_ref(&trigger)).await;
    run(
        &pool,
        format!(
            "DO $$ BEGIN
                 IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'events_test_server') THEN
                     CREATE ROLE events_test_server LOGIN PASSWORD 'events_test';
                     CREATE ROLE events_test_writer;
                 END IF;
             END $$;
             GRANT USAGE ON SCHEMA events_roles TO events_test_server, events_test_writer;
             GRANT ALL ON events_roles.orders TO events_test_writer;
             INSERT INTO events_roles.orders VALUES (1, 1, 'a');
             {}",
            sql::grant_sql("events_test_server").unwrap()
        ),
    )
    .await;

    let (_, address) = database_url()
        .rsplit_once('@')
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .unwrap();
    serve(
        format!("postgres://events_test_server:events_test@{address}"),
        schema,
        vec![trigger],
    )
    .await;

    let mut tx = pool.begin().await.unwrap();
    // As REST leaves it: claims, and no session variables.
    sqlx::raw_sql(
        r#"SELECT set_config('request.jwt.claims', '{"role": "events_test_writer"}', true);
           SET LOCAL ROLE events_test_writer;
           UPDATE events_roles.orders SET note = 'b'"#,
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    settled(&pool, name, &[("delivered", 1)]).await;

    // A setting that is not JSON does not refuse the write.
    let mut tx = pool.begin().await.unwrap();
    sqlx::raw_sql(
        "SELECT set_config('hasura.session', 'not json', true);
         DELETE FROM events_roles.orders",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    settled(&pool, name, &[("delivered", 1), ("delivered", 1)]).await;

    let received = hook.received();
    let event = &received[0].1["event"];
    assert_eq!(event["op"], "UPDATE");
    assert_eq!(event["data"]["old"]["note"], "a");
    assert_eq!(event["data"]["new"]["note"], "b");
    assert_eq!(
        event["session_variables"],
        json!({"role": "events_test_writer"})
    );
    let event = &received[1].1["event"];
    assert_eq!(event["op"], "DELETE");
    assert_eq!(event["data"]["old"]["note"], "b");
    assert_eq!(event["data"]["new"], Value::Null);
    assert_eq!(event["session_variables"], Value::Null);
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_failure_is_retried_until_it_succeeds() {
    let (schema, name) = ("events_retry", "it-retry");
    let hook = Webhook::start(|n| match n {
        0 => (StatusCode::SERVICE_UNAVAILABLE, "later").into_response(),
        _ => "thanks".into_response(),
    })
    .await;
    let mut trigger = trigger(name, schema, vec![Operation::Insert], &hook);
    trigger.retry_conf.num_retries = 3;
    trigger.retry_conf.interval_sec = 1;
    let pool = admin().await;
    install(&pool, schema, std::slice::from_ref(&trigger)).await;
    serve(database_url(), schema, vec![trigger]).await;

    run(
        &pool,
        "INSERT INTO events_retry.orders VALUES (1, 1, 'a')".into(),
    )
    .await;
    settled(&pool, name, &[("delivered", 2)]).await;

    assert_eq!(
        attempts(&pool, name).await,
        [
            (1, Some(503), "later".into()),
            (2, Some(200), "thanks".into())
        ]
    );
    let received = hook.received();
    assert_eq!(received.len(), 2);
    assert_eq!(received[0].1["id"], received[1].1["id"]);
    assert_eq!(
        received[1].1["delivery_info"],
        json!({"current_retry": 1, "max_retries": 3})
    );
}

/// Seconds from now until the one event of `trigger` is attempted again.
async fn due_in(pool: &PgPool, trigger: &str) -> f64 {
    sqlx::query_scalar(
        "SELECT extract(epoch FROM next_retry_at - now())::float8
         FROM postrust.event_log WHERE trigger_name = $1",
    )
    .bind(trigger)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn retry_after_puts_the_next_attempt_off() {
    let schema = "events_retry_after";
    fn busy(seconds: &'static str) -> Response {
        (StatusCode::TOO_MANY_REQUESTS, [("retry-after", seconds)]).into_response()
    }
    let hour = Webhook::start(|_| busy("3600")).await;
    let years = Webhook::start(|_| busy("99999999999999999999")).await;
    // A date, which is not read.
    let date = Webhook::start(|n| match n {
        0 => busy("Wed, 21 Oct 2099 07:28:00 GMT"),
        _ => ok(n),
    })
    .await;
    let once = Webhook::start(|n| match n {
        0 => busy("1"),
        _ => ok(n),
    })
    .await;

    let named = |name, hook: &Webhook, num_retries| {
        let mut trigger = trigger(name, schema, vec![Operation::Insert], hook);
        trigger.retry_conf.num_retries = num_retries;
        // At once, if it were not for the header.
        trigger.retry_conf.interval_sec = 0;
        trigger
    };
    let triggers = vec![
        named("it-after-hour", &hour, 1),
        named("it-after-years", &years, 1),
        named("it-after-date", &date, 1),
        // Out of retries, but for the header.
        named("it-after-once", &once, 0),
    ];
    let pool = admin().await;
    install(&pool, schema, &triggers).await;
    serve(database_url(), schema, triggers).await;
    run(
        &pool,
        "INSERT INTO events_retry_after.orders VALUES (1, 1, 'a')".into(),
    )
    .await;

    // Both of these are past another poll, so the first two had their chance.
    settled(&pool, "it-after-date", &[("delivered", 2)]).await;
    settled(&pool, "it-after-once", &[("delivered", 2)]).await;
    settled(&pool, "it-after-hour", &[("error", 1)]).await;
    settled(&pool, "it-after-years", &[("error", 1)]).await;
    assert_eq!((hour.received().len(), years.received().len()), (1, 1));

    let due = due_in(&pool, "it-after-hour").await;
    assert!((3500.0..=3600.0).contains(&due), "{due}");
    let day = 24.0 * 60.0 * 60.0;
    let due = due_in(&pool, "it-after-years").await;
    assert!((day - 100.0..=day).contains(&due), "{due}");
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_webhook_written_as_a_template_is_delivered_to() {
    let (schema, name) = ("events_template", "it-template");
    let hook = Webhook::start(|_| "no such key: URL-SECRET".into_response()).await;
    let host = hook
        .url
        .trim_start_matches("http://")
        .trim_end_matches("/hook")
        .to_string();
    std::env::set_var("IT_EVENTS_TEMPLATE_HOST", host);
    std::env::set_var("IT_EVENTS_TEMPLATE_KEY", "URL-SECRET");
    std::env::set_var("IT_EVENTS_TEMPLATE_TOKEN", "HEADER-SECRET");

    // As Hasura exports it.
    let metadata = json!({"version": 3, "sources": [{
        "name": "default", "kind": "postgres", "tables": [{
            "table": {"schema": schema, "name": "orders"},
            "event_triggers": [{
                "name": name,
                "definition": {"enable_manual": false, "insert": {"columns": "*"}},
                "retry_conf": {"num_retries": 0, "interval_sec": 10, "timeout_sec": 60},
                "webhook": "http://{{IT_EVENTS_TEMPLATE_HOST}}/hook?key={{IT_EVENTS_TEMPLATE_KEY}}",
                "headers": [
                    {"name": "authorization", "value": "Bearer {{IT_EVENTS_TEMPLATE_TOKEN}}"}
                ]
            }]
        }]
    }]});
    let triggers = EventTrigger::from_hasura_metadata(&metadata)
        .unwrap()
        .complete()
        .unwrap();
    let pool = admin().await;
    install(&pool, schema, &triggers).await;
    serve(database_url(), schema, triggers).await;
    run(
        &pool,
        "INSERT INTO events_template.orders VALUES (1, 1, 'a')".into(),
    )
    .await;
    settled(&pool, name, &[("delivered", 1)]).await;

    let received = hook.received();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].0["authorization"], "Bearer HEADER-SECRET");
    // What was filled in is not in the database, though the webhook said it.
    let stored: String = sqlx::query_scalar(
        "SELECT string_agg(e::text || i::text, '') FROM postrust.event_log e
         JOIN postrust.event_invocation_log i ON i.event_id = e.id WHERE e.trigger_name = $1",
    )
    .bind(name)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(stored.contains("no such key: ****"), "{stored}");
    assert!(!stored.contains("SECRET"), "{stored}");
}

/// Making the plugin fails, so a binary has nothing to start.
#[test]
fn a_template_naming_a_variable_that_is_not_set_stops_the_start() {
    let missing = |trigger: &str| ConfigError::MissingVariable {
        trigger: trigger.into(),
        variable: "IT_EVENTS_NOT_SET".into(),
    };
    let url = "https://example.com/{{IT_EVENTS_NOT_SET}}";
    let event = EventTrigger::new("a", "orders", vec![Operation::Insert], url);
    assert_eq!(
        EventTriggers::new(vec![event.clone()]).err(),
        Some(missing("a"))
    );
    let mut header = event;
    header.webhook = Some("https://example.com".into());
    header.headers = vec![Header::new("a", "Bearer {{IT_EVENTS_NOT_SET}}")];
    assert_eq!(EventTriggers::new(vec![header]).err(), Some(missing("a")));

    let cron = CronTrigger::new("b", "* * * * *", url);
    let refused = EventTriggers::new(vec![])
        .unwrap()
        .cron_triggers(vec![cron]);
    assert_eq!(refused.err(), Some(missing("b")));
}

/// With a webhook that redirects, which is a failure and is not followed.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn an_event_out_of_retries_is_dead_and_kept() {
    let (schema, name) = ("events_dead", "it-dead");
    let hook =
        Webhook::start(|_| (StatusCode::FOUND, [("location", "/elsewhere")]).into_response()).await;
    let mut trigger = trigger(name, schema, vec![Operation::Insert], &hook);
    trigger.retry_conf.num_retries = 1;
    trigger.retry_conf.interval_sec = 0;
    let pool = admin().await;
    install(&pool, schema, std::slice::from_ref(&trigger)).await;
    serve(database_url(), schema, vec![trigger]).await;

    run(
        &pool,
        "INSERT INTO events_dead.orders VALUES (1, 1, 'a')".into(),
    )
    .await;
    settled(&pool, name, &[("dead", 2)]).await;

    // Past another poll, which leaves it alone.
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(events(&pool, name).await, [("dead".to_string(), 2)]);
    let received = hook.received();
    assert_eq!(received.len(), 2, "{received:?}");
    assert!(received.iter().all(|(_, body)| body["event"].is_object()));
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn an_update_fires_only_when_a_listed_column_changed() {
    let (schema, name) = ("events_columns", "it-columns");
    let hook = Webhook::start(ok).await;
    let mut trigger = trigger(
        name,
        schema,
        vec![Operation::Insert, Operation::Update],
        &hook,
    );
    trigger.update_columns = vec!["total".into()];
    let pool = admin().await;
    install(&pool, schema, std::slice::from_ref(&trigger)).await;

    for statement in [
        "INSERT INTO events_columns.orders VALUES (1, 1, 'a')",
        "UPDATE events_columns.orders SET note = 'b'",
        "UPDATE events_columns.orders SET total = total",
        // From a value to null is a change, which `<>` would miss.
        "UPDATE events_columns.orders SET total = NULL",
        "DELETE FROM events_columns.orders",
        // Rolled back with the row.
        "BEGIN; INSERT INTO events_columns.orders VALUES (2, 1, 'a'); ROLLBACK",
    ] {
        run(&pool, statement.into()).await;
    }

    // Captured before there was a server, and delivered once there is.
    settled(&pool, name, &[("pending", 0), ("pending", 0)]).await;
    serve(database_url(), schema, vec![trigger.clone()]).await;
    settled(&pool, name, &[("delivered", 1), ("delivered", 1)]).await;
    let mut operations: Vec<String> = hook
        .received()
        .iter()
        .map(|(_, body)| body["event"]["op"].as_str().unwrap().to_string())
        .collect();
    operations.sort();
    assert_eq!(operations, ["INSERT", "UPDATE"]);

    run(&pool, sql::drop_trigger_sql(&trigger).unwrap()).await;
    run(
        &pool,
        "INSERT INTO events_columns.orders VALUES (3, 1, 'a')".into(),
    )
    .await;
    assert_eq!(events(&pool, name).await.len(), 2);
}

/// Two replicas, and more events than either has in flight at once.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn two_workers_deliver_each_event_once() {
    let (schema, name) = ("events_replicas", "it-replicas");
    let hook = Webhook::start(ok).await;
    let trigger = trigger(name, schema, vec![Operation::Insert], &hook);
    let pool = admin().await;
    install(&pool, schema, std::slice::from_ref(&trigger)).await;
    run(
        &pool,
        "INSERT INTO events_replicas.orders SELECT n, n, 'a' FROM generate_series(1, 100) n".into(),
    )
    .await;

    for _ in 0..2 {
        let worker = Worker::new(vec![trigger.clone()]).unwrap();
        tokio::spawn(worker.run(admin().await));
    }
    settled(&pool, name, &[("delivered", 1); 100]).await;

    let mut rows: Vec<u64> = hook
        .received()
        .iter()
        .map(|(_, body)| body["event"]["data"]["new"]["id"].as_u64().unwrap())
        .collect();
    rows.sort();
    assert_eq!(rows, (1..=100).collect::<Vec<_>>());
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn an_event_is_left_alone_until_its_lease_runs_out() {
    let (schema, name) = ("events_lease", "it-lease");
    let hook = Webhook::start(ok).await;
    let trigger = trigger(name, schema, vec![Operation::Insert], &hook);
    let pool = admin().await;
    install(&pool, schema, std::slice::from_ref(&trigger)).await;
    run(
        &pool,
        "INSERT INTO events_lease.orders VALUES (1, 1, 'a');
         UPDATE postrust.event_log SET locked_until = now() + interval '1 hour'
         WHERE trigger_name = 'it-lease'"
            .into(),
    )
    .await;

    tokio::spawn(Worker::new(vec![trigger]).unwrap().run(admin().await));
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(hook.received().is_empty());

    // As if the worker holding it had died an hour ago.
    run(
        &pool,
        "UPDATE postrust.event_log SET locked_until = now() WHERE trigger_name = 'it-lease'".into(),
    )
    .await;
    settled(&pool, name, &[("delivered", 1)]).await;
}

/// The `doc` before and after each update captured by `trigger`, oldest first.
async fn documents(pool: &PgPool, trigger: &str) -> Vec<(Value, Value)> {
    sqlx::query_as(
        "SELECT coalesce(old->'doc', 'null'), coalesce(new->'doc', 'null')
         FROM postrust.event_log WHERE trigger_name = $1 AND op = 'UPDATE'
         ORDER BY created_at, id",
    )
    .bind(trigger)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn an_update_that_changes_nothing_does_not_fire() {
    let (schema, name) = ("events_noop", "it-noop");
    let hook = Webhook::start(ok).await;
    let trigger = trigger(name, schema, vec![Operation::Update], &hook);
    let pool = admin().await;
    install(&pool, schema, std::slice::from_ref(&trigger)).await;

    for statement in [
        "INSERT INTO events_noop.orders VALUES (1, 1, 'a'), (2, NULL, NULL)",
        "UPDATE events_noop.orders SET total = total",
        "UPDATE events_noop.orders SET note = 'a' WHERE id = 1",
    ] {
        run(&pool, statement.into()).await;
    }
    assert_eq!(events(&pool, name).await, []);

    // Two rows matched and one of them changed.
    run(&pool, "UPDATE events_noop.orders SET note = 'a'".into()).await;
    settled(&pool, name, &[("pending", 0)]).await;
    serve(database_url(), schema, vec![trigger]).await;
    settled(&pool, name, &[("delivered", 1)]).await;
    let event = &hook.received()[0].1["event"];
    assert_eq!(event["data"]["old"]["note"], Value::Null);
    assert_eq!(event["data"]["new"]["note"], "a");
}

/// `json` has no equality, so comparing the rows as they are would fail every
/// update of a table with such a column.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_table_with_a_json_column_can_be_watched() {
    let schema = "events_json";
    let hook = Webhook::start(ok).await;
    let any = trigger("it-json-any", schema, vec![Operation::Update], &hook);
    let mut listed = trigger("it-json-listed", schema, vec![Operation::Update], &hook);
    listed.update_columns = vec!["doc".into()];
    let pool = admin().await;
    install(&pool, schema, &[]).await;
    run(
        &pool,
        format!(
            "ALTER TABLE events_json.orders ADD COLUMN doc json;
             DELETE FROM postrust.event_log WHERE trigger_name LIKE 'it-json-%';
             {}{}",
            sql::create_trigger_sql(&any).unwrap(),
            sql::create_trigger_sql(&listed).unwrap()
        ),
    )
    .await;

    for statement in [
        r#"INSERT INTO events_json.orders VALUES (1, 1, 'a', '{"a": 1, "b": 2}')"#,
        "UPDATE events_json.orders SET doc = doc",
        // The same document, written differently.
        r#"UPDATE events_json.orders SET doc = '{"b":2,"a":1}'"#,
    ] {
        run(&pool, statement.into()).await;
    }
    assert_eq!(documents(&pool, &any.name).await, []);
    assert_eq!(documents(&pool, &listed.name).await, []);

    run(&pool, "UPDATE events_json.orders SET note = 'b'".into()).await;
    let same = json!({"a": 1, "b": 2});
    let noted = (same.clone(), same.clone());
    assert_eq!(documents(&pool, &any.name).await, vec![noted.clone()]);
    assert_eq!(documents(&pool, &listed.name).await, []);

    run(
        &pool,
        r#"UPDATE events_json.orders SET doc = '{"a": 2}'"#.into(),
    )
    .await;
    let changed = (same, json!({"a": 2}));
    assert_eq!(
        documents(&pool, &any.name).await,
        [noted.clone(), changed.clone()]
    );
    assert_eq!(documents(&pool, &listed.name).await, vec![changed.clone()]);

    // SQL null to JSON null: as documented on `create_trigger_sql`, a change
    // to the column and not to the row as a document.
    run(&pool, "UPDATE events_json.orders SET doc = NULL".into()).await;
    run(&pool, "UPDATE events_json.orders SET doc = 'null'".into()).await;
    assert_eq!(documents(&pool, &any.name).await.len(), 3);
    assert_eq!(documents(&pool, &listed.name).await.len(), 3);
}

/// `DATABASE_URL` with another database, and as another user if one is given.
fn url_of(database: &str, user: Option<&str>) -> String {
    let url = database_url();
    let (scheme, rest) = url.split_once("://").unwrap();
    let (credentials, address) = rest.rsplit_once('@').unwrap();
    let host = address.split('/').next().unwrap();
    format!(
        "{scheme}://{}@{host}/{database}",
        user.unwrap_or(credentials)
    )
}

/// In a database of its own, since the outbox is one per database and the
/// other tests need it there.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn the_server_starts_only_with_an_outbox_it_can_use() {
    let hook = Webhook::start(ok).await;
    let name = "it-init";
    let trigger = trigger(name, "public", vec![Operation::Insert], &hook);
    let admin = admin().await;
    for statement in [
        "DROP DATABASE IF EXISTS events_init WITH (FORCE)",
        "DROP ROLE IF EXISTS events_init_server",
        "CREATE ROLE events_init_server LOGIN PASSWORD 'events_init'",
        "CREATE DATABASE events_init",
    ] {
        run(&admin, statement.into()).await;
    }
    let pool = PgPool::connect(&url_of("events_init", None)).await.unwrap();
    run(
        &pool,
        "CREATE TABLE orders (id int PRIMARY KEY, total numeric, note text)".into(),
    )
    .await;
    let start = || {
        try_serve(
            url_of("events_init", Some("events_init_server:events_init")),
            "public",
            vec![trigger.clone()],
        )
    };

    let refused = start().await.unwrap_err().to_string();
    for part in [
        "plugin \"events\"",
        "postrust.event_log",
        "postrust.event_invocation_log",
        "sql::install_sql()",
        "sql::grant_sql(\"events_init_server\")",
        "sql::create_trigger_sql()",
    ] {
        assert!(refused.contains(part), "{part} not in: {refused}");
    }
    // With no triggers there is nothing to deliver and nothing to require.
    try_serve(url_of("events_init", None), "public", vec![])
        .await
        .unwrap();

    run(&pool, sql::install_sql()).await;
    let refused = start().await.unwrap_err().to_string();
    for part in [
        "USAGE on schema postrust",
        "SELECT on postrust.event_log",
        "UPDATE on postrust.event_log",
        "INSERT on postrust.event_invocation_log",
        "sql::grant_sql(\"events_init_server\")",
    ] {
        assert!(refused.contains(part), "{part} not in: {refused}");
    }
    assert!(!refused.contains("install_sql"), "{refused}");

    // The capture trigger is still missing, which is no reason not to start.
    run(&pool, sql::grant_sql("events_init_server").unwrap()).await;
    start().await.unwrap();

    // And once it is there, the server already running delivers.
    run(&pool, sql::create_trigger_sql(&trigger).unwrap()).await;
    run(&pool, "INSERT INTO orders VALUES (1, 1, 'a')".into()).await;
    settled(&pool, name, &[("delivered", 1)]).await;
    assert_eq!(hook.received().len(), 1);
}

/// An address stops the start. A name fails the delivery, and the log of it
/// says why without the address.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_webhook_at_a_private_address_is_refused_where_that_is_asked_for() {
    let (schema, name) = ("events_private", "it-private");
    let mut hook = Webhook::start(ok).await;
    let mut config = AppConfig::default();
    config.db_uri = database_url();
    config.db_schemas = vec![schema.to_string()];
    config.outbound_deny_private = true;
    let start = |triggers: Vec<EventTrigger>, cron: Vec<CronTrigger>| {
        let plugin = EventTriggers::new(triggers)
            .unwrap()
            .cron_triggers(cron)
            .unwrap();
        Builder::new(config.clone(), Host::SERVER)
            .plugin(plugin)
            .build()
    };
    let pool = admin().await;

    let by_address = trigger(name, schema, vec![Operation::Insert], &hook);
    install(&pool, schema, std::slice::from_ref(&by_address)).await;
    let cron = CronTrigger::new("it-private-cron", "0 0 1 1 *", &hook.url);
    for (triggers, cron) in [(vec![by_address], vec![]), (vec![], vec![cron])] {
        let refused = match start(triggers, cron).await {
            Ok(_) => panic!("it started"),
            Err(e) => format!("{e:#}"),
        };
        assert!(refused.contains("not a public one"), "{refused}");
        assert!(refused.contains(name), "{refused}");
    }

    hook.url = hook.url.replace("127.0.0.1", "localhost");
    let mut by_name = trigger(name, schema, vec![Operation::Insert], &hook);
    by_name.retry_conf.num_retries = 0;
    install(&pool, schema, std::slice::from_ref(&by_name)).await;
    let _app = start(vec![by_name], vec![]).await.unwrap();
    run(&pool, format!("INSERT INTO {schema}.orders VALUES (1)")).await;
    settled(&pool, name, &[("dead", 1)]).await;
    let (_, status, response) = attempts(&pool, name).await.remove(0);
    assert_eq!(status, None);
    assert!(response.contains("not a public one"), "{response}");
    assert!(!response.contains("127.0.0.1"), "{response}");
    assert_eq!(hook.received().len(), 0);
}

/// Through PgBouncer with `pool_mode = transaction`, which `POOLER_URL` names:
/// an event is found at once with a direct URI, and by the poll without.
#[tokio::test]
#[ignore = "requires DATABASE_URL, and POOLER_URL to test anything"]
async fn an_event_is_found_at_once_past_a_pooler() {
    let Ok(pooler) = std::env::var("POOLER_URL") else {
        eprintln!("POOLER_URL is not set: nothing was tested");
        return;
    };
    let schema = "events_pooled";
    let pool = admin().await;
    for (name, direct) in [
        ("it-pooled", None),
        ("it-pooled-direct", Some(database_url())),
    ] {
        let hook = Webhook::start(ok).await;
        let trigger = trigger(name, schema, vec![Operation::Insert], &hook);
        install(&pool, schema, std::slice::from_ref(&trigger)).await;
        let mut config = AppConfig::default();
        config.db_uri = pooler.clone();
        config.db_schemas = vec![schema.to_string()];
        config.db_prepared_statements = false;
        let at_once = direct.is_some();
        config.db_direct_uri = direct;
        Builder::new(config, Host::SERVER)
            .plugin(EventTriggers::new(vec![trigger]).unwrap())
            .build()
            .await
            .unwrap();
        // Past the look every loop takes when it starts. Five seconds until
        // the next.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let inserted = Instant::now();
        run(&pool, format!("INSERT INTO {schema}.orders VALUES (1)")).await;
        settled(&pool, name, &[("delivered", 1)]).await;
        let took = inserted.elapsed();
        assert_eq!(took < Duration::from_secs(2), at_once, "{name}: {took:?}");
    }
}
