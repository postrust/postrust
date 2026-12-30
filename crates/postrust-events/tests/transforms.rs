//! Request and response transforms, end to end: the plugin built into an
//! application, and an HTTP server in this process that takes any request and
//! remembers it as it came.
//!
//! Needs `DATABASE_URL` as `tests/delivery.rs` does. Each test has a database of
//! its own. Run with:
//!
//! ```text
//! cargo test --package postrust-events --test transforms -- --include-ignored
//! ```

use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Router;
use postrust_core::AppConfig;
use postrust_events::{
    sql, CronTrigger, EventTrigger, EventTriggers, Header, Operation, RequestTransform,
    ResponseTransform,
};
use postrust_server::{Builder, Host};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use sqlx::{AssertSqlSafe, PgPool};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SECRET: &str = "the admin secret";

/// `DATABASE_URL` with another database.
fn url_of(database: &str) -> String {
    let url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/postrust_test".into());
    let (server, _) = url.rsplit_once('/').unwrap();
    format!("{server}/{database}")
}

async fn run(pool: &PgPool, sql: impl Into<String>) {
    sqlx::raw_sql(AssertSqlSafe(sql.into()))
        .execute(pool)
        .await
        .unwrap();
}

/// A new database called `name`, with the outbox and an `orders` table watched
/// by `triggers`.
async fn database(name: &str, triggers: &[EventTrigger]) -> PgPool {
    let root = PgPool::connect(&url_of("postgres")).await.unwrap();
    run(
        &root,
        format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
    )
    .await;
    run(&root, format!("CREATE DATABASE {name}")).await;
    let pool = PgPool::connect(&url_of(name)).await.unwrap();
    run(&pool, sql::install_sql()).await;
    run(
        &pool,
        "CREATE TABLE orders (id int PRIMARY KEY, total numeric, note text)",
    )
    .await;
    for trigger in triggers {
        run(&pool, sql::create_trigger_sql(trigger).unwrap()).await;
    }
    pool
}

/// Start a server on `database`, and return where its events are.
async fn serve(database: &str, plugin: EventTriggers) -> String {
    let mut config = AppConfig::default();
    config.db_uri = url_of(database);
    config.db_schemas = vec!["public".to_string()];
    config.db_pool_size = 5;
    config.hasura_admin_secret = Some(SECRET.to_string());
    let app = Builder::new(config, Host::SERVER)
        .plugin(plugin)
        .build()
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/_/events", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app.router).await.unwrap() });
    url
}

/// What the webhook answers to its nth request, counted from 0.
type Answer = fn(usize) -> Response;

#[derive(Debug, Clone)]
struct Received {
    method: Method,
    uri: String,
    headers: HeaderMap,
    body: String,
}

impl Received {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }
}

#[derive(Clone)]
struct Webhook {
    received: Arc<Mutex<Vec<Received>>>,
    answer: Answer,
    /// `http://127.0.0.1:port`.
    url: String,
}

impl Webhook {
    async fn start(answer: Answer) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let webhook = Webhook {
            received: Arc::default(),
            answer,
            url: format!("http://{}", listener.local_addr().unwrap()),
        };
        let router = Router::new()
            .fallback(Self::receive)
            .with_state(webhook.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        webhook
    }

    async fn receive(
        State(webhook): State<Webhook>,
        method: Method,
        uri: Uri,
        headers: HeaderMap,
        body: String,
    ) -> Response {
        let mut received = webhook.received.lock().unwrap();
        received.push(Received {
            method,
            uri: uri.to_string(),
            headers,
            body,
        });
        (webhook.answer)(received.len() - 1)
    }

    fn received(&self) -> Vec<Received> {
        self.received.lock().unwrap().clone()
    }

    fn trigger(&self, name: &str) -> EventTrigger {
        EventTrigger::new(name, "orders", vec![Operation::Insert], &self.url)
    }
}

fn ok(_: usize) -> Response {
    r#"{"id": 7}"#.into_response()
}

fn plugin(trigger: &EventTrigger) -> EventTriggers {
    EventTriggers::new(vec![trigger.clone()]).unwrap()
}

/// Wait until the one row of `table` that is not pending has `status` after
/// `tries` attempts.
async fn settled(pool: &PgPool, table: &str, status: &str, tries: i32) {
    let started = Instant::now();
    loop {
        let now: Vec<(String, i32)> = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT status, tries FROM postrust.{table} WHERE status <> 'pending'"
        )))
        .fetch_all(pool)
        .await
        .unwrap();
        let expected = [(status.to_string(), tries)];
        if now == expected {
            return;
        }
        if started.elapsed() > Duration::from_secs(40) {
            assert_eq!(now, expected, "still so after {:?}", started.elapsed());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The status, request and response of each attempt in `table`.
async fn attempts(pool: &PgPool, table: &str) -> Vec<(Option<i32>, Value, String)> {
    sqlx::query_as(AssertSqlSafe(format!(
        "SELECT status_code, request, response FROM postrust.{table} ORDER BY id"
    )))
    .fetch_all(pool)
    .await
    .unwrap()
}

const EVENTS: &str = "event_log";
const EVENT_ATTEMPTS: &str = "event_invocation_log";
const INSERT: &str = "INSERT INTO orders VALUES (7, 12.50, 'a & b')";

/// Every part of a request at once, with the webhook and a header out of the
/// environment: filled in first, and what the templates then see.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_request_goes_out_as_its_transform_has_it() {
    let name = "transforms_request";
    let hook = Webhook::start(|_| {
        // Says back what only this server should know.
        "for QUERY SECRET with HEADER-SECRET and row-a-and-b".into_response()
    })
    .await;
    std::env::set_var("TRANSFORMS_HOOK", &hook.url);
    std::env::set_var("TRANSFORMS_TOKEN", "HEADER-SECRET");

    let mut trigger = hook.trigger("everything");
    trigger.webhook = Some("{{TRANSFORMS_HOOK}}/v1?key=QUERY%20SECRET".into());
    trigger.headers = vec![
        Header::new("authorization", "Bearer {{TRANSFORMS_TOKEN}}"),
        Header::new("x-gone", "1"),
    ];
    trigger.request_transform = Some(
        RequestTransform::new()
            .method("PUT")
            // The query of the webhook would be dropped here all the same.
            .url("{{$base_url}}")
            .query("note", "{{$body.event.data.new.note}}")
            .query("by", "{{$session_variables['x-hasura-user-id']}}")
            .query("no", "{{$body.event.data?.old?.id}}")
            .body(
                r#"{"id": {{$body.event.data.new.id}}, "total": {{$body.event.data.new.total}},
                    "from": {{$base_url}}, "key": "{{$query_params[0][1]}}",
                    "role": {{getSessionVariable("X-Hasura-Role")}},
                    "nul": "\u0000"}"#,
            )
            .header("x-op", "{{$body.event.op}}")
            .header("content-type", "application/vnd.a+json")
            .remove_header("X-Gone")
            .remove_header("user-agent"),
    );
    let pool = database(name, std::slice::from_ref(&trigger)).await;
    let events = serve(name, plugin(&trigger)).await;

    let mut tx = pool.begin().await.unwrap();
    sqlx::raw_sql(
        r#"SELECT set_config('hasura.session',
                             '{"x-hasura-role": "user", "x-hasura-user-id": "42"}', true)"#,
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::raw_sql(INSERT).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    settled(&pool, EVENTS, "delivered", 1).await;

    let received = hook.received();
    assert_eq!(received.len(), 1);
    let sent = &received[0];
    assert_eq!(sent.method, Method::PUT);
    assert_eq!(sent.uri, "/v1?note=a%20%26%20b&by=42");
    assert_eq!(sent.headers["authorization"], "Bearer HEADER-SECRET");
    assert_eq!(sent.headers["x-op"], "INSERT");
    assert_eq!(sent.headers["content-type"], "application/vnd.a+json");
    assert!(!sent.headers.contains_key("x-gone"));
    assert!(!sent.headers.contains_key("user-agent"));
    let base = format!("{}/v1?key=QUERY%20SECRET", hook.url);
    let body = sent.json();
    assert_eq!(body["total"].to_string(), "12.50");
    assert_eq!(
        body,
        json!({"id": 7, "total": body["total"], "from": base, "key": "QUERY SECRET",
               "role": "user", "nul": "\0"})
    );

    // The log has what was sent, less what the environment and the
    // configuration put in it.
    let logged = attempts(&pool, EVENT_ATTEMPTS).await;
    let (status, request, response) = &logged[0];
    assert_eq!(*status, Some(200));
    assert_eq!(request["body"]["id"], 7);
    assert_eq!(request["body"]["role"], "user");
    assert_eq!(request["body"]["key"], "*".repeat("QUERY SECRET".len()));
    assert_eq!(request["body"]["from"], "*".repeat(base.len()));
    let mut names: Vec<&str> = request["headers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|name| name.as_str().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["authorization", "content-type", "x-op"]);
    assert!(response.ends_with("and row-a-and-b"), "{response}");

    // Nor do the admin routes show any of it.
    let id: String = sqlx::query_scalar("SELECT id::text FROM postrust.event_log")
        .fetch_one(&pool)
        .await
        .unwrap();
    let shown = reqwest::Client::new()
        .get(format!("{events}/{id}"))
        .header("x-hasura-admin-secret", SECRET)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(shown.contains("row-a-and-b"), "{shown}");
    for secret in ["SECRET", &hook.url] {
        assert!(!shown.contains(secret), "{shown}");
        assert!(!format!("{logged:?}").contains(secret), "{logged:?}");
    }
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_form_is_sent_as_one() {
    let name = "transforms_form";
    let hook = Webhook::start(ok).await;
    let mut trigger = hook.trigger("form");
    trigger.request_transform = Some(
        RequestTransform::new()
            .form("note", "{{$body.event.data.new.note}}")
            .header("content-type", "application/x-www-form-urlencoded"),
    );
    let pool = database(name, std::slice::from_ref(&trigger)).await;
    serve(name, plugin(&trigger)).await;
    run(&pool, INSERT).await;
    settled(&pool, EVENTS, "delivered", 1).await;

    let sent = &hook.received()[0];
    assert_eq!((&sent.method, sent.uri.as_str()), (&Method::POST, "/"));
    assert_eq!(sent.body, "note=a%20%26%20b");
    assert_eq!(
        sent.headers["content-type"],
        "application/x-www-form-urlencoded"
    );
    // As in Hasura, whose log has JSON or nothing.
    let logged = attempts(&pool, EVENT_ATTEMPTS).await;
    assert_eq!(logged[0].1["body"], Value::Null);
}

/// What it makes is in the log. An answer that is no 2xx is left as it is, and
/// its `Retry-After` is heeded.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_response_transform_says_what_is_logged() {
    let name = "transforms_response";
    let hook = Webhook::start(|n| match n {
        0 => (
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", "1")],
            "busy",
        )
            .into_response(),
        _ => r#"{"token": "of the webhook", "job": {"id": 3}}"#.into_response(),
    })
    .await;
    let mut trigger = hook.trigger("answer");
    trigger.retry_conf.interval_sec = 3600;
    trigger.request_transform = Some(RequestTransform::new().body("[1]"));
    trigger.response_transform = Some(ResponseTransform::new().body(
        r#"{"job": {{$body.job.id}}, "status": {{$response.status}},
            "sent": {{$request.body.body}}, "to": {{$request.body.base_url}}}"#,
    ));
    let pool = database(name, std::slice::from_ref(&trigger)).await;
    serve(name, plugin(&trigger)).await;
    run(&pool, INSERT).await;
    settled(&pool, EVENTS, "delivered", 2).await;

    let logged = attempts(&pool, EVENT_ATTEMPTS).await;
    assert_eq!((logged[0].0, logged[0].2.as_str()), (Some(429), "busy"));
    assert_eq!(
        (logged[1].0, &logged[1].1["body"]),
        (Some(200), &json!([1]))
    );
    assert_eq!(
        serde_json::from_str::<Value>(&logged[1].2).unwrap(),
        json!({"job": 3, "status": 200, "sent": [1], "to": "*".repeat(hook.url.len())})
    );
}

/// The webhook has the event by then, and is sent it again.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn an_answer_that_cannot_be_transformed_is_a_failed_attempt() {
    let name = "transforms_response_fails";
    let hook = Webhook::start(|n| match n {
        0 => (
            [("retry-after", "3600")],
            r#"{"private": "the row, repeated"}"#,
        )
            .into_response(),
        1 => vec![b' '; 17 * 1024 * 1024].into_response(),
        _ => ok(n),
    })
    .await;
    let mut trigger = hook.trigger("unread");
    trigger.retry_conf.num_retries = 5;
    trigger.retry_conf.interval_sec = 0;
    trigger.response_transform = Some(ResponseTransform::new().body("{{$body.id}}"));
    let pool = database(name, std::slice::from_ref(&trigger)).await;
    serve(name, plugin(&trigger)).await;
    run(&pool, INSERT).await;
    settled(&pool, EVENTS, "delivered", 3).await;

    assert_eq!(hook.received().len(), 3);
    let logged: Vec<_> = attempts(&pool, EVENT_ATTEMPTS)
        .await
        .into_iter()
        .map(|(status, _, response)| (status, response))
        .collect();
    let expected = [
        (
            Some(500),
            "the response transform failed: body: line 1, column 9: the object has no \"id\" (the \
             webhook answered 200)",
        ),
        (
            Some(500),
            "the response transform failed: the answer has more than 16777216 bytes (the webhook \
             answered 200)",
        ),
        (Some(200), "7"),
    ];
    assert_eq!(
        logged,
        expected.map(|(status, response)| (status, response.to_string()))
    );
}

/// Nothing is sent, and nothing would be the next time either: one attempt in
/// the log, which says where in which template and not what the row holds.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_request_that_cannot_be_made_is_given_up_on() {
    let hook = Webhook::start(ok).await;
    let new = RequestTransform::new;
    for (name, transform, says) in [
        (
            "transforms_unmade_body",
            new().body("{{$body.event.data.new.nope}}"),
            "the request transform failed: body: line 1, column 24: the object has no \"nope\"",
        ),
        // A row that would have the request, credentials and all, go to
        // another host.
        (
            "transforms_unmade_url",
            new().url("{{$base_url}}{{$body.event.data.new.note}}"),
            "the request transform failed: url: it has an \"@\" before its path",
        ),
    ] {
        let mut trigger = hook.trigger("unmade");
        trigger.retry_conf.num_retries = 5;
        trigger.retry_conf.interval_sec = 0;
        trigger.request_transform = Some(transform);
        let pool = database(name, std::slice::from_ref(&trigger)).await;
        serve(name, plugin(&trigger)).await;
        run(
            &pool,
            "INSERT INTO orders VALUES (1, 1, '@private.example.com/')",
        )
        .await;
        settled(&pool, EVENTS, "dead", 1).await;
        // Past the next look.
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(
            attempts(&pool, EVENT_ATTEMPTS).await,
            [(None, json!({"headers": [], "body": null}), says.to_string())]
        );
    }
    assert!(hook.received().is_empty());
}

/// Read from metadata, and fired by hand.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_trigger_from_metadata_keeps_its_transforms() {
    let name = "transforms_metadata";
    let hook = Webhook::start(ok).await;
    let read = EventTrigger::from_hasura_metadata(&json!({
        "version": 3,
        "sources": [{"name": "default", "kind": "postgres", "tables": [{
            "table": {"schema": "public", "name": "orders"},
            "event_triggers": [{
                "name": "from_metadata",
                "definition": {"enable_manual": true},
                "retry_conf": {"num_retries": 0, "interval_sec": 10, "timeout_sec": 60},
                "webhook": hook.url,
                "request_transform": {
                    "version": 2, "template_engine": "Kriti", "method": "PATCH",
                    "url": "{{$base_url}}/orders/{{$body.event.data.new.id}}",
                    "query_params": {"role": "{{$session_variables['x-hasura-role']}}"},
                    "body": {"action": "transform",
                             "template": "{\"note\": {{$body.event.data.new.note}}}"}
                },
                "response_transform": {
                    "version": 2, "template_engine": "Kriti",
                    "body": {"action": "transform", "template": "{\"was\": {{$body.id}}}"}
                }
            }]
        }]}]
    }))
    .unwrap();
    let triggers = read.complete().unwrap();
    let pool = database(name, &triggers).await;
    let events = serve(
        name,
        EventTriggers::new(triggers).unwrap().manual_invocation(),
    )
    .await;

    let made = reqwest::Client::new()
        .post(format!("{events}/invoke"))
        .header("x-hasura-admin-secret", SECRET)
        .json(&json!({"name": "from_metadata", "payload": {"id": 9, "note": "by hand"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(made.status(), 201);
    settled(&pool, EVENTS, "delivered", 1).await;
    let sent = &hook.received()[0];
    assert_eq!(
        (&sent.method, sent.uri.as_str()),
        (&Method::PATCH, "/orders/9?role=admin")
    );
    assert_eq!(sent.json(), json!({"note": "by hand"}));
    let logged = attempts(&pool, EVENT_ATTEMPTS).await;
    assert_eq!(logged[0].2, r#"{"was":7}"#);
}

/// Have one slot of the one cron trigger be due.
async fn make_one_due(pool: &PgPool) {
    let started = Instant::now();
    loop {
        let moved = sqlx::raw_sql(
            "UPDATE postrust.scheduled_event
             SET scheduled_time = now() - interval '1 hour', next_retry_at = now()
             WHERE id = (SELECT id FROM postrust.scheduled_event
                         ORDER BY scheduled_time DESC LIMIT 1)",
        )
        .execute(pool)
        .await
        .unwrap();
        if moved.rows_affected() == 1 {
            return;
        }
        assert!(started.elapsed() < Duration::from_secs(40), "never planned");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_cron_trigger_has_transforms_too() {
    let hook = Webhook::start(ok).await;
    // Yearly, so that no other slot comes up meanwhile.
    let cron = |body: &str| {
        let mut trigger = CronTrigger::new("report", "0 0 1 1 *", &hook.url);
        trigger.payload = Some(json!({"report": "sales"}));
        trigger.retry_conf.num_retries = 5;
        trigger.retry_conf.retry_interval_seconds = 0;
        trigger.request_transform = Some(
            RequestTransform::new()
                .url("{{$base_url}}/{{$body.payload.report}}")
                .body(body),
        );
        trigger.response_transform = Some(ResponseTransform::new().body("[{{$body.id}}]"));
        let triggers = EventTriggers::new(vec![]).unwrap();
        triggers.cron_triggers(vec![trigger]).unwrap()
    };

    let name = "transforms_cron";
    let pool = database(name, &[]).await;
    serve(
        name,
        cron(r#"{"name": {{$body.name}}, "session": {{$session_variables}}}"#),
    )
    .await;
    make_one_due(&pool).await;
    settled(&pool, "scheduled_event", "delivered", 1).await;
    let sent = &hook.received()[0];
    assert_eq!(sent.uri, "/sales");
    let body = json!({"name": "report", "session": null});
    assert_eq!(sent.json(), body);
    let logged = attempts(&pool, "scheduled_event_invocation_log").await;
    assert_eq!((&logged[0].1["body"], logged[0].2.as_str()), (&body, "[7]"));

    // There is no session to ask.
    let name = "transforms_cron_fails";
    let pool = database(name, &[]).await;
    serve(name, cron(r#"{{getSessionVariable("x-hasura-role")}}"#)).await;
    make_one_due(&pool).await;
    settled(&pool, "scheduled_event", "dead", 1).await;
    let logged = attempts(&pool, "scheduled_event_invocation_log").await;
    assert!(
        logged[0]
            .2
            .starts_with("the request transform failed: body: line 1"),
        "{logged:?}"
    );
    assert_eq!(hook.received().len(), 1);
}
