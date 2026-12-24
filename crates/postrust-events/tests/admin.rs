//! The admin routes and retention, end to end: over HTTP against a built
//! application, on a database with the outbox in it.
//!
//! Needs `DATABASE_URL` as `tests/delivery.rs` does. Run with:
//!
//! ```text
//! cargo test --package postrust-events --test admin -- --include-ignored
//! ```

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use postrust_core::AppConfig;
use postrust_events::{sql, EventTrigger, EventTriggers, Header, Operation};
use postrust_server::{Builder, Host};
use pretty_assertions::assert_eq;
use reqwest::Method;
use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use sqlx::{AssertSqlSafe, PgPool};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SECRET: &str = "the admin secret";
const JWT_SECRET: &str = "a secret of at least thirty-two characters";
const ADMIN_ROLE: &str = "events_operator";

fn database_url() -> String {
    std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/postrust_test".to_string())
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

/// A webhook that says back what it was sent, URL and headers included, and
/// fails its first `failures` requests. Its URL, and how many it got.
async fn echo(failures: usize) -> (String, Arc<AtomicUsize>) {
    async fn answer(
        State((failures, count)): State<(usize, Arc<AtomicUsize>)>,
        uri: Uri,
        headers: HeaderMap,
    ) -> Response {
        let status = match count.fetch_add(1, Ordering::SeqCst) < failures {
            true => StatusCode::SERVICE_UNAVAILABLE,
            false => StatusCode::OK,
        };
        let token = headers["authorization"].to_str().unwrap().to_string();
        (status, format!("got {uri} from {token}")).into_response()
    }
    let count = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/hook/URL-SECRET?key=QUERY-SECRET",
        listener.local_addr().unwrap()
    );
    let router = Router::new()
        .route("/hook/{key}", post(answer))
        .with_state((failures, Arc::clone(&count)));
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (url, count)
}

fn trigger(name: &str, schema: &str, url: &str) -> EventTrigger {
    let mut trigger = EventTrigger::new(name, "orders", vec![Operation::Insert], url);
    trigger.schema = schema.to_string();
    trigger.headers = vec![Header::new("authorization", "Bearer HEADER-SECRET")];
    trigger
}

/// The outbox, and `schema` with a watched `orders` table, as new.
async fn install(pool: &PgPool, schema: &str, trigger: &EventTrigger) {
    run(
        pool,
        format!(
            "BEGIN; SELECT pg_advisory_xact_lock(8100081);
             {}
             DROP SCHEMA IF EXISTS {schema} CASCADE;
             CREATE SCHEMA {schema};
             CREATE TABLE {schema}.orders (id int PRIMARY KEY, note text);
             {}
             DELETE FROM postrust.event_log WHERE trigger_name = '{}';
             COMMIT;",
            sql::install_sql(),
            sql::create_trigger_sql(trigger).unwrap(),
            trigger.name
        ),
    )
    .await;
}

/// Serve the application over HTTP and return where the events are.
async fn serve(plugin: EventTriggers, adjust: impl FnOnce(&mut AppConfig)) -> String {
    let mut config = AppConfig::default();
    config.db_uri = database_url();
    config.db_schemas = vec!["public".to_string()];
    config.db_pool_size = 5;
    config.jwt_secret = Some(JWT_SECRET.to_string());
    config.hasura_admin_secret = Some(SECRET.to_string());
    adjust(&mut config);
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

fn token(role: &str) -> String {
    let claims = json!({"role": role, "exp": chrono::Utc::now().timestamp() + 600,
                        "x-hasura-role": "admin"});
    let key = jsonwebtoken::EncodingKey::from_secret(JWT_SECRET.as_bytes());
    let token = jsonwebtoken::encode(&jsonwebtoken::Header::default(), &claims, &key).unwrap();
    format!("Bearer {token}")
}

async fn send(method: Method, url: &str, headers: &[(&str, &str)]) -> (u16, Value) {
    send_json(method, url, headers, None).await
}

async fn send_json(
    method: Method,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&Value>,
) -> (u16, Value) {
    let mut request = reqwest::Client::new().request(method, url);
    if let Some(body) = body {
        request = request.json(body);
    }
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    if status < 400 {
        assert_eq!(response.headers()["cache-control"], "no-store");
    }
    (status, response.json().await.unwrap_or(Value::Null))
}

/// As an administrator.
async fn ask(method: Method, url: &str) -> (u16, Value) {
    send(method, url, &[("x-hasura-admin-secret", SECRET)]).await
}

/// The same with a body, to fire a trigger by hand.
async fn invoke(events: &str, body: Value) -> (u16, Value) {
    let headers = [("x-hasura-admin-secret", SECRET)];
    send_json(
        Method::POST,
        &format!("{events}/invoke"),
        &headers,
        Some(&body),
    )
    .await
}

/// Wait until the events of `trigger` are exactly `expected`, oldest first.
async fn settled(pool: &PgPool, trigger: &str, expected: &[(&str, i32)]) {
    let expected: Vec<(String, i32)> = expected.iter().map(|(s, n)| (s.to_string(), *n)).collect();
    let started = Instant::now();
    loop {
        let now: Vec<(String, i32)> = sqlx::query_as(
            "SELECT status, tries FROM postrust.event_log WHERE trigger_name = $1
             ORDER BY created_at, id",
        )
        .bind(trigger)
        .fetch_all(pool)
        .await
        .unwrap();
        if now == expected {
            return;
        }
        if started.elapsed() > Duration::from_secs(40) {
            assert_eq!(now, expected, "still so after {:?}", started.elapsed());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn only_id(pool: &PgPool, trigger: &str) -> String {
    sqlx::query_scalar("SELECT id::text FROM postrust.event_log WHERE trigger_name = $1")
        .bind(trigger)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn only_an_administrator_is_answered() {
    let (schema, name) = ("events_auth", "it-auth");
    let (url, count) = echo(0).await;
    let mut trigger = trigger(name, schema, &url);
    trigger.enable_manual = true;
    let pool = admin().await;
    install(&pool, schema, &trigger).await;
    run(
        &pool,
        "INSERT INTO events_auth.orders VALUES (1, 'private')".into(),
    )
    .await;
    let plugin = || {
        EventTriggers::new(vec![trigger.clone()])
            .unwrap()
            .manual_invocation()
    };

    let served = serve(plugin().admin_role(ADMIN_ROLE), |config| {
        // Not even where whoever has no token has the administrator's role.
        config.db_anon_role = Some(ADMIN_ROLE.to_string());
    })
    .await;
    settled(&pool, name, &[("delivered", 1)]).await;
    // Neither a secret nor a role, so nobody is an administrator.
    let locked = serve(plugin(), |config| config.hasura_admin_secret = None).await;

    let id = only_id(&pool, name).await;
    let (user, operator) = (token("web_user"), token(ADMIN_ROLE));
    let secret = ("x-hasura-admin-secret", SECRET);
    let requests = [
        (Method::GET, String::new()),
        (Method::GET, "?limit=not-a-number".to_string()),
        (Method::GET, format!("/{id}")),
        (Method::GET, "/not-an-id".to_string()),
        (Method::POST, format!("/{id}/redeliver")),
        (Method::POST, "/invoke".to_string()),
    ];
    let fire = json!({"name": name, "payload": {}});
    for (method, path) in &requests {
        let served = format!("{served}{path}");
        for (headers, expected) in [
            (vec![], 401),
            (vec![("x-hasura-role", "admin")], 401),
            (vec![("x-hasura-admin-secret", "a guess")], 401),
            // Wrong is refused, whatever comes with it.
            (
                vec![
                    ("x-hasura-admin-secret", "a guess"),
                    ("authorization", &operator),
                ],
                401,
            ),
            (vec![secret, ("x-hasura-role", "user")], 403),
            (vec![("authorization", "Bearer not.a.token")], 401),
            // Its claims say `x-hasura-role: admin`.
            (vec![("authorization", &user)], 403),
        ] {
            let (status, body) = send_json(method.clone(), &served, &headers, Some(&fire)).await;
            assert_eq!(status, expected, "{method} {path} {headers:?}: {body}");
            assert!(!body.to_string().contains("private"), "{body}");
        }

        let locked = format!("{locked}{path}");
        for headers in [
            vec![],
            vec![secret],
            vec![("x-hasura-admin-secret", "")],
            vec![("authorization", operator.as_str())],
        ] {
            let (status, body) = send_json(method.clone(), &locked, &headers, Some(&fire)).await;
            assert!(
                matches!(status, 401 | 403),
                "{method} {path} {headers:?}: {status} {body}"
            );
        }
    }
    // None of them redelivered it, or made another.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(count.load(Ordering::SeqCst), 1);
    settled(&pool, name, &[("delivered", 1)]).await;

    for headers in [
        vec![secret],
        vec![secret, ("x-hasura-role", "admin")],
        vec![("authorization", operator.as_str())],
    ] {
        let (status, body) = send(Method::GET, &format!("{served}/{id}"), &headers).await;
        assert_eq!((status, &body["id"]), (200, &json!(id)), "{headers:?}");
        assert_eq!(body["data"]["new"]["note"], "private");
    }

    let without = serve(plugin().without_admin_routes(), |_| {}).await;
    assert_eq!(ask(Method::GET, &without).await.0, 404);
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn events_are_listed_shown_and_redelivered() {
    let (schema, name) = ("events_admin", "it-admin");
    let (url, count) = echo(2).await;
    let mut trigger = trigger(name, schema, &url);
    // Dead after the first attempt, and after a redelivery's first one.
    trigger.retry_conf.num_retries = 0;
    let pool = admin().await;
    install(&pool, schema, &trigger).await;
    let events = serve(EventTriggers::new(vec![trigger]).unwrap(), |_| {}).await;

    run(
        &pool,
        "INSERT INTO events_admin.orders VALUES (1, 'a')".into(),
    )
    .await;
    settled(&pool, name, &[("dead", 1)]).await;
    let id = only_id(&pool, name).await;
    let redeliver = format!("{events}/{id}/redeliver");

    let (status, reset) = ask(Method::POST, &redeliver).await;
    assert_eq!(status, 202, "{reset}");
    assert_eq!(
        (&reset["status"], &reset["tries"], &reset["settled_at"]),
        (&json!("pending"), &json!(0), &Value::Null)
    );
    let asked = Instant::now();
    while count.load(Ordering::SeqCst) < 2 {
        // The notification found it, and not the poll.
        assert!(asked.elapsed() < Duration::from_secs(3));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    settled(&pool, name, &[("dead", 1)]).await;
    // One already delivered can be delivered again too.
    for times in [3, 4] {
        assert_eq!(ask(Method::POST, &redeliver).await.0, 202);
        settled(&pool, name, &[("delivered", 1)]).await;
        assert_eq!(count.load(Ordering::SeqCst), times);
    }

    let (status, shown) = ask(Method::GET, &format!("{events}/{id}")).await;
    assert_eq!(status, 200);
    assert_eq!(shown["status"], "delivered");
    assert_eq!(shown["table"], json!({"schema": schema, "name": "orders"}));
    assert_eq!(
        shown["data"],
        json!({"old": null, "new": {"id": 1, "note": "a"}})
    );
    assert_eq!(shown["next_attempt_at"], Value::Null);
    assert!(shown["settled_at"].is_string());
    let invocations = shown["invocations"].as_array().unwrap();
    let attempts: Vec<_> = invocations
        .iter()
        .map(|i| (i["attempt"].as_i64(), i["status_code"].as_i64()))
        .collect();
    assert_eq!(
        attempts,
        [
            (Some(1), Some(200)),
            (Some(1), Some(200)),
            (Some(1), Some(503)),
            (Some(1), Some(503))
        ]
    );
    // The webhook repeated its URL and header, and neither is here.
    let response = invocations[0]["response"].as_str().unwrap();
    assert!(response.starts_with("got ***"), "{response}");
    assert!(!shown.to_string().contains("SECRET"), "{shown}");

    run(
        &pool,
        "INSERT INTO events_admin.orders VALUES (2, 'b');
         INSERT INTO events_admin.orders VALUES (3, 'c'), (4, 'd')"
            .into(),
    )
    .await;
    settled(&pool, name, &[("delivered", 1); 4]).await;
    let expected: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM postrust.event_log WHERE trigger_name = $1
         ORDER BY created_at DESC, postrust.event_log.id DESC",
    )
    .bind(name)
    .fetch_all(&pool)
    .await
    .unwrap();
    // A page at a time, two of the events having been captured at one instant.
    let (mut seen, mut before) = (Vec::new(), String::new());
    loop {
        let (status, page) = ask(
            Method::GET,
            &format!("{events}?trigger={name}&limit=1{before}"),
        )
        .await;
        assert_eq!(status, 200, "{page}");
        let listed = page["events"].as_array().unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].get("data").is_none());
        seen.push(listed[0]["id"].as_str().unwrap().to_string());
        match page["next"].as_str() {
            Some(next) => before = format!("&before={next}"),
            None => break,
        }
    }
    assert_eq!(seen, expected);

    run(
        &pool,
        format!(
            "UPDATE postrust.event_log SET status = 'error', next_retry_at = now() + '1 hour',
                 settled_at = NULL WHERE id = '{}';
             UPDATE postrust.event_log SET status = 'pending', settled_at = NULL,
                 locked_until = now() + '1 hour' WHERE id = '{}'",
            expected[0], expected[1]
        ),
    )
    .await;
    for (status, ids) in [
        ("retrying", &expected[..1]),
        ("pending", &expected[1..2]),
        ("delivered", &expected[2..]),
        ("dead", &expected[..0]),
    ] {
        let (_, page) = ask(
            Method::GET,
            &format!("{events}?trigger={name}&status={status}"),
        )
        .await;
        let listed = page["events"].as_array().unwrap();
        let found: Vec<&str> = listed.iter().filter_map(|e| e["id"].as_str()).collect();
        assert_eq!(found, ids, "{status}");
        assert!(listed.iter().all(|e| e["status"] == status), "{page}");
        assert!(listed
            .iter()
            .all(|e| e["in_flight"] == (status == "pending")));
    }

    // One that is waiting for its next attempt does not have to.
    let (status, _) = ask(Method::POST, &format!("{events}/{}/redeliver", expected[0])).await;
    assert_eq!(status, 202);
    let asked = Instant::now();
    loop {
        let (_, shown) = ask(Method::GET, &format!("{events}/{}", expected[0])).await;
        if shown["status"] == "delivered" {
            break;
        }
        assert!(asked.elapsed() < Duration::from_secs(3), "{shown}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Held by a worker, which would record its attempt over the redelivery.
    let (status, body) = ask(Method::POST, &format!("{events}/{}/redeliver", expected[1])).await;
    assert_eq!((status, &body["code"]), (409, &json!("EVENTS_IN_FLIGHT")));
    // One of a trigger this server does not deliver for.
    let foreign: String = sqlx::query_scalar(
        "INSERT INTO postrust.event_log (trigger_name, schema_name, table_name, op, status)
         VALUES ('it-foreign', 's', 't', 'INSERT', 'dead') RETURNING id::text",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let (status, body) = ask(Method::POST, &format!("{events}/{foreign}/redeliver")).await;
    assert_eq!(
        (status, &body["code"]),
        (409, &json!("EVENTS_NOT_CONFIGURED"))
    );
    run(
        &pool,
        "DELETE FROM postrust.event_log WHERE trigger_name = 'it-foreign'".into(),
    )
    .await;

    let nobody = "00000000-0000-0000-0000-000000000000";
    for (method, path, expected) in [
        (Method::GET, "?status=failed".to_string(), 400),
        (Method::GET, "?limit=201".to_string(), 400),
        (Method::GET, "?before=1".to_string(), 400),
        (Method::GET, "?triger=a".to_string(), 400),
        (Method::GET, "/not-an-id".to_string(), 400),
        (Method::GET, format!("/{nobody}"), 404),
        (Method::POST, format!("/{nobody}/redeliver"), 404),
    ] {
        let (status, body) = ask(method, &format!("{events}{path}")).await;
        assert_eq!(status, expected, "{path}: {body}");
        assert!(body["message"].is_string(), "{path}: {body}");
    }
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_trigger_is_invoked_by_hand() {
    let (schema, name) = ("events_manual", "it-manual");
    let (url, count) = echo(1).await;
    let mut manual = trigger(name, schema, &url);
    // Fired by hand and by nothing else.
    manual.operations.clear();
    manual.enable_manual = true;
    manual.retry_conf.num_retries = 1;
    manual.retry_conf.interval_sec = 0;
    let captured = trigger("it-manual-not", schema, &url);
    let pool = admin().await;
    install(&pool, schema, &manual).await;
    let plugin = || EventTriggers::new(vec![manual.clone(), captured.clone()]).unwrap();
    let events = serve(plugin().manual_invocation(), |_| {}).await;

    let payload = json!({"id": 7, "note": [null]});
    let (status, made) = invoke(&events, json!({"name": name, "payload": payload})).await;
    assert_eq!(status, 201, "{made}");
    // Retried as any other event is.
    settled(&pool, name, &[("delivered", 2)]).await;
    assert_eq!(count.load(Ordering::SeqCst), 2);
    let id = only_id(&pool, name).await;
    assert_eq!(made, json!({"event_id": id}));

    let (_, shown) = ask(Method::GET, &format!("{events}/{id}")).await;
    assert_eq!(shown["op"], "MANUAL");
    let sent = &shown["invocations"][1]["request"]["body"];
    assert_eq!(sent["table"], json!({"schema": schema, "name": "orders"}));
    assert_eq!(
        sent["event"],
        json!({
            "op": "MANUAL",
            "data": {"old": null, "new": payload},
            "session_variables": {"x-hasura-role": "admin"}
        })
    );

    for (body, expected, code) in [
        (
            json!({"name": "it-manual-not", "payload": {}}),
            400,
            "EVENTS_NOT_MANUAL",
        ),
        (
            json!({"name": "nobody", "payload": {}}),
            404,
            "EVENTS_NOT_CONFIGURED",
        ),
        (json!({"name": name}), 400, "EVENTS_INVALID"),
        (
            json!({"name": name, "payload": {}, "source": "other"}),
            400,
            "EVENTS_INVALID",
        ),
        (
            json!({"name": name, "payload": {}, "x": 1}),
            400,
            "EVENTS_INVALID",
        ),
        (
            json!({"name": name, "payload": ["\0"]}),
            400,
            "EVENTS_INVALID",
        ),
    ] {
        let (status, answer) = invoke(&events, body.clone()).await;
        assert_eq!(
            (status, &answer["code"]),
            (expected, &json!(code)),
            "{body}: {answer}"
        );
    }
    settled(&pool, name, &[("delivered", 2)]).await;

    // A server that was not told to has no such route.
    let without = serve(plugin(), |_| {}).await;
    let (status, _) = invoke(&without, json!({"name": name, "payload": {}})).await;
    assert_eq!(status, 405);
}

/// How many events of each status `trigger` has, and how many attempts.
async fn kept(pool: &PgPool, trigger: &str) -> (Vec<(String, i64)>, i64) {
    let events = sqlx::query_as(
        "SELECT status, count(*) FROM postrust.event_log WHERE trigger_name = $1
         GROUP BY status ORDER BY status",
    )
    .bind(trigger)
    .fetch_all(pool)
    .await
    .unwrap();
    let attempts = sqlx::query_scalar(
        "SELECT count(*) FROM postrust.event_invocation_log i
         JOIN postrust.event_log e ON e.id = i.event_id WHERE e.trigger_name = $1",
    )
    .bind(trigger)
    .fetch_one(pool)
    .await
    .unwrap();
    (events, attempts)
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn old_delivered_events_are_deleted_and_dead_ones_kept() {
    let (schema, name) = ("events_retention", "it-retention");
    let (url, _) = echo(0).await;
    let trigger = trigger(name, schema, &url);
    let pool = admin().await;
    install(&pool, schema, &trigger).await;
    // More than two batches delivered long ago, one dead as long, and one
    // delivered lately although it was captured long ago. And an old one that
    // is another server's.
    run(
        &pool,
        "DELETE FROM postrust.event_log WHERE trigger_name = 'it-elsewhere';
         INSERT INTO postrust.event_log
             (trigger_name, schema_name, table_name, op, status, created_at, settled_at)
         SELECT 'it-retention', 's', 't', 'INSERT', 'delivered',
                now() - interval '9 days', now() - interval '8 days'
         FROM generate_series(1, 2500)
         UNION ALL VALUES
             ('it-retention', 's', 't', 'INSERT', 'dead',
              now() - interval '9 days', now() - interval '8 days'),
             ('it-retention', 's', 't', 'INSERT', 'delivered',
              now() - interval '9 days', now() - interval '1 day'),
             ('it-elsewhere', 's', 't', 'INSERT', 'delivered',
              now() - interval '9 days', now() - interval '8 days');
         INSERT INTO postrust.event_invocation_log (event_id, attempt, status_code, request)
         SELECT id, 1, 200, '{}' FROM postrust.event_log WHERE trigger_name = 'it-retention'"
            .into(),
    )
    .await;
    let all = (
        vec![("dead".to_string(), 1), ("delivered".into(), 2501)],
        2502,
    );
    assert_eq!(kept(&pool, name).await, all);

    // Nothing is deleted by default.
    let plugin = || EventTriggers::new(vec![trigger.clone()]).unwrap();
    serve(plugin(), |_| {}).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(kept(&pool, name).await, all);

    let week = Duration::from_secs(7 * 24 * 60 * 60);
    let wait_for = |expected: (Vec<(String, i64)>, i64)| {
        let pool = pool.clone();
        async move {
            let started = Instant::now();
            while kept(&pool, name).await != expected {
                assert!(started.elapsed() < Duration::from_secs(20));
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    };
    serve(plugin().keep_delivered_for(week), |_| {}).await;
    wait_for((vec![("dead".into(), 1), ("delivered".into(), 1)], 2)).await;
    // Past the end of that pass, which leaves the dead one alone.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(kept(&pool, name).await.0.len(), 2);
    assert_eq!(
        kept(&pool, "it-elsewhere").await.0,
        [("delivered".into(), 1)]
    );

    serve(plugin().keep_dead_for(week), |_| {}).await;
    wait_for((vec![("delivered".into(), 1)], 1)).await;
    run(
        &pool,
        "DELETE FROM postrust.event_log WHERE trigger_name = 'it-elsewhere'".into(),
    )
    .await;
}

/// With only what the generated grants give, in a database of its own since
/// the outbox is one per database.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn the_grants_are_enough_and_an_older_outbox_is_brought_up_to_date() {
    let (_, address) = database_url()
        .rsplit_once('@')
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .unwrap();
    let host = address.split('/').next().unwrap().to_string();
    let base = database_url();
    let (prefix, _) = base.rsplit_once('@').unwrap();

    let root = admin().await;
    for statement in [
        "DROP DATABASE IF EXISTS events_grants WITH (FORCE)",
        "DROP ROLE IF EXISTS events_grants_server",
        "CREATE ROLE events_grants_server LOGIN PASSWORD 'events_grants'",
        "CREATE DATABASE events_grants",
    ] {
        run(&root, statement.into()).await;
    }
    let pool = PgPool::connect(&format!("{prefix}@{host}/events_grants"))
        .await
        .unwrap();
    let (url, _) = echo(0).await;
    let trigger = trigger("it-grants", "shop", &url);
    // An outbox from before `settled_at`.
    run(
        &pool,
        format!(
            "{}
             ALTER TABLE postrust.event_log DROP COLUMN settled_at;
             INSERT INTO postrust.event_log
                 (trigger_name, schema_name, table_name, op, status, tries)
             VALUES ('it-grants', 'shop', 'orders', 'INSERT', 'delivered', 1);
             CREATE SCHEMA shop;
             CREATE TABLE shop.orders (id int PRIMARY KEY, note text);",
            sql::install_sql()
        ),
    )
    .await;
    run(&pool, sql::grant_sql("events_grants_server").unwrap()).await;

    let build = |plugin: EventTriggers| {
        let mut config = AppConfig::default();
        config.db_uri =
            format!("postgres://events_grants_server:events_grants@{host}/events_grants");
        config.db_schemas = vec!["public".to_string()];
        config.db_pool_size = 5;
        config.hasura_admin_secret = Some(SECRET.to_string());
        async move {
            Builder::new(config, Host::SERVER)
                .plugin(plugin)
                .build()
                .await
        }
    };
    let plugin = || {
        EventTriggers::new(vec![trigger.clone()])
            .unwrap()
            .keep_delivered_for(Duration::from_secs(3600))
    };
    let refusal = |built: anyhow::Result<postrust_server::App>| match built {
        Ok(_) => panic!("started"),
        Err(e) => e.to_string(),
    };
    let refused = refusal(build(plugin()).await);
    assert!(refused.contains("settled_at"), "{refused}");
    run(&pool, sql::install_sql()).await;
    // What was settled counts from the upgrade, so it is not deleted at once.
    let recent: bool = sqlx::query_scalar(
        "SELECT settled_at > now() - interval '1 minute' FROM postrust.event_log",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(recent);
    let refused = refusal(build(plugin()).await);
    assert!(refused.contains("grant_retention_sql"), "{refused}");
    run(
        &pool,
        sql::grant_retention_sql("events_grants_server").unwrap(),
    )
    .await;

    run(
        &pool,
        "INSERT INTO postrust.event_log
             (trigger_name, schema_name, table_name, op, status, settled_at)
         VALUES ('it-grants', 'shop', 'orders', 'INSERT', 'delivered', now() - interval '1 day');
         INSERT INTO postrust.event_invocation_log (event_id, attempt, request)
         SELECT id, 1, '{}' FROM postrust.event_log"
            .into(),
    )
    .await;
    let app = build(plugin()).await.unwrap();
    settled(&pool, "it-grants", &[("delivered", 1)]).await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let events = format!("http://{}/_/events", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app.router).await.unwrap() });
    let id = only_id(&pool, "it-grants").await;
    assert_eq!(ask(Method::GET, &events).await.0, 200);
    let (status, _) = ask(Method::POST, &format!("{events}/{id}/redeliver")).await;
    assert_eq!(status, 202);
    settled(&pool, "it-grants", &[("delivered", 1)]).await;
    let (status, shown) = ask(Method::GET, &format!("{events}/{id}")).await;
    assert_eq!(status, 200);
    assert_eq!(shown["invocations"].as_array().unwrap().len(), 2, "{shown}");

    // An outbox from before events could be made by hand serves a server that
    // makes none, whatever its triggers allow.
    run(
        &pool,
        "ALTER TABLE postrust.event_log DROP CONSTRAINT event_log_op_check,
             ADD CONSTRAINT event_log_op_check CHECK (op IN ('INSERT', 'UPDATE', 'DELETE'))"
            .into(),
    )
    .await;
    let manual = || {
        let mut trigger = trigger.clone();
        trigger.enable_manual = true;
        EventTriggers::new(vec![trigger]).unwrap()
    };
    build(manual()).await.unwrap();
    let refused = refusal(build(manual().manual_invocation()).await);
    for part in ["MANUAL", "sql::install_sql()"] {
        assert!(refused.contains(part), "{part} not in: {refused}");
    }
    run(&pool, sql::install_sql()).await;
    let refused = refusal(build(manual().manual_invocation()).await);
    let grant = "sql::grant_manual_sql(\"events_grants_server\")";
    assert!(refused.contains(grant), "{refused}");
    run(
        &pool,
        sql::grant_manual_sql("events_grants_server").unwrap(),
    )
    .await;

    let app = build(manual().manual_invocation()).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let events = format!("http://{}/_/events", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app.router).await.unwrap() });
    let (status, made) = invoke(&events, json!({"name": "it-grants", "payload": null})).await;
    assert_eq!(status, 201, "{made}");
    settled(&pool, "it-grants", &[("delivered", 1), ("delivered", 1)]).await;
}
