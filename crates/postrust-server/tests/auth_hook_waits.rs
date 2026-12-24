//! The auth hook and time: a hook that does not answer, and an answer that
//! says how long it holds. What the hook is sent, and how its answers are
//! read, is tested in `auth_hook.rs`.
//!
//! `DATABASE_URL` must name a superuser on a database this may create tables
//! in:
//!
//! ```text
//! cargo test --package postrust-server --features graphql --test auth_hook_waits -- --ignored
//! ```

#![cfg(feature = "graphql")]

mod socket;

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, Request};
use axum::response::{IntoResponse, Response};
use axum::Router;
use futures::StreamExt;
use jsonwebtoken::{encode, EncodingKey, Header};
use postrust_core::AppConfig;
use postrust_server::{build, Host};
use serde_json::{json, Value};
use socket::{listen, Frame, Socket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tower::ServiceExt;

const ADMIN: &str = "s3cret";
const JWT_SECRET: &str = "reallyreallyreallyreallyverysafe";

/// How long `brief`'s identity holds.
const BRIEF: Duration = Duration::from_secs(2);

/// The document reaches `build` through the environment, which the tests of
/// this process share.
///
/// Tables are made and dropped under it too: a table dropped while another
/// test's application reads the catalog leaves that application with no
/// GraphQL schema.
static ENVIRONMENT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The `x-who` of each caller the hook was asked about.
type Asked = Arc<Mutex<Vec<String>>>;

/// A hook that knows callers by an `x-who` header. All of them are user 2.
async fn hook() -> (String, Asked) {
    let asked = Asked::default();
    let seen = asked.clone();
    let app = Router::new().fallback(move |headers: HeaderMap| {
        let seen = seen.clone();
        async move {
            let who = headers
                .get("x-who")
                .and_then(|who| who.to_str().ok())
                .unwrap_or_default()
                .to_string();
            seen.lock().unwrap().push(who.clone());
            answer(&who).await
        }
    });
    let address = listen(&app).await;
    (format!("http://{address}/who"), asked)
}

async fn answer(who: &str) -> Response {
    let user = json!({"X-Hasura-Role": "user", "X-Hasura-User-Id": "2"}).to_string();
    match who {
        "brief" => {
            let holds = format!("private, max-age={}", BRIEF.as_secs());
            ([(header::CACHE_CONTROL, holds)], user).into_response()
        }
        "zero" => ([(header::CACHE_CONTROL, "max-age=0")], user).into_response(),
        // The other way a hook says it: a date. Whole seconds, so one more
        // than `brief` has, or it could be over before it began.
        "dated" => {
            let until = chrono::Utc::now() + BRIEF + Duration::from_secs(1);
            let until = until.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
            ([(header::EXPIRES, until)], user).into_response()
        }
        "lasting" => user.into_response(),
        // A whole identity, an administrator's at that, in an answer that is
        // never finished.
        "stalled" => {
            let said = Bytes::from_static(br#"{"X-Hasura-Role": "admin"}"#);
            let begun = futures::stream::iter([Ok::<_, std::io::Error>(said)]);
            Body::from_stream(begun.chain(futures::stream::pending())).into_response()
        }
        _ => std::future::pending().await,
    }
}

/// An application that asks the hook, and `table` with a row of user 2's and
/// one of user 3's.
async fn hooked(table: &str) -> (Router, sqlx::PgPool, Asked) {
    let (address, asked) = hook().await;
    let mut config = AppConfig::default();
    config.db_uri = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    config.db_schemas = vec!["public".to_string()];
    // Served as the anonymous role, a caller would read everything.
    config.db_anon_role = Some("postgres".to_string());
    config.db_pool_size = 4;
    config.jwt_secret = Some(JWT_SECRET.to_string());
    config.hasura_admin_secret = Some(ADMIN.to_string());
    config.hasura_unauthorized_role = Some("stranger".to_string());
    config.hasura_auth_hook = Some(address);

    let _held = ENVIRONMENT.lock().await;
    let pool = sqlx::PgPool::connect(&config.db_uri).await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TABLE IF EXISTS public.{table};
         CREATE TABLE public.{table} (id int PRIMARY KEY, user_id int);
         INSERT INTO public.{table} VALUES (1, 2), (2, 3);"
    )))
    .execute(&pool)
    .await
    .unwrap();

    let own = json!({"user_id": {"_eq": "X-Hasura-User-Id"}});
    let document = json!({"tables": {format!("public.{table}"): {"permissions": {
        "user": {
            "select": {"columns": "*", "filter": own},
            "insert": {"columns": "*", "check": own},
        },
        "stranger": {"select": {"columns": "*", "filter": {}}},
    }}}});
    std::env::set_var("PGRST_GRAPHQL_METADATA", document.to_string());
    let app = build(config, Host::SERVER).await.expect("build").router;
    std::env::remove_var("PGRST_GRAPHQL_METADATA");
    (app, pool, asked)
}

async fn post(app: &Router, headers: &[(&str, &str)], query: &str) -> Value {
    let mut request = Request::post("/v1/graphql").header("content-type", "application/json");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let body = Body::from(json!({"query": query}).to_string());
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

async fn drop_table(pool: &sqlx::PgPool, table: &str) {
    let _held = ENVIRONMENT.lock().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP TABLE public.{table}")))
        .execute(pool)
        .await
        .unwrap();
}

/// The hook is given ten seconds, which is a constant, so everything that
/// waits for them waits together.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_hook_that_times_out_refuses_the_request() {
    let table = "auth_hook_waits_silent";
    let (app, pool, asked) = hooked(table).await;
    let address = listen(&app).await;
    let query = format!("{{ {table} {{ id }} }}");

    // A token this server could verify, which a server that fell back to one
    // would serve as user 3.
    let token = encode(
        &Header::default(),
        &json!({"role": "postgres", "exp": 4_000_000_000_u64,
                "https://hasura.io/jwt/claims": {
                    "x-hasura-default-role": "user",
                    "x-hasura-allowed-roles": ["user"],
                    "x-hasura-user-id": "3"}}),
        &EncodingKey::from_secret(JWT_SECRET.as_bytes()),
    )
    .unwrap();
    let bearer = format!("Bearer {token}");

    let refused_over_http = |headers: Vec<(&'static str, String)>| {
        let (app, query) = (app.clone(), query.clone());
        async move {
            let headers: Vec<(&str, &str)> = headers
                .iter()
                .map(|(name, value)| (*name, value.as_str()))
                .collect();
            let started = Instant::now();
            let answer = post(&app, &headers, &query).await;
            assert_eq!(
                answer,
                json!({"errors": [{"message": "Invalid response from authorization hook",
                                   "extensions": {"path": "$", "code": "unexpected"}}]}),
                "{headers:?}"
            );
            // Refused for want of an answer, and not for something else.
            let waited = started.elapsed();
            assert!(waited >= Duration::from_secs(9), "{headers:?}: {waited:?}");
        }
    };
    let refused_over_a_socket = |who: &'static str| {
        let query = query.clone();
        async move {
            let started = Instant::now();
            let mut socket = Socket::open(address, json!({"x-who": who})).await;
            // A client that does not wait to be acknowledged.
            socket.subscribe("1", json!({"query": query})).await;
            let first = socket.next().await;
            assert!(
                matches!(first, Frame::Closed(Some(_))),
                "{who}: served or left open: {first:?}"
            );
            let waited = started.elapsed();
            assert!(waited >= Duration::from_secs(9), "{who}: {waited:?}");
        }
    };
    // The secret is not the hook's to settle, and is what an operator has
    // left when the hook is down.
    let served_to_the_secret = async {
        let started = Instant::now();
        let secret = [("x-hasura-admin-secret", ADMIN), ("x-who", "silent")];
        let answer = post(&app, &secret, &query).await;
        assert_eq!(
            answer,
            json!({"data": {table: [{"id": 1}, {"id": 2}]}}),
            "{answer}"
        );
        assert!(started.elapsed() < Duration::from_secs(9));
    };
    tokio::join!(
        refused_over_http(vec![("x-who", "silent".into())]),
        refused_over_http(vec![("x-who", "silent".into()), ("authorization", bearer)]),
        refused_over_http(vec![("x-who", "stalled".into())]),
        refused_over_a_socket("silent"),
        refused_over_a_socket("stalled"),
        served_to_the_secret,
    );
    // Each asked once: a hook that is slow is not asked again.
    assert_eq!(asked.lock().unwrap().len(), 5);
    drop_table(&pool, table).await;
}

/// Over a WebSocket the hook is asked once, and its `Cache-Control: max-age`
/// says how long the connection may go on as who it said.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_connection_ends_when_the_hooks_answer_stops_holding() {
    let table = "auth_hook_waits_brief";
    let (app, pool, asked) = hooked(table).await;
    let address = listen(&app).await;
    let query = json!({"query": format!("{{ {table} {{ id }} }}")});
    let own = json!({"data": {table: [{"id": 1}]}});

    // Neither of these says how long it holds: `max-age=0` is not to be kept
    // for another request, which it is not.
    let mut lasting = Socket::ready(address, json!({"x-who": "lasting"})).await;
    let mut zero = Socket::ready(address, json!({"x-who": "zero"})).await;

    let started = Instant::now();
    let mut brief = Socket::ready(address, json!({"x-who": "brief"})).await;
    let mut dated = Socket::ready(address, json!({"x-who": "dated"})).await;
    assert_eq!(dated.run("before", query.clone()).await, own);
    assert_eq!(brief.run("before", query.clone()).await, own);
    let live = json!({"query": format!("subscription {{ {table} {{ id }} }}")});
    brief.subscribe("live", live).await;
    assert_eq!(
        brief.message().await,
        json!({"type": "next", "id": "live", "payload": own})
    );

    // The open subscription is told, and completes.
    let last = brief.message().await;
    let held = started.elapsed();
    assert!(held >= BRIEF, "ended after {held:?}");
    assert_eq!(
        (&last["type"], &last["id"]),
        (&json!("next"), &json!("live"))
    );
    assert!(last["payload"]["data"].is_null(), "{last}");
    assert!(
        last["payload"]["errors"][0]["message"].is_string(),
        "{last}"
    );
    assert_eq!(
        brief.message().await,
        json!({"type": "complete", "id": "live"})
    );

    // A new operation is refused, if the connection is still there to refuse
    // it on, and then the connection is closed.
    let write =
        format!("mutation {{ insert_{table}_one(object: {{id: 3, user_id: 2}}) {{ id }} }}");
    brief.subscribe("after", json!({"query": write})).await;
    let code = loop {
        match brief.next().await {
            Frame::Message(message) => {
                assert!(message["payload"]["data"].is_null(), "{message}");
            }
            Frame::Closed(code) => break code,
        }
    };
    assert_eq!(code, Some(4401));
    let rows: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM public.{table}"
    )))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rows, 2, "a write was made after the identity ended");

    // An answer that held until a date, with no `max-age`, ends the same way
    // a second later: a connection with nothing open is closed all the same.
    let code = loop {
        match dated.next().await {
            Frame::Message(message) => panic!("nothing was asked: {message}"),
            Frame::Closed(code) => break code,
        }
    };
    assert_eq!(code, Some(4401));
    assert!(started.elapsed() >= BRIEF, "ended early");

    // The others go on.
    assert_eq!(lasting.run("after", query.clone()).await, own);
    assert_eq!(zero.run("after", query.clone()).await, own);

    // Coming back is asking the hook again, and only that is.
    let mut again = Socket::ready(address, json!({"x-who": "brief"})).await;
    assert_eq!(again.run("again", query).await, own);
    assert_eq!(
        *asked.lock().unwrap(),
        ["lasting", "zero", "brief", "dated", "brief"]
    );
    drop_table(&pool, table).await;
}

/// Over HTTP nothing is kept, however long the answer says it holds.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn the_hook_is_asked_at_every_http_request_whatever_its_max_age() {
    let table = "auth_hook_waits_http";
    let (app, pool, asked) = hooked(table).await;
    for _ in 0..3 {
        let answer = post(
            &app,
            &[("x-who", "brief")],
            &format!("{{ {table} {{ id }} }}"),
        )
        .await;
        assert_eq!(answer, json!({"data": {table: [{"id": 1}]}}));
    }
    assert_eq!(*asked.lock().unwrap(), ["brief"; 3]);
    drop_table(&pool, table).await;
}
