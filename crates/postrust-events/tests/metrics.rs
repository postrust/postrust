//! Metrics, end to end: the plugin built into an application, webhooks in this
//! process, and the figures read back both ways a server gives them out, from
//! `/metrics` on the admin router and from what an OTLP collector is sent.
//!
//! One test, in a binary of its own: a meter provider is the process's, and the
//! figures are what everything in the process did.
//!
//! Needs `DATABASE_URL` as `tests/delivery.rs` does, and has a database of its
//! own. Run with:
//!
//! ```text
//! cargo test --package postrust-events --features otel --test metrics -- --include-ignored
//! ```

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use postrust_core::AppConfig;
use postrust_events::{sql, CronTrigger, EventTrigger, EventTriggers, Operation, ScheduledEvent};
use postrust_server::{Builder, Host};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use sqlx::{AssertSqlSafe, PgPool};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DATABASE: &str = "events_metrics";
const SECRET: &str = "the admin secret";

async fn run(pool: &PgPool, sql: impl Into<String>) {
    sqlx::raw_sql(AssertSqlSafe(sql.into()))
        .execute(pool)
        .await
        .unwrap();
}

/// A new database with the outbox and a table in it, and its URL.
async fn database() -> (PgPool, String) {
    let given = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/postrust_test".into());
    let root = PgPool::connect(&given).await.unwrap();
    run(
        &root,
        format!("DROP DATABASE IF EXISTS {DATABASE} WITH (FORCE)"),
    )
    .await;
    run(&root, format!("CREATE DATABASE {DATABASE}")).await;
    let mut url = reqwest::Url::parse(&given).unwrap();
    url.set_path(DATABASE);
    let pool = PgPool::connect(url.as_str()).await.unwrap();
    run(&pool, sql::install_sql()).await;
    run(&pool, "CREATE TABLE orders (id int PRIMARY KEY)").await;
    (pool, url.to_string())
}

async fn listen(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    url
}

/// Webhooks: `/ok` delivers, `/fails` does not, and `/loses` delivers and has
/// the event gone by the time that is written down.
async fn webhooks(pool: PgPool) -> String {
    async fn answer(
        State(pool): State<PgPool>,
        Path(what): Path<String>,
        Json(body): Json<Value>,
    ) -> StatusCode {
        match what.as_str() {
            "ok" => StatusCode::OK,
            "loses" => {
                sqlx::query("DELETE FROM postrust.event_log WHERE id = $1::uuid")
                    .bind(body["id"].as_str().unwrap())
                    .execute(&pool)
                    .await
                    .unwrap();
                StatusCode::OK
            }
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
    let router = Router::new().route("/{what}", post(answer));
    listen(router.with_state(pool)).await
}

type Exports = Arc<Mutex<Vec<u8>>>;

/// An OTLP collector, as far as keeping what it is sent.
async fn collector() -> (String, Exports) {
    async fn keep(State(exports): State<Exports>, body: Bytes) {
        exports.lock().unwrap().extend_from_slice(&body);
    }
    let exports = Exports::default();
    let router = Router::new().route("/v1/metrics", post(keep));
    let url = listen(router.with_state(Arc::clone(&exports))).await;
    (url, exports)
}

/// The value of the series `name` with exactly `labels`, in any order.
fn value(text: &str, name: &str, labels: &[(&str, &str)]) -> Option<f64> {
    let mut expected: Vec<String> = labels.iter().map(|(k, v)| format!("{k}=\"{v}\"")).collect();
    expected.sort();
    text.lines().find_map(|line| {
        let (series, value) = line.rsplit_once(' ')?;
        let given = series.strip_prefix(name)?.strip_prefix('{')?;
        let mut given: Vec<&str> = given.strip_suffix('}')?.split(',').collect();
        given.sort();
        (given == expected).then(|| value.parse().unwrap())
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires DATABASE_URL"]
async fn what_became_of_events_is_in_the_servers_metrics() {
    // As a binary does: first the metrics, then the application.
    let (endpoint, exports) = collector().await;
    std::env::set_var("OTEL_EXPORTER_OTLP_ENDPOINT", endpoint);
    let (pool, url) = database().await;
    let hooks = webhooks(pool.clone()).await;

    let event = |name: &str, hook: &str, retries: u32| {
        let hook = format!("{hooks}/{hook}");
        let mut trigger = EventTrigger::new(name, "orders", vec![Operation::Insert], hook);
        trigger.retry_conf.num_retries = retries;
        trigger.retry_conf.interval_sec = 3600;
        trigger
    };
    let mut good = event("good", "ok", 0);
    good.enable_manual = true;
    let triggers = vec![
        good,
        event("waiting", "fails", 1),
        event("hopeless", "fails", 0),
        event("lossy", "loses", 0),
    ];
    for trigger in &triggers {
        run(&pool, sql::create_trigger_sql(trigger).unwrap()).await;
    }
    // For retention.
    run(
        &pool,
        "INSERT INTO postrust.event_log
             (trigger_name, schema_name, table_name, op, status, settled_at)
         SELECT 'good', 's', 't', 'INSERT', 'delivered', now() - interval '2 days'
         FROM generate_series(1, 5)",
    )
    .await;

    // Made before there is a meter provider, which is allowed. Built after.
    let plugin = EventTriggers::new(triggers)
        .unwrap()
        .cron_triggers(vec![CronTrigger::new(
            "nightly",
            "* * * * *",
            format!("{hooks}/ok"),
        )])
        .unwrap()
        .scheduled_events()
        .manual_invocation()
        .keep_delivered_for(Duration::from_secs(24 * 60 * 60));
    assert!(postrust_server::otel::init_metrics(true));
    let mut config = AppConfig::default();
    config.db_uri = url;
    config.db_pool_size = 10;
    config.hasura_admin_secret = Some(SECRET.to_string());
    let app = Builder::new(config, Host::SERVER)
        .plugin(plugin)
        .build()
        .await
        .unwrap();
    let admin = postrust_server::custom::admin_router().with_state(app.state.clone());
    let metrics = format!("{}/metrics", listen(admin).await);
    let api = listen(app.router).await;

    run(&pool, "INSERT INTO orders VALUES (1), (2)").await;
    let client = reqwest::Client::new();
    let invoked = client
        .post(format!("{api}/_/events/invoke"))
        .header("x-hasura-admin-secret", SECRET)
        .json(&json!({"name": "good", "payload": {}}))
        .send()
        .await
        .unwrap();
    assert_eq!(invoked.status(), 201);
    // One that fails, and one too late to be attempted.
    let now = chrono::Utc::now();
    let mut one_off = ScheduledEvent::new(now, format!("{hooks}/fails"));
    one_off.create(&pool).await.unwrap();
    one_off.schedule_at = now - chrono::TimeDelta::days(2);
    one_off.create(&pool).await.unwrap();
    // An occurrence that has just come due, once they are written down. The
    // clock can bring up more of them.
    let since = Instant::now();
    loop {
        let moved = sqlx::query(
            "UPDATE postrust.scheduled_event
             SET scheduled_time = now() - interval '90 seconds', next_retry_at = now()
             WHERE id = (SELECT id FROM postrust.scheduled_event
                         WHERE trigger_name = 'nightly' AND status = 'pending'
                         ORDER BY scheduled_time DESC LIMIT 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        if moved.rows_affected() == 1 {
            break;
        }
        assert!(since.elapsed() < Duration::from_secs(40));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let deliveries = "postrust_events_deliveries_total";
    let durations = "postrust_events_delivery_duration_seconds_count";
    let backlog = "postrust_events_backlog";
    let of = |trigger, outcome| {
        [
            ("kind", "event"),
            ("trigger", trigger),
            ("outcome", outcome),
        ]
    };
    let one_off = [("kind", "scheduled"), ("outcome", "dead")];
    let waiting = |trigger| [("kind", "event"), ("trigger", trigger)];
    let deleted = [
        ("kind", "event"),
        ("trigger", "good"),
        ("status", "delivered"),
    ];
    let expected = [
        // Two rows, and one by hand.
        (deliveries, of("good", "delivered").to_vec(), 3.0),
        (durations, of("good", "delivered").to_vec(), 3.0),
        (deliveries, of("waiting", "retried").to_vec(), 2.0),
        (durations, of("waiting", "retried").to_vec(), 2.0),
        (deliveries, of("hopeless", "dead").to_vec(), 2.0),
        (deliveries, of("lossy", "unrecorded").to_vec(), 2.0),
        // Both given up on, and one of them never sent.
        (deliveries, one_off.to_vec(), 2.0),
        (durations, one_off.to_vec(), 1.0),
        (backlog, waiting("good").to_vec(), 0.0),
        (backlog, waiting("waiting").to_vec(), 2.0),
        (backlog, waiting("hopeless").to_vec(), 0.0),
        (backlog, vec![("kind", "scheduled")], 0.0),
        ("postrust_events_deleted_total", deleted.to_vec(), 5.0),
        (
            "postrust_events_manual_invocations_total",
            vec![("trigger", "good")],
            1.0,
        ),
    ];
    let cron = [
        ("kind", "cron"),
        ("trigger", "nightly"),
        ("outcome", "delivered"),
    ];
    let since = Instant::now();
    let text = loop {
        let text = client.get(&metrics).send().await.unwrap();
        let text = text.text().await.unwrap();
        let wrong = expected
            .iter()
            .find(|(name, labels, expected)| value(&text, name, labels) != Some(*expected));
        let cron = value(&text, deliveries, &cron).unwrap_or_default();
        if wrong.is_none() && cron >= 1.0 {
            break text;
        }
        // Longer than the backlog's interval, and than a queue's.
        assert!(
            since.elapsed() < Duration::from_secs(60),
            "{wrong:?}, cron {cron} in\n{text}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    // Beside the server's own, in the same scrape, and with nothing of an
    // event in a label.
    assert!(text.contains("db_client_connection_max{"), "{text}");
    assert!(
        text.contains("# TYPE postrust_events_backlog gauge"),
        "{text}"
    );
    assert!(!text.contains(&hooks), "{text}");

    postrust_server::otel::flush().await;
    let exports = String::from_utf8_lossy(&exports.lock().unwrap()).into_owned();
    for name in [
        "postrust-events",
        "postrust.events.deliveries",
        "postrust.events.delivery.duration",
        "postrust.events.backlog",
        "postrust.events.deleted",
        "postrust.events.manual_invocations",
        "db.client.connection.max",
    ] {
        assert!(exports.contains(name), "{name} was not exported");
    }
}
