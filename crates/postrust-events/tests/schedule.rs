//! Cron triggers and one-off scheduled events, end to end: the plugin built into
//! an application, and an HTTP server in this process as the webhook.
//!
//! Standard cron has no slot shorter than a minute, so no test waits for one to
//! come up. A server writes the slots down, the test moves some into the past,
//! and the server finds them due. One-off events are due when they are said to
//! be, and those tests do wait for the clock.
//!
//! Needs `DATABASE_URL` as `tests/delivery.rs` does. Each test has a database of
//! its own, because every server delivers every one-off event there is. Run
//! with:
//!
//! ```text
//! cargo test --package postrust-events --test schedule -- --include-ignored
//! ```

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use postrust_core::AppConfig;
use postrust_events::{
    sql, Cancellation, CronTrigger, EventTrigger, EventTriggers, Header, Operation, ScheduledEvent,
};
use postrust_server::{App, Builder, Host};
use pretty_assertions::assert_eq;
use reqwest::Method;
use serde_json::{json, Value};
use sqlx::{AssertSqlSafe, PgPool};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SECRET: &str = "the admin secret";
const JWT_SECRET: &str = "a secret of at least thirty-two characters";
const EVERY_MINUTE: &str = "* * * * *";

/// `DATABASE_URL` with another database, and as another user if one is given.
fn url_of(database: &str, user: Option<&str>) -> String {
    let url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/postrust_test".into());
    let (scheme, rest) = url.split_once("://").unwrap();
    let (credentials, address) = rest.rsplit_once('@').unwrap();
    let host = address.split('/').next().unwrap();
    format!(
        "{scheme}://{}@{host}/{database}",
        user.unwrap_or(credentials)
    )
}

async fn run(pool: &PgPool, sql: impl Into<String>) {
    sqlx::raw_sql(AssertSqlSafe(sql.into()))
        .execute(pool)
        .await
        .unwrap();
}

/// A new database called `name`, with nothing in it.
async fn empty_database(name: &str) -> PgPool {
    let url = std::env::var("DATABASE_URL").unwrap_or_else(|_| url_of("postrust_test", None));
    let root = PgPool::connect(&url).await.unwrap();
    run(
        &root,
        format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
    )
    .await;
    run(&root, format!("CREATE DATABASE {name}")).await;
    PgPool::connect(&url_of(name, None)).await.unwrap()
}

/// The same with the outbox in it.
async fn database(name: &str) -> PgPool {
    let pool = empty_database(name).await;
    run(&pool, sql::install_sql()).await;
    pool
}

async fn build(url: String, plugin: EventTriggers) -> anyhow::Result<App> {
    let mut config = AppConfig::default();
    config.db_uri = url;
    config.db_schemas = vec!["public".to_string()];
    config.db_pool_size = 5;
    config.jwt_secret = Some(JWT_SECRET.to_string());
    config.hasura_admin_secret = Some(SECRET.to_string());
    Builder::new(config, Host::SERVER)
        .plugin(plugin)
        .build()
        .await
}

/// Start a server on `database`, and return where its events are.
async fn serve(database: &str, plugin: EventTriggers) -> String {
    let app = build(url_of(database, None), plugin).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/_/events", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app.router).await.unwrap() });
    url
}

fn plugin() -> EventTriggers {
    EventTriggers::new(vec![]).unwrap()
}

fn with_cron(triggers: Vec<CronTrigger>) -> EventTriggers {
    plugin().cron_triggers(triggers).unwrap()
}

/// What the webhook answers to its nth request, counted from 0.
type Answer = fn(usize) -> StatusCode;

/// An HTTP server that remembers what it was sent, and says back its URL and
/// the token it was sent.
#[derive(Clone)]
struct Webhook {
    received: Arc<Mutex<Vec<Value>>>,
    answer: Answer,
    url: String,
}

impl Webhook {
    async fn start(answer: Answer) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let webhook = Webhook {
            received: Arc::default(),
            answer,
            url: format!(
                "http://{}/hook/URL-SECRET?key=QUERY-SECRET",
                listener.local_addr().unwrap()
            ),
        };
        let router = Router::new()
            .route("/hook/{key}", post(Self::receive))
            .with_state(webhook.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        webhook
    }

    async fn receive(
        State(webhook): State<Webhook>,
        uri: Uri,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Response {
        let mut received = webhook.received.lock().unwrap();
        received.push(body);
        let token = headers.get("authorization").map(|v| v.to_str().unwrap());
        let status = (webhook.answer)(received.len() - 1);
        (status, format!("got {uri} from {token:?}")).into_response()
    }

    fn received(&self) -> Vec<Value> {
        self.received.lock().unwrap().clone()
    }

    fn cron(&self, name: &str) -> CronTrigger {
        CronTrigger::new(name, EVERY_MINUTE, &self.url)
    }
}

fn ok(_: usize) -> StatusCode {
    StatusCode::OK
}

/// Wait until `sql`, which selects one boolean, is true.
async fn until(pool: &PgPool, sql: &str) {
    let started = Instant::now();
    loop {
        let done: bool = sqlx::query_scalar(AssertSqlSafe(sql.to_string()))
            .fetch_one(pool)
            .await
            .unwrap();
        if done {
            return;
        }
        assert!(started.elapsed() < Duration::from_secs(40), "never: {sql}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Wait until the slots of `trigger` have been written down.
async fn planned(pool: &PgPool, trigger: &str) {
    until(
        pool,
        &format!(
            "SELECT count(*) >= 100 FROM postrust.scheduled_event WHERE trigger_name = '{trigger}'"
        ),
    )
    .await;
}

/// Move the `count` next slots of `trigger` back by `by`, so that they came due
/// long ago.
async fn make_due(pool: &PgPool, trigger: &str, count: i64, by: &str) {
    sqlx::query(
        "UPDATE postrust.scheduled_event AS e
         SET scheduled_time = e.scheduled_time - $3::text::interval,
             next_retry_at = e.next_retry_at - $3::text::interval
         FROM (SELECT id FROM postrust.scheduled_event
               WHERE trigger_name = $1 AND scheduled_time > now()
               ORDER BY scheduled_time LIMIT $2) AS next
         WHERE e.id = next.id",
    )
    .bind(trigger)
    .bind(count)
    .bind(by)
    .execute(pool)
    .await
    .unwrap();
}

/// The status and tries of everything that has come due, in order.
async fn due(pool: &PgPool) -> Vec<(String, i32)> {
    sqlx::query_as(
        "SELECT status, tries FROM postrust.scheduled_event WHERE scheduled_time <= now()
         ORDER BY scheduled_time, id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_cron_trigger_fires() {
    let pool = database("schedule_fires").await;
    let hook = Webhook::start(ok).await;
    let mut trigger = hook.cron("eod reports");
    trigger.payload = Some(json!({"report": "sales"}));
    trigger.comment = Some("nightly".into());
    trigger.headers = vec![Header::new("authorization", "Bearer HEADER-SECRET")];
    let events = serve("schedule_fires", with_cron(vec![trigger])).await;
    planned(&pool, "eod reports").await;
    // None of them before its time.
    assert!(hook.received().is_empty());

    make_due(&pool, "eod reports", 1, "1 hour").await;
    until(
        &pool,
        "SELECT count(*) = 1 FROM postrust.scheduled_event WHERE status = 'delivered'",
    )
    .await;
    let (id, scheduled_time): (uuid::Uuid, chrono::DateTime<chrono::Utc>) = sqlx::query_as(
        "SELECT id, scheduled_time FROM postrust.scheduled_event WHERE status = 'delivered'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        hook.received(),
        [json!({
            "id": id,
            "name": "eod reports",
            "scheduled_time": scheduled_time,
            "payload": {"report": "sales"},
            "comment": "nightly"
        })]
    );

    let (status, shown) = ask(Method::GET, &format!("{events}/scheduled/{id}"), None).await;
    assert_eq!(status, 200, "{shown}");
    assert_eq!(
        (&shown["type"], &shown["trigger"], &shown["status"]),
        (&json!("cron"), &json!("eod reports"), &json!("delivered"))
    );
    assert_eq!(shown["invocations"][0]["status_code"], 200);
    assert!(!shown.to_string().contains("SECRET"), "{shown}");
}

/// Two servers with one configuration on one database, and a hundred slots due
/// at once: more than either has in flight.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn two_servers_deliver_each_slot_once() {
    let pool = database("schedule_replicas").await;
    let hook = Webhook::start(ok).await;
    for _ in 0..2 {
        serve("schedule_replicas", with_cron(vec![hook.cron("a")])).await;
    }
    planned(&pool, "a").await;
    // Both have had time to write theirs down.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let slots: Vec<(chrono::DateTime<chrono::Utc>,)> =
        sqlx::query_as("SELECT scheduled_time FROM postrust.scheduled_event")
            .fetch_all(&pool)
            .await
            .unwrap();
    let distinct: HashSet<_> = slots.iter().collect();
    assert_eq!(distinct.len(), slots.len());

    make_due(&pool, "a", 100, "200 minutes").await;
    until(
        &pool,
        "SELECT count(*) >= 100 FROM postrust.scheduled_event WHERE status = 'delivered'",
    )
    .await;
    // Past another look by both.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let settled = due(&pool).await;
    // More only if a minute began meanwhile.
    assert!((100..=102).contains(&settled.len()), "{}", settled.len());
    assert!(
        settled.iter().all(|s| *s == ("delivered".to_string(), 1)),
        "{settled:?}"
    );
    let received = hook.received();
    let times: HashSet<&str> = received
        .iter()
        .map(|body| body["scheduled_time"].as_str().unwrap())
        .collect();
    assert_eq!(
        (received.len(), times.len()),
        (settled.len(), settled.len())
    );
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_failed_delivery_is_retried() {
    let pool = database("schedule_retry").await;
    let hook = Webhook::start(|n| match n {
        0 => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::OK,
    })
    .await;
    let mut trigger = hook.cron("a");
    trigger.retry_conf.num_retries = 2;
    trigger.retry_conf.retry_interval_seconds = 1;
    serve("schedule_retry", with_cron(vec![trigger])).await;
    planned(&pool, "a").await;
    make_due(&pool, "a", 1, "1 hour").await;
    until(
        &pool,
        "SELECT count(*) = 1 FROM postrust.scheduled_event WHERE status = 'delivered' AND tries = 2",
    )
    .await;

    let attempts: Vec<(i32, Option<i32>)> = sqlx::query_as(
        "SELECT attempt, status_code FROM postrust.scheduled_event_invocation_log ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(attempts, [(1, Some(503)), (2, Some(200))]);
    // The same body both times.
    let received = hook.received();
    assert_eq!(received.len(), 2);
    assert_eq!(received[0], received[1]);
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn what_is_later_than_the_tolerance_is_dropped() {
    let pool = database("schedule_tolerance").await;
    let hook = Webhook::start(ok).await;
    serve("schedule_tolerance", with_cron(vec![hook.cron("a")])).await;
    planned(&pool, "a").await;
    // As if every server had been down: 9 hours, 8 with an attempt made before,
    // and 5. The tolerance is 6.
    make_due(&pool, "a", 1, "5 hours").await;
    run(
        &pool,
        "INSERT INTO postrust.scheduled_event
             (trigger_name, schedule, scheduled_time, next_retry_at, status, tries)
         VALUES ('a', '* * * * *', now() - interval '9 hours', now(), 'pending', 0),
                ('a', '* * * * *', now() - interval '8 hours', now(), 'error', 1)",
    )
    .await;
    until(
        &pool,
        "SELECT count(*) = 0 FROM postrust.scheduled_event
         WHERE scheduled_time < now() - interval '1 hour' AND settled_at IS NULL",
    )
    .await;
    assert_eq!(
        due(&pool).await[..3],
        [
            ("dead".to_string(), 0),
            ("dead".into(), 1),
            ("delivered".into(), 1)
        ]
    );
    let logged: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM postrust.scheduled_event_invocation_log i
         JOIN postrust.scheduled_event e ON e.id = i.event_id WHERE e.status = 'dead'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(logged, 0);
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_trigger_that_was_removed_does_not_fire() {
    let name = "schedule_removed";
    let pool = database(name).await;
    let hook = Webhook::start(ok).await;
    let triggers = vec![hook.cron("kept"), hook.cron("Bob's")];

    // A server that has both, and stops. In a runtime of its own, whose end
    // takes the background task with it.
    let first = std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            serve(name, with_cron(triggers)).await;
            let pool = PgPool::connect(&url_of(name, None)).await.unwrap();
            planned(&pool, "kept").await;
            planned(&pool, "Bob''s").await;
        });
        runtime.shutdown_background();
    });
    tokio::task::spawn_blocking(|| first.join().unwrap())
        .await
        .unwrap();

    // And its next version, which has one.
    serve(name, with_cron(vec![hook.cron("kept")])).await;
    make_due(&pool, "Bob's", 100, "200 minutes").await;
    make_due(&pool, "kept", 1, "200 minutes").await;
    // Left from another schedule of the one that is kept.
    run(
        &pool,
        "INSERT INTO postrust.scheduled_event
             (trigger_name, schedule, scheduled_time, next_retry_at)
         VALUES ('kept', '1 1 1 1 *', now() - interval '1 minute', now() - interval '1 minute')",
    )
    .await;
    until(
        &pool,
        "SELECT count(*) >= 1 FROM postrust.scheduled_event WHERE status = 'delivered'",
    )
    .await;
    // Past another look.
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert!(hook.received().iter().all(|body| body["name"] == "kept"));
    let left: Vec<(String, String, i32)> = sqlx::query_as(
        "SELECT DISTINCT trigger_name, status, tries FROM postrust.scheduled_event
         WHERE trigger_name = 'Bob''s' OR schedule = '1 1 1 1 *' ORDER BY 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        left,
        [
            ("Bob's".to_string(), "pending".to_string(), 0),
            ("kept".into(), "pending".into(), 0)
        ]
    );

    run(&pool, sql::drop_cron_trigger_sql("Bob's").unwrap()).await;
    until(
        &pool,
        "SELECT count(*) = 0 FROM postrust.scheduled_event WHERE trigger_name = 'Bob''s'",
    )
    .await;
}

// ---------------------------------------------------------------------------
// One-off events.
// ---------------------------------------------------------------------------

async fn send(
    method: Method,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&Value>,
) -> (u16, Value) {
    let mut request = reqwest::Client::new().request(method, url);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    if let Some(body) = body {
        request = request.json(body);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

/// As an administrator.
async fn ask(method: Method, url: &str, body: Option<&Value>) -> (u16, Value) {
    send(method, url, &[("x-hasura-admin-secret", SECRET)], body).await
}

fn token(role: &str) -> String {
    let claims = json!({"role": role, "exp": chrono::Utc::now().timestamp() + 600,
                        "x-hasura-role": "admin"});
    let key = jsonwebtoken::EncodingKey::from_secret(JWT_SECRET.as_bytes());
    let token = jsonwebtoken::encode(&jsonwebtoken::Header::default(), &claims, &key).unwrap();
    format!("Bearer {token}")
}

fn in_seconds(seconds: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() + chrono::TimeDelta::seconds(seconds)
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn one_off_events_are_created_listed_and_cancelled() {
    let pool = database("schedule_one_off").await;
    let hook = Webhook::start(ok).await;
    let events = serve(
        "schedule_one_off",
        with_cron(vec![hook.cron("a")])
            .scheduled_events()
            .admin_role("events_operator"),
    )
    .await;
    planned(&pool, "a").await;
    let scheduled = format!("{events}/scheduled");
    let event = |seconds| {
        json!({
            "webhook": hook.url,
            "schedule_at": in_seconds(seconds),
            "payload": {"email": "a@example.com"},
            "headers": [{"name": "authorization", "value": "Bearer HEADER-SECRET"}],
            "retry_conf": {"num_retries": 1},
            "comment": "a comment"
        })
    };

    let create = |body: Value| {
        let url = scheduled.clone();
        async move {
            let (status, created) = ask(Method::POST, &url, Some(&body)).await;
            assert_eq!((status, &created["message"]), (201, &json!("success")));
            created["event_id"].as_str().unwrap().to_string()
        }
    };
    let (soon, later, cancelled) = (
        create(event(2)).await,
        create(event(3600)).await,
        create(event(3)).await,
    );

    // Nobody else creates, sees or cancels one.
    let (user, operator) = (token("web_user"), token("events_operator"));
    let rows = "SELECT count(*) FROM postrust.scheduled_event WHERE trigger_name IS NULL
                AND status <> 'cancelled'";
    for (method, path, body) in [
        (Method::GET, String::new(), None),
        (Method::POST, String::new(), Some(event(3600))),
        // Not even told that it is malformed.
        (Method::POST, String::new(), Some(json!({"a": 1}))),
        (Method::GET, format!("/{later}"), None),
        (Method::POST, format!("/{later}/cancel"), None),
    ] {
        let url = format!("{scheduled}{path}");
        for (headers, expected) in [
            (vec![], 401),
            (vec![("x-hasura-admin-secret", "a guess")], 401),
            (
                vec![("x-hasura-admin-secret", SECRET), ("x-hasura-role", "user")],
                403,
            ),
            (vec![("authorization", user.as_str())], 403),
        ] {
            let (status, answer) = send(method.clone(), &url, &headers, body.as_ref()).await;
            assert_eq!(status, expected, "{method} {path} {headers:?}: {answer}");
            assert!(!answer.to_string().contains("example.com"), "{answer}");
        }
    }
    let count: i64 = sqlx::query_scalar(rows).fetch_one(&pool).await.unwrap();
    assert_eq!(count, 3);

    let cancel = |id: &str| format!("{scheduled}/{id}/cancel");
    let headers = [("authorization", operator.as_str())];
    let (status, answer) = send(Method::POST, &cancel(&cancelled), &headers, None).await;
    assert_eq!(status, 200, "{answer}");
    let (status, answer) = ask(Method::POST, &cancel(&cancelled), None).await;
    assert_eq!(
        (status, &answer["code"]),
        (409, &json!("EVENTS_SETTLED")),
        "{answer}"
    );

    until(
        &pool,
        &format!("SELECT status = 'delivered' FROM postrust.scheduled_event WHERE id = '{soon}'"),
    )
    .await;
    // Past the cancelled one's time and another look.
    tokio::time::sleep(Duration::from_secs(8)).await;
    let received: Vec<Value> = hook
        .received()
        .into_iter()
        .filter(|body| body.get("name").is_none())
        .collect();
    assert_eq!(received.len(), 1, "{received:?}");
    let body = &received[0];
    assert_eq!(body["id"], json!(soon));
    assert_eq!(body["payload"], json!({"email": "a@example.com"}));
    assert_eq!(body["comment"], "a comment");
    assert!(body["scheduled_time"].is_string() && body["created_at"].is_string());
    assert_eq!(body.as_object().unwrap().len(), 5, "{body}");

    let list = |query: &str| {
        let url = format!("{scheduled}{query}");
        async move {
            let (status, page) = ask(Method::GET, &url, None).await;
            assert_eq!(status, 200, "{page}");
            assert!(!page.to_string().contains("SECRET"), "{page}");
            page
        }
    };
    let ids = |page: &Value| -> Vec<String> {
        let listed = page["events"].as_array().unwrap();
        listed
            .iter()
            .map(|event| event["id"].as_str().unwrap().to_string())
            .collect()
    };
    let page = list("?type=one_off").await;
    // Latest scheduled first.
    assert_eq!(ids(&page), [later.clone(), cancelled.clone(), soon.clone()]);
    assert_eq!(page["events"][0]["status"], "pending");
    assert_eq!(page["events"][0]["trigger"], Value::Null);
    let first = list("?type=one_off&limit=2").await;
    let before = first["next"].as_str().unwrap();
    let rest = list(&format!("?type=one_off&limit=2&before={before}")).await;
    assert_eq!(
        (ids(&rest), &rest["next"]),
        (vec![soon.clone()], &Value::Null)
    );
    assert_eq!(ids(&list("?status=cancelled").await), [cancelled]);
    let cron = list("?type=cron&trigger=a&status=pending&limit=1").await;
    let occurrence = ids(&cron).remove(0);

    for id in [&soon, &later] {
        let (status, shown) = ask(Method::GET, &format!("{scheduled}/{id}"), None).await;
        assert_eq!(status, 200);
        assert_eq!(shown["payload"], json!({"email": "a@example.com"}));
        assert_eq!(shown["comment"], "a comment");
        // The webhook said back its URL and the header.
        assert!(!shown.to_string().contains("SECRET"), "{shown}");
        assert!(!shown.to_string().contains("127.0.0.1"), "{shown}");
    }

    // One being delivered.
    run(
        &pool,
        format!(
            "UPDATE postrust.scheduled_event SET locked_until = now() + interval '1 hour'
             WHERE id = '{later}'"
        ),
    )
    .await;
    let (status, answer) = ask(Method::POST, &cancel(&later), None).await;
    assert_eq!((status, &answer["code"]), (409, &json!("EVENTS_IN_FLIGHT")));

    let nobody = "00000000-0000-0000-0000-000000000000";
    let bad = |change: Value| {
        let mut event = event(3600);
        event
            .as_object_mut()
            .unwrap()
            .extend(change.as_object().unwrap().clone());
        Some(event)
    };
    for (method, path, body, expected) in [
        (Method::POST, format!("/{nobody}/cancel"), None, 404),
        // A cron trigger's, which would come back.
        (Method::POST, format!("/{occurrence}/cancel"), None, 404),
        (Method::POST, "/not-an-id/cancel".into(), None, 400),
        (Method::GET, format!("/{nobody}"), None, 404),
        (Method::GET, "?type=event".into(), None, 400),
        (
            Method::POST,
            String::new(),
            bad(json!({"webhook": "ftp://a"})),
            400,
        ),
        (
            Method::POST,
            String::new(),
            bad(json!({"request_transform": {}})),
            400,
        ),
        (
            Method::POST,
            String::new(),
            bad(json!({"schedule_at": "tomorrow"})),
            400,
        ),
        (
            Method::POST,
            String::new(),
            bad(json!({"payload": "a\0"})),
            400,
        ),
        // The server's own secrets, which it was not told to share.
        (
            Method::POST,
            String::new(),
            bad(json!({"headers": [{"name": "a", "value_from_env": "PATH"}]})),
            400,
        ),
    ] {
        let url = format!("{scheduled}{path}");
        let (status, answer) = ask(method, &url, body.as_ref()).await;
        assert_eq!(status, expected, "{path} {body:?}: {answer}");
        assert!(answer["message"].is_string(), "{answer}");
    }

    // A server that does not deliver them does not take them either.
    let without = serve("schedule_one_off", with_cron(vec![hook.cron("a")])).await;
    let url = format!("{without}/scheduled");
    assert_eq!(ask(Method::GET, &url, None).await.0, 200);
    assert_eq!(ask(Method::POST, &url, Some(&event(1))).await.0, 405);
}

/// A template reads the environment as `webhook_from_env` does, so it is held to
/// the same list.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_one_off_event_fills_in_only_the_variables_offered() {
    let name = "schedule_templates";
    let pool = database(name).await;
    let hook = Webhook::start(ok).await;
    std::env::set_var("IT_SCHEDULE_TEMPLATE_HOOK", &hook.url);
    let events = serve(
        name,
        plugin().scheduled_event_variable("IT_SCHEDULE_TEMPLATE_HOOK"),
    )
    .await;
    let url = format!("{events}/scheduled");

    let mut event = json!({
        "webhook": "{{IT_SCHEDULE_TEMPLATE_HOOK}}",
        "schedule_at": in_seconds(0),
        "headers": [{"name": "authorization", "value": "Bearer {{PGRST_DB_URI}}"}]
    });
    let (status, refused) = ask(Method::POST, &url, Some(&event)).await;
    assert_eq!(status, 400, "{refused}");
    assert!(refused.to_string().contains("PGRST_DB_URI"), "{refused}");

    // Stored without asking anyone, it is refused by the server delivering it.
    let mut stored = ScheduledEvent::new(in_seconds(0), &hook.url);
    stored.headers = vec![Header::new("authorization", "Bearer {{PGRST_DB_URI}}")];
    let id = stored.create(&pool).await.unwrap();
    until(
        &pool,
        &format!("SELECT status = 'dead' FROM postrust.scheduled_event WHERE id = '{id}'"),
    )
    .await;
    assert_eq!(hook.received.lock().unwrap().len(), 0);

    event["headers"] = json!([{"name": "authorization", "value": "Bearer HEADER-SECRET"}]);
    let (status, created) = ask(Method::POST, &url, Some(&event)).await;
    assert_eq!(status, 201, "{created}");
    until(
        &pool,
        "SELECT count(*) = 1 FROM postrust.scheduled_event
         WHERE status = 'delivered' AND webhook = '{{IT_SCHEDULE_TEMPLATE_HOOK}}'",
    )
    .await;
    assert_eq!(hook.received.lock().unwrap().len(), 1);
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn one_off_events_are_created_and_cancelled_from_rust() {
    let pool = database("schedule_rust").await;
    let hook = Webhook::start(ok).await;
    // `PATH` is there and not offered, the other offered and not there.
    serve(
        "schedule_rust",
        plugin().scheduled_event_variable("IT_SCHEDULE_NOT_SET"),
    )
    .await;

    // With the transaction it was created in, or not at all.
    let mut tx = pool.begin().await.unwrap();
    ScheduledEvent::new(in_seconds(0), &hook.url)
        .create(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();

    let id = ScheduledEvent::new(in_seconds(0), &hook.url)
        .create(&pool)
        .await
        .unwrap();
    // Too late to be attempted, being asked for a day ago.
    let late = ScheduledEvent::new(in_seconds(-86_400), &hook.url)
        .create(&pool)
        .await
        .unwrap();
    let mut from_env = Vec::new();
    for variable in ["PATH", "IT_SCHEDULE_NOT_SET"] {
        let mut event = ScheduledEvent::new(in_seconds(0), &hook.url);
        event.headers = vec![Header::from_env("a", variable)];
        from_env.push(event.create(&pool).await.unwrap());
    }
    until(
        &pool,
        "SELECT count(*) = 4 FROM postrust.scheduled_event WHERE settled_at IS NOT NULL",
    )
    .await;
    let received = hook.received();
    assert_eq!(received.len(), 1, "{received:?}");
    assert_eq!(received[0]["id"], json!(id));

    // A failed attempt each, whose response says why.
    for (id, says) in from_env.iter().zip(["may not use", "is not set"]) {
        let (status, response): (String, String) = sqlx::query_as(
            "SELECT e.status, i.response FROM postrust.scheduled_event e
             JOIN postrust.scheduled_event_invocation_log i ON i.event_id = e.id
             WHERE e.id = $1 AND i.status_code IS NULL",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "dead");
        assert!(response.contains(says), "{response}");
    }

    let waiting = ScheduledEvent::new(in_seconds(3600), &hook.url)
        .create(&pool)
        .await
        .unwrap();
    for (id, expected) in [
        (waiting, Cancellation::Cancelled),
        (waiting, Cancellation::Settled),
        (late, Cancellation::Settled),
        (uuid::Uuid::nil(), Cancellation::NotFound),
    ] {
        assert_eq!(ScheduledEvent::cancel(id, &pool).await.unwrap(), expected);
    }
}

/// With a role that has only what the generated SQL gives, starting from an
/// outbox made before there were scheduled deliveries.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn an_older_outbox_is_refused_only_where_it_matters() {
    let name = "schedule_grants";
    let pool = empty_database(name).await;
    let hook = Webhook::start(ok).await;
    run(
        &pool,
        format!(
            "{}
             DROP TABLE postrust.scheduled_event, postrust.scheduled_event_invocation_log;
             CREATE TABLE orders (id int PRIMARY KEY);
             DROP ROLE IF EXISTS schedule_grants_server;
             CREATE ROLE schedule_grants_server LOGIN PASSWORD 'schedule_grants';
             {}",
            sql::install_sql(),
            sql::grant_sql("schedule_grants_server").unwrap()
        ),
    )
    .await;
    let start = |plugin| {
        build(
            url_of(name, Some("schedule_grants_server:schedule_grants")),
            plugin,
        )
    };
    let refusal = |built: anyhow::Result<App>| match built {
        Ok(_) => panic!("started"),
        Err(e) => e.to_string(),
    };
    let cron = || with_cron(vec![hook.cron("a")]);

    // Event triggers alone need nothing new.
    let event = EventTrigger::new("e", "orders", vec![Operation::Insert], &hook.url);
    start(EventTriggers::new(vec![event]).unwrap())
        .await
        .unwrap();
    for plugin in [cron(), plugin().scheduled_events()] {
        let refused = refusal(start(plugin).await);
        for part in ["postrust.scheduled_event", "sql::install_sql()"] {
            assert!(refused.contains(part), "{part} not in: {refused}");
        }
    }

    run(&pool, sql::install_sql()).await;
    let refused = refusal(start(cron()).await);
    for part in [
        "DELETE on postrust.scheduled_event",
        "INSERT on postrust.scheduled_event_invocation_log",
        "sql::grant_scheduled_sql(\"schedule_grants_server\")",
    ] {
        assert!(refused.contains(part), "{part} not in: {refused}");
    }

    // Enough for everything: planning, delivering, one-off events, retention.
    run(
        &pool,
        sql::grant_scheduled_sql("schedule_grants_server").unwrap(),
    )
    .await;
    run(
        &pool,
        "INSERT INTO postrust.scheduled_event
             (trigger_name, schedule, scheduled_time, next_retry_at, status, settled_at)
         VALUES ('a', 'x', now() - interval '3 days', now(), 'delivered', now() - interval '3 days'),
                ('a', 'x', now() - interval '4 days', now(), 'dead', now() - interval '3 days'),
                ('b', 'x', now() - interval '3 days', now(), 'delivered', now() - interval '3 days');
         INSERT INTO postrust.scheduled_event
             (scheduled_time, next_retry_at, status, settled_at, webhook, num_retries,
              retry_interval_seconds, timeout_seconds, tolerance_seconds)
         VALUES (now(), now(), 'cancelled', now() - interval '3 days', 'http://a', 0, 0, 1, 1)",
    )
    .await;
    start(
        cron()
            .scheduled_events()
            .keep_delivered_for(Duration::from_secs(24 * 60 * 60)),
    )
    .await
    .unwrap();
    planned(&pool, "a").await;
    make_due(&pool, "a", 1, "1 hour").await;
    ScheduledEvent::new(in_seconds(0), &hook.url)
        .create(&pool)
        .await
        .unwrap();
    until(
        &pool,
        "SELECT count(*) = 2 FROM postrust.scheduled_event
         WHERE status = 'delivered' AND settled_at > now() - interval '1 hour'",
    )
    .await;
    // Old ones are gone, but for the dead one and another server's.
    until(
        &pool,
        "SELECT array_agg(trigger_name || ' ' || status ORDER BY trigger_name)
                = '{a dead,b delivered}'
         FROM postrust.scheduled_event WHERE settled_at < now() - interval '1 day'",
    )
    .await;
}
