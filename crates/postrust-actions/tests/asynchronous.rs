//! Asynchronous actions, end to end: the generated SQL applied to a database,
//! the plugin built into an application, and a handler in this process.
//!
//! Needs `DATABASE_URL` naming a superuser. The server connects as a role of
//! its own, `actions_server`, with what [`sql::grant_sql`] gives it, and
//! answers as `actions_caller`, which has nothing on the log: a superuser
//! would hide a missing privilege.
//!
//! ```text
//! cargo test --package postrust-actions --test asynchronous -- --include-ignored
//! ```

mod stub;

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use postrust_actions::{
    sql, Action, Actions, ObjectType, RequestTransform, ResponseTransform, TableRelationship,
};
use postrust_core::AppConfig;
use postrust_server::{Builder, Host};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use sqlx::{AssertSqlSafe, PgPool};
use std::collections::BTreeSet;
use std::sync::Once;
use std::time::{Duration, Instant};
use tower::ServiceExt;

const SECRET: &str = "the admin secret";
const PERMISSIONS: &str = r#"{"tables": {"public.actions_later_notes": {"permissions": {
    "reader": {"select": {"columns": "*", "filter": {}}},
    "other": {"select": {"columns": "*", "filter": {}}}}}}}"#;

fn database_url() -> String {
    std::env::var("DATABASE_URL").expect("DATABASE_URL")
}

/// The database, for one test at a time.
struct Database {
    pool: PgPool,
    _used: tokio::sync::MutexGuard<'static, ()>,
}

impl Database {
    async fn make() -> Self {
        static USED: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let used = USED.lock().await;
        let pool = PgPool::connect(&database_url()).await.unwrap();
        let database = Database { pool, _used: used };
        database
            .run(
                "DO $$ BEGIN
                     IF to_regrole('actions_server') IS NULL THEN
                         CREATE ROLE actions_caller NOLOGIN;
                         CREATE ROLE actions_server LOGIN NOINHERIT PASSWORD 'server';
                         GRANT actions_caller TO actions_server;
                     END IF;
                 END $$;
                 DROP TABLE IF EXISTS postrust.action_log;
                 DROP TABLE IF EXISTS public.actions_later_notes;
                 CREATE TABLE public.actions_later_notes
                     (id int PRIMARY KEY, made_by text DEFAULT current_user);
                 GRANT ALL ON public.actions_later_notes TO actions_caller;",
            )
            .await;
        // Twice, since it says it can be.
        database.run(&sql::install_sql()).await;
        database.run(&sql::install_sql()).await;
        database
            .run(&sql::grant_sql("actions_server").unwrap())
            .await;
        database
    }

    async fn run(&self, sql: &str) {
        sqlx::raw_sql(AssertSqlSafe(sql.to_string()))
            .execute(&self.pool)
            .await
            .unwrap();
    }

    /// The answer of a query that has one.
    async fn get(&self, sql: &str) -> Value {
        sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT coalesce(to_jsonb(({sql})), 'null')"
        )))
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn drop(self) {
        self.run(
            "DROP TABLE IF EXISTS postrust.action_log;
             DROP TABLE public.actions_later_notes;
             DROP OWNED BY actions_server, actions_caller;
             DROP ROLE actions_server, actions_caller;",
        )
        .await;
    }
}

async fn try_build(actions: Actions, host: Host) -> anyhow::Result<Router> {
    static DOCUMENT: Once = Once::new();
    DOCUMENT.call_once(|| std::env::set_var("PGRST_GRAPHQL_METADATA", PERMISSIONS));
    let mut url = reqwest::Url::parse(&database_url())?;
    url.set_username("actions_server").unwrap();
    url.set_password(Some("server")).unwrap();
    let mut config = AppConfig::default();
    config.db_uri = url.to_string();
    config.db_pool_size = 5;
    config.db_anon_role = Some("actions_caller".to_string());
    config.hasura_admin_secret = Some(SECRET.to_string());
    let app = Builder::new(config, host).plugin(actions).build().await?;
    Ok(app.router)
}

async fn build(actions: Actions) -> Router {
    try_build(actions, Host::SERVER).await.unwrap()
}

/// Ask as `role` and `user`, which the admin secret lets a test choose.
async fn ask(app: &Router, role: &str, user: &str, query: &str) -> Value {
    let request = Request::post("/v1/graphql")
        .header("content-type", "application/json")
        .header("x-hasura-admin-secret", SECRET)
        .header("x-hasura-role", role)
        .header("x-hasura-user-id", user)
        .header("authorization", "Bearer theirs")
        .header("x-action-secret", "theirs")
        .header("user-agent", "a test")
        .body(Body::from(json!({ "query": query }).to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

async fn start(app: &Router, call: &str) -> String {
    let answer = ask(app, "reader", "1", &format!("mutation {{ later{call} }}")).await;
    let id = answer["data"]["later"].as_str();
    id.unwrap_or_else(|| panic!("{answer}")).to_string()
}

fn result(id: &str) -> String {
    format!("{{ later(id: \"{id}\") {{ id created_at errors output {{ id }} }} }}")
}

/// The result once there is one.
async fn settled(app: &Router, id: &str) -> Value {
    let since = Instant::now();
    loop {
        let answer = ask(app, "reader", "1", &result(id)).await;
        let found = &answer["data"]["later"];
        assert!(found.is_object(), "{answer}");
        if !found["output"].is_null() || !found["errors"].is_null() {
            return found.clone();
        }
        // Long, for a call queued behind two hundred on a busy machine.
        assert!(since.elapsed() < Duration::from_secs(60), "{answer}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn later(url: &str) -> Action {
    Action::asynchronous("later", url)
        .argument("n", "Int")
        .argument("text", "String")
        .returns("Made!")
        .roles(["reader", "other"])
}

fn plugin(action: Action) -> Actions {
    let made = ObjectType::new("Made").field("id", "ID!");
    Actions::new([action], [made.into()]).unwrap()
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_call_is_answered_with_an_id_and_its_result_read_by_who_made_it() {
    let database = Database::make().await;
    let handler = stub::always(200, json!({"id": "7", "secret": 1})).await;
    let action = later(&handler.url)
        .forward_client_headers()
        .header("X-Action-Secret", "ours");
    let app = build(plugin(action)).await;

    let id = start(&app, "(n: 1, text: \"a\\u0000b\")").await;
    let found = settled(&app, &id).await;
    assert_eq!(found["id"], json!(id));
    assert_eq!(found["output"], json!({"id": "7"}));
    assert_eq!(found["errors"], json!(null));
    let created_at = found["created_at"].as_str().unwrap();
    assert!(created_at.ends_with('Z'), "{created_at}");

    let received = handler.only();
    assert_eq!(
        received.body,
        json!({
            "action": {"name": "later"},
            "input": {"n": 1, "text": "a\u{0}b"},
            "session_variables": {"x-hasura-role": "reader", "x-hasura-user-id": "1"},
            "request_query": null,
        })
    );
    assert_eq!(received.headers["authorization"], "Bearer theirs");
    assert_eq!(received.headers["x-action-secret"], "ours");
    assert_eq!(received.headers["x-forwarded-user-agent"], "a test");
    assert!(!format!("{:?}", received.headers).contains(SECRET));

    let headers = "SELECT request_headers FROM postrust.action_log";
    assert_eq!(database.get(headers).await, json!(null), "they are kept");

    // An administrator reads any; to everybody else it was never there.
    let answer = ask(&app, "admin", "9", &result(&id)).await;
    assert_eq!(answer["data"]["later"]["output"], json!({"id": "7"}));
    let nobodys = "4b2f6a55-0b1f-4d8a-9a3e-0d3b7c1f8e11";
    let absent = ask(&app, "reader", "1", &result(nobodys)).await;
    assert_eq!(absent, json!({"data": {"later": null}}));
    for (role, user) in [("reader", "2"), ("other", "1")] {
        assert_eq!(ask(&app, role, user, &result(&id)).await, absent);
    }
    // Nor does one action's field answer for another's call.
    database
        .run("UPDATE postrust.action_log SET action_name = 'another'")
        .await;
    assert_eq!(ask(&app, "admin", "9", &result(&id)).await, absent);
    database.drop().await;
}

/// With rows that are born `completed`, which no worker takes, to see one as it
/// was stored.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn only_what_will_be_sent_is_stored() {
    let database = Database::make().await;
    database
        .run("ALTER TABLE postrust.action_log ALTER status SET DEFAULT 'completed'")
        .await;
    let action = later("http://localhost").header("x-action-secret", "ours");
    for (action, expected) in [
        (action.clone(), json!(null)),
        (
            action.forward_client_headers(),
            json!([
                ["x-forwarded-user-agent", "a test"],
                ["authorization", "Bearer theirs"]
            ]),
        ),
    ] {
        database.run("TRUNCATE postrust.action_log").await;
        let app = build(plugin(action)).await;
        let id = start(&app, "(n: 1)").await;
        let sorted = |mut headers: Value| {
            if let Some(headers) = headers.as_array_mut() {
                headers.sort_by_key(Value::to_string);
            }
            headers
        };
        let stored = database
            .get("SELECT request_headers FROM postrust.action_log")
            .await;
        assert_eq!(sorted(stored), sorted(expected));
        // Neither the admin secret nor the configured header.
        let row = database
            .get("SELECT to_jsonb(l) FROM postrust.action_log l")
            .await
            .to_string();
        assert!(!row.contains(SECRET) && !row.contains("ours"), "{row}");
        assert!(row.contains(&id));
    }
    database.drop().await;
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_refusal_and_a_wrong_answer_are_the_errors() {
    let database = Database::make().await;
    let handler = stub::start(|received| match received.body["input"]["n"].as_i64() {
        Some(1) => (
            400,
            vec![],
            json!({"message": "no more", "extensions": {"code": "out-of-stock", "left": 0}})
                .to_string(),
        ),
        Some(2) => (200, vec![], json!({"id": null}).to_string()),
        _ => (500, vec![], "secret".to_string()),
    })
    .await;
    let app = build(plugin(later(&handler.url))).await;
    for (n, expected) in [
        (
            1,
            json!({"error": "no more", "path": "$", "code": "out-of-stock",
                   "extensions": {"code": "out-of-stock", "left": 0}}),
        ),
        (
            2,
            json!({"error": "action \"later\" was answered against its output type: \
                             \"id\" is null, against its type",
                   "path": "$", "code": "unexpected"}),
        ),
        (
            3,
            json!({"error": "action \"later\": its handler's answer cannot be used",
                   "path": "$", "code": "unexpected"}),
        ),
    ] {
        let id = start(&app, &format!("(n: {n})")).await;
        let found = settled(&app, &id).await;
        assert_eq!(found["errors"], expected);
        assert_eq!(found["output"], json!(null));
    }
    // None was tried again.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(handler.received().len(), 3);
    database.drop().await;
}

/// The row is in the transaction of the table writes beside it, on either side
/// of it, and those still run as the caller's role.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_mutation_that_is_rolled_back_queues_nothing() {
    let database = Database::make().await;
    let handler = stub::always(200, json!({"id": "7"})).await;
    let app = build(plugin(later(&handler.url))).await;
    let insert = |alias: &str, id: i32| {
        format!("{alias}: insert_actions_later_notes(objects: [{{id: {id}}}]) {{ affected_rows }}")
    };
    let rows = "SELECT count(*) FROM postrust.action_log";
    let notes = "SELECT coalesce(json_agg(made_by ORDER BY id), '[]') FROM actions_later_notes";

    let (one, two) = (insert("one", 1), insert("two", 1));
    for query in [
        format!("mutation {{ later(n: 1) {one} {two} }}"),
        format!("mutation {{ {one} later(n: 1) {two} }}"),
    ] {
        let answer = ask(&app, "admin", "1", &query).await;
        assert!(answer["errors"].is_array(), "{answer}");
        assert_eq!(database.get(rows).await, json!(0));
        assert_eq!(database.get(notes).await, json!([]));
    }

    let two = insert("two", 2);
    let query = format!("mutation {{ {one} later(n: 1) {two} }}");
    let answer = ask(&app, "admin", "1", &query).await;
    assert!(answer["data"]["later"].is_string(), "{answer}");
    assert_eq!(database.get(rows).await, json!(1));
    assert_eq!(
        database.get(notes).await,
        json!(["actions_caller", "actions_caller"])
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(handler.received().len(), 1);

    // One that cannot be queued takes the write before it with it.
    database
        .run("REVOKE INSERT ON postrust.action_log FROM actions_server")
        .await;
    let query = format!("mutation {{ {} later(n: 1) }}", insert("three", 3));
    let answer = ask(&app, "admin", "1", &query).await;
    assert_eq!(
        answer["errors"][0]["message"],
        "action \"later\" could not be queued"
    );
    assert_eq!(database.get(notes).await.as_array().unwrap().len(), 2);
    database.drop().await;
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn two_servers_make_each_call_once() {
    let database = Database::make().await;
    let handler = stub::always(200, json!({"id": "7"})).await;
    let one = build(plugin(later(&handler.url))).await;
    let _two = build(plugin(later(&handler.url))).await;
    // At once, and more than one server takes at a time.
    database
        .run(
            "INSERT INTO postrust.action_log (id, action_name, input_payload, session_variables)
             SELECT gen_random_uuid(), 'later', json_build_object('n', n), '{}'
             FROM generate_series(1, 200) AS n",
        )
        .await;
    let id = start(&one, "(n: 201)").await;
    settled(&one, &id).await;
    let since = Instant::now();
    let left = "SELECT count(*) FROM postrust.action_log WHERE status <> 'completed'";
    while database.get(left).await != json!(0) {
        assert!(since.elapsed() < Duration::from_secs(30));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let received = handler.received();
    let distinct: BTreeSet<i64> = received
        .iter()
        .map(|received| received.body["input"]["n"].as_i64().unwrap())
        .collect();
    assert_eq!((received.len(), distinct.len()), (201, 201));
    database.drop().await;
}

/// A call whose server died is an error, and is not made again.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn an_abandoned_call_is_given_up_on_and_old_results_deleted() {
    let database = Database::make().await;
    let row = |id: &str, status: &str, locked: &str, settled: &str| {
        format!(
            "INSERT INTO postrust.action_log
                 (id, action_name, input_payload, request_headers, session_variables, status,
                  locked_until, settled_at)
             VALUES ('{id}', 'later', '{{}}', '[]',
                     '{{\"x-hasura-role\": \"reader\", \"x-hasura-user-id\": \"1\"}}', '{status}',
                     {locked}, {settled});"
        )
    };
    let dead = "00000000-0000-4000-8000-000000000001";
    let alive = "00000000-0000-4000-8000-000000000002";
    let old = "00000000-0000-4000-8000-000000000003";
    let recent = "00000000-0000-4000-8000-000000000004";
    let hour = "interval '1 hour'";
    let rows = [
        row(dead, "processing", "now() - interval '1 second'", "NULL"),
        row(alive, "processing", &format!("now() + {hour}"), "NULL"),
        row(old, "error", "NULL", &format!("now() - {hour}")),
        row(recent, "error", "NULL", "now()"),
    ];
    database.run(&rows.concat()).await;
    database
        .run(&sql::grant_retention_sql("actions_server").unwrap())
        .await;
    let handler = stub::always(200, json!({"id": "7"})).await;
    let actions = plugin(later(&handler.url)).keep_results_for(Duration::from_secs(60));
    let app = build(actions).await;

    let found = settled(&app, dead).await;
    let error = found["errors"]["error"].as_str().unwrap();
    assert!(error.contains("is not known"), "{error}");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(handler.received().is_empty());
    let left = "SELECT json_object_agg(id, status ORDER BY id) FROM postrust.action_log";
    assert_eq!(
        database.get(left).await,
        json!({dead: "error", alive: "processing", recent: "error"})
    );
    database.drop().await;
}

/// The timeout is the handler's, and one that is slow does not hold up the
/// client.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_slow_handler_is_not_waited_for_by_the_client() {
    let database = Database::make().await;
    let handler = stub::always(200, json!({"id": "7"})).await;
    let action = later(&format!("{}/slow", handler.url)).timeout(Duration::from_secs(2));
    let app = build(plugin(action)).await;
    let since = Instant::now();
    let id = start(&app, "").await;
    assert!(since.elapsed() < Duration::from_secs(2));
    let answer = ask(&app, "reader", "1", &result(&id)).await;
    let found = &answer["data"]["later"];
    assert_eq!(found["id"], json!(id), "{answer}");
    assert_eq!(
        (&found["output"], &found["errors"]),
        (&json!(null), &json!(null))
    );
    let found = settled(&app, &id).await;
    assert_eq!(
        found["errors"]["error"],
        "action \"later\": its handler did not answer in time"
    );
    database.drop().await;
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_server_that_could_not_make_the_calls_does_not_start() {
    let database = Database::make().await;
    let actions = || plugin(later("http://localhost"));
    let refused = |built: anyhow::Result<Router>| format!("{:#}", built.err().unwrap());

    let error = refused(try_build(actions(), Host::LAMBDA).await);
    assert!(error.contains("background"), "{error}");
    let keeps = actions().keep_results_for(Duration::MAX);
    let error = refused(try_build(keeps, Host::SERVER).await);
    assert!(error.contains("grant_retention_sql"), "{error}");
    assert!(
        error.contains("DELETE") && !error.contains("INSERT"),
        "{error}"
    );
    database
        .run("REVOKE USAGE ON SCHEMA postrust FROM actions_server")
        .await;
    let error = refused(try_build(actions(), Host::SERVER).await);
    assert!(error.contains("grant_sql(\"actions_server\")"), "{error}");
    database.run("DROP TABLE postrust.action_log").await;
    let error = refused(try_build(actions(), Host::SERVER).await);
    assert!(error.contains("install_sql()"), "{error}");
    // Synchronous actions need none of it.
    let action = Action::mutation("now", "http://localhost").returns("Int");
    let actions = Actions::new([action], []).unwrap();
    let _ = try_build(actions, Host::LAMBDA).await.unwrap();
    database.drop().await;
}

/// One WebSocket speaking `graphql-transport-ws`, by hand: the handshake and
/// a few frames, rather than a client library nothing else here needs.
struct Socket(tokio::net::TcpStream);

impl Socket {
    async fn open(address: std::net::SocketAddr, user: &str) -> Self {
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
        let head = String::from_utf8_lossy(&head);
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        let mut socket = Socket(stream);
        socket
            .send(json!({"type": "connection_init", "payload": {"headers": {
                "x-hasura-admin-secret": SECRET, "x-hasura-role": "reader",
                "x-hasura-user-id": user}}}))
            .await;
        let answered = socket.next().await;
        assert_eq!(answered["type"], "connection_ack", "{answered}");
        socket
    }

    /// A client's frames are masked; a zero mask leaves the payload as it is.
    async fn send(&mut self, message: Value) {
        use tokio::io::AsyncWriteExt;
        let payload = message.to_string();
        let mut frame = vec![0x81];
        match payload.len() {
            n if n < 126 => frame.push(0x80 | n as u8),
            n => {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&(n as u16).to_be_bytes());
            }
        }
        frame.extend_from_slice(&[0; 4]);
        frame.extend_from_slice(payload.as_bytes());
        self.0.write_all(&frame).await.unwrap();
    }

    /// The next text frame. A server's frames are not masked.
    async fn next(&mut self) -> Value {
        use tokio::io::AsyncReadExt;
        let read = async {
            loop {
                let opcode = self.0.read_u8().await.unwrap() & 0x0f;
                let length = match self.0.read_u8().await.unwrap() & 0x7f {
                    126 => u64::from(self.0.read_u16().await.unwrap()),
                    127 => self.0.read_u64().await.unwrap(),
                    n => u64::from(n),
                };
                let mut body = vec![0; length as usize];
                self.0.read_exact(&mut body).await.unwrap();
                if opcode == 0x1 {
                    return serde_json::from_slice(&body).unwrap();
                }
                assert_ne!(opcode, 0x8, "closed: {}", String::from_utf8_lossy(&body));
            }
        };
        tokio::time::timeout(Duration::from_secs(20), read)
            .await
            .expect("a frame in time")
    }
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_subscription_follows_a_call_to_its_result_for_who_made_it() {
    let database = Database::make().await;
    let handler = stub::always(200, json!({"id": "7"})).await;
    let app = build(plugin(later(&handler.url))).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let served = app.clone();
    tokio::spawn(async move { axum::serve(listener, served).await });

    let id = start(&app, "(n: 1)").await;
    let query = format!("subscription {{ later(id: \"{id}\") {{ id errors output {{ id }} }} }}");
    let subscribe = json!({"id": "1", "type": "subscribe", "payload": {"query": query}});

    // Whoever made the call is told what became of it, whether or not it was
    // settled when they began to watch.
    let mut theirs = Socket::open(address, "1").await;
    theirs.send(subscribe.clone()).await;
    let mut told = 0;
    loop {
        let answered = theirs.next().await;
        assert_eq!(answered["type"], "next", "{answered}");
        let found = &answered["payload"]["data"]["later"];
        assert_eq!(found["id"], json!(id), "{answered}");
        told += 1;
        if !found["output"].is_null() {
            assert_eq!(found["output"], json!({"id": "7"}));
            break;
        }
        assert!(found["errors"].is_null(), "{answered}");
    }
    assert!(told <= 2, "told the same thing {told} times");

    // To anybody else it was never there: the stream ends, saying nothing.
    let mut another = Socket::open(address, "2").await;
    another.send(subscribe).await;
    let answered = another.next().await;
    assert_eq!(answered, json!({"id": "1", "type": "complete"}));

    database.drop().await;
}

/// The result of a call made earlier is joined to a table as an answer made
/// at once is.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_stored_result_is_joined_to_the_rows_of_a_table() {
    let database = Database::make().await;
    database
        .run("INSERT INTO public.actions_later_notes (id) VALUES (7), (8)")
        .await;
    let handler = stub::always(200, json!({"id": "7", "note_id": 7})).await;
    let made = ObjectType::new("Made")
        .field("id", "ID!")
        .field("note_id", "Int")
        .relationship(
            TableRelationship::object("note", "public", "actions_later_notes").on("note_id", "id"),
        );
    let app = build(Actions::new([later(&handler.url)], [made.into()]).unwrap()).await;

    let id = start(&app, "(n: 1)").await;
    settled(&app, &id).await;
    let query = format!("{{ later(id: \"{id}\") {{ output {{ note {{ id }} }} }} }}");
    let answer = ask(&app, "reader", "1", &query).await;
    assert_eq!(
        answer,
        json!({"data": {"later": {"output": {"note": {"id": 7}}}}})
    );
    database.drop().await;
}

/// Both apply to a call made in the background, and a header that the
/// transform does not send is not stored either.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_call_in_the_background_is_transformed() {
    let database = Database::make().await;
    let handler = stub::always(200, json!({"found": {"id": 7}})).await;
    let action = |name: &str, template: &str| {
        Action::asynchronous(name, &handler.url)
            .argument("id", "Int!")
            .returns("Int")
            .roles(["reader"])
            .forward_client_headers()
            .request_transform(
                RequestTransform::new()
                    .method("PUT")
                    .url("{{$base_url}}/things/{{$body.input.id}}")
                    .body("[{{getSessionVariable(\"x-hasura-user-id\")}}]")
                    .header("x-action-secret", "ours")
                    .remove_header("authorization"),
            )
            .response_transform(ResponseTransform::new().body(template))
    };
    let actions = [
        action("fine", "$body.found.id"),
        action("wrong", "$body.lost.id"),
    ];
    let app = build(Actions::new(actions, []).unwrap()).await;
    for (name, output, error) in [
        ("fine", json!(7), json!(null)),
        (
            "wrong",
            json!(null),
            json!("action \"wrong\": its response transform failed"),
        ),
    ] {
        let started = ask(
            &app,
            "reader",
            "1",
            &format!("mutation {{ {name}(id: 5) }}"),
        )
        .await;
        let id = started["data"][name].as_str().unwrap();
        let stored = database
            .get("SELECT coalesce(string_agg(l::text, ' '), '') FROM postrust.action_log l")
            .await;
        assert!(!stored.to_string().contains("theirs"), "{stored}");
        let query = format!("{{ {name}(id: \"{id}\") {{ output errors }} }}");
        let deadline = Instant::now() + Duration::from_secs(20);
        let settled = loop {
            let answer = ask(&app, "reader", "1", &query).await["data"][name].take();
            if !answer["output"].is_null() || !answer["errors"].is_null() {
                break answer;
            }
            assert!(Instant::now() < deadline, "{answer}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert_eq!(settled["output"], output, "{settled}");
        assert_eq!(settled["errors"]["error"], error, "{settled}");
        let received = handler.only();
        assert_eq!(received.method, "PUT");
        assert_eq!(received.path, "/things/5");
        assert_eq!(received.body, json!(["1"]));
        assert_eq!(received.headers["x-action-secret"], "ours");
        assert!(!received.headers.contains_key("authorization"));
    }
    database.drop().await;
}
