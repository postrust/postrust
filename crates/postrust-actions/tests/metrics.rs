//! Metrics, end to end: the plugin built into an application, a handler in this
//! process, and the figures read back both ways a server gives them out, from
//! `/metrics` on the admin router and from what an OTLP collector is sent.
//!
//! One test, in a binary of its own: a meter provider is the process's, and the
//! figures are what everything in the process did.
//!
//! Needs `DATABASE_URL` naming a role that may create a database, and makes one
//! of its own.
//!
//! ```text
//! cargo test --package postrust-actions --features otel --test metrics -- --include-ignored
//! ```

mod stub;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::Request;
use axum::routing::post;
use axum::Router;
use postrust_actions::{sql, Action, Actions, RequestTransform};
use postrust_core::AppConfig;
use postrust_server::{Builder, Host};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use sqlx::{AssertSqlSafe, PgPool};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tower::ServiceExt;

const DATABASE: &str = "actions_metrics";
const SECRET: &str = "the admin secret";

async fn run(pool: &PgPool, sql: impl Into<String>) {
    sqlx::raw_sql(AssertSqlSafe(sql.into()))
        .execute(pool)
        .await
        .unwrap();
}

/// A new database with the log in it, its URL, and who that connects as.
async fn database() -> (PgPool, String, String) {
    let given = std::env::var("DATABASE_URL").expect("DATABASE_URL");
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
    let me = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&pool)
        .await
        .unwrap();
    (pool, url.to_string(), me)
}

type Exports = Arc<Mutex<Vec<u8>>>;

/// An OTLP collector, as far as keeping what it is sent.
async fn collector() -> (String, Exports) {
    async fn keep(State(exports): State<Exports>, body: Bytes) {
        exports.lock().unwrap().extend_from_slice(&body);
    }
    let exports = Exports::default();
    let router = Router::new()
        .route("/v1/metrics", post(keep))
        .with_state(Arc::clone(&exports));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (url, exports)
}

async fn send(app: &Router, request: Request<Body>) -> String {
    let response = app.clone().oneshot(request).await.unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(body.to_vec()).unwrap()
}

fn query(query: &str) -> Request<Body> {
    Request::post("/v1/graphql")
        .header("content-type", "application/json")
        .header("x-hasura-admin-secret", SECRET)
        .body(Body::from(json!({ "query": query }).to_string()))
        .unwrap()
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
#[ignore = "needs DATABASE_URL"]
async fn what_became_of_calls_is_in_the_servers_metrics() {
    // As a binary does: first the metrics, then the application.
    let (endpoint, exports) = collector().await;
    std::env::set_var("OTEL_EXPORTER_OTLP_ENDPOINT", endpoint);
    let (pool, url, me) = database().await;

    // What `n` says to answer. `/slow` takes half a minute.
    let handler = stub::start(|received| match received.body["input"]["n"].as_i64() {
        Some(1) => (200, vec![], "1".to_string()),
        Some(2) => (400, vec![], json!({"message": "no"}).to_string()),
        Some(3) => (200, vec![], "\"not a number\"".to_string()),
        _ => (500, vec![], String::new()),
    })
    .await;
    let slow = format!("{}/slow", handler.url);
    let of = |action: Action| action.argument("n", "Int").returns("Int");
    let later = of(Action::asynchronous("later", &handler.url));
    let actions = [
        of(Action::query("find", &handler.url)),
        of(Action::query("slow", &slow)).timeout(Duration::from_millis(200)),
        of(Action::query("patient", &slow)),
        of(Action::query("unsent", &handler.url)).request_transform(
            // Null, and a URL has to be text.
            RequestTransform::new().url("{{$body.input.n}}"),
        ),
        later,
        // Ten under way at once, which leaves the rest waiting.
        of(Action::asynchronous("busy", &slow)),
    ];
    // Made before there is a meter provider, which is allowed. Built after.
    let plugin = Actions::new(actions, []).unwrap();
    assert!(postrust_server::otel::init_metrics(true));

    // Of a server that is gone. One is of an action that this one has.
    run(
        &pool,
        "INSERT INTO postrust.action_log
             (id, action_name, input_payload, session_variables, status, locked_until)
         SELECT gen_random_uuid(), name, '{}', '{}', 'processing', now() - interval '1 minute'
         FROM unnest('{later,theirs,also_theirs}'::text[]) AS name;
         INSERT INTO postrust.action_log (id, action_name, input_payload, session_variables)
         SELECT gen_random_uuid(), 'busy', '{}', '{}' FROM generate_series(1, 13)",
    )
    .await;
    let mut config = AppConfig::default();
    config.db_uri = url;
    config.db_pool_size = 10;
    config.db_anon_role = Some(me);
    config.hasura_admin_secret = Some(SECRET.to_string());
    let app = Builder::new(config, Host::SERVER)
        .plugin(plugin)
        .build()
        .await
        .unwrap();
    let admin = postrust_server::custom::admin_router().with_state(app.state.clone());
    let app = app.router;

    let good = send(&app, query("{ find(n: 1) }")).await;
    let good: Value = serde_json::from_str(&good).unwrap();
    assert_eq!(good, json!({"data": {"find": 1}}));
    for failing in [
        "{ find(n: 2) }",
        "{ find(n: 3) }",
        "{ find(n: 4) }",
        "{ slow }",
        "{ unsent }",
    ] {
        let answer = send(&app, query(failing)).await;
        assert!(answer.contains("errors"), "{failing}: {answer}");
    }
    // A client that does not wait.
    let hung_up = send(&app, query("{ patient }"));
    let patience = Duration::from_secs(1);
    assert!(tokio::time::timeout(patience, hung_up).await.is_err());
    for n in 1..=2 {
        let answer = send(&app, query(&format!("mutation {{ later(n: {n}) }}"))).await;
        assert!(!answer.contains("errors"), "{answer}");
    }

    let calls = "postrust_actions_calls_total";
    let durations = "postrust_actions_call_duration_seconds_count";
    let backlog = "postrust_actions_backlog";
    let abandoned = "postrust_actions_abandoned_total";
    let of = |action, kind, outcome| vec![("action", action), ("kind", kind), ("outcome", outcome)];
    let expected = [
        (calls, of("find", "sync", "ok"), 1.0),
        (durations, of("find", "sync", "ok"), 1.0),
        (calls, of("find", "sync", "refused"), 1.0),
        (calls, of("find", "sync", "bad_answer"), 1.0),
        (calls, of("find", "sync", "failed"), 1.0),
        (durations, of("find", "sync", "failed"), 1.0),
        (calls, of("slow", "sync", "timed_out"), 1.0),
        (calls, of("patient", "sync", "cancelled"), 1.0),
        (calls, of("unsent", "sync", "failed"), 1.0),
        (calls, of("later", "async", "ok"), 1.0),
        (durations, of("later", "async", "ok"), 1.0),
        (calls, of("later", "async", "refused"), 1.0),
        (backlog, vec![("action", "later")], 0.0),
        (backlog, vec![("action", "busy")], 3.0),
        (abandoned, vec![("action", "later")], 1.0),
        (abandoned, vec![("action", "_OTHER")], 2.0),
    ];
    let since = Instant::now();
    let text = loop {
        let scrape = Request::get("/metrics").body(Body::empty()).unwrap();
        let text = send(&admin, scrape).await;
        let wrong = expected
            .iter()
            .find(|(name, labels, expected)| value(&text, name, labels) != Some(*expected));
        let Some(wrong) = wrong else { break text };
        // Within the half minute after which the slow handler frees its slots.
        assert!(
            since.elapsed() < Duration::from_secs(25),
            "{wrong:?} in\n{text}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    // Nothing was sent, so nothing was timed.
    let unsent = of("unsent", "sync", "failed");
    assert_eq!(value(&text, durations, &unsent), None, "{text}");
    // Beside the server's own, in the same scrape, and with no address in it.
    assert!(text.contains("db_client_connection_max{"), "{text}");
    assert!(
        text.contains("# TYPE postrust_actions_backlog gauge"),
        "{text}"
    );
    assert!(!text.contains(&handler.url), "{text}");

    postrust_server::otel::flush().await;
    let exports = String::from_utf8_lossy(&exports.lock().unwrap()).into_owned();
    for name in [
        "postrust-actions",
        "postrust.actions.calls",
        "postrust.actions.call.duration",
        "postrust.actions.backlog",
        "postrust.actions.abandoned",
        "db.client.connection.max",
    ] {
        assert!(exports.contains(name), "{name} was not exported");
    }
}
