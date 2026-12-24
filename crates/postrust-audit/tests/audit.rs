//! The audit log, end to end: the generated SQL applied to a database, and the
//! plugin built into an application that answers requests.
//!
//! Needs `DATABASE_URL` naming a superuser. The server connects as a role of
//! its own, `audit_server`, with what [`sql::grant_sql`] gives it: a superuser
//! would hide a missing right.
//!
//! ```text
//! cargo test --package postrust-audit -- --include-ignored
//! ```

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use jsonwebtoken::{encode, EncodingKey, Header};
use postrust_audit::{sql, AuditLog};
use postrust_core::AppConfig;
use postrust_server::{Builder, Host};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use sqlx::{AssertSqlSafe, PgPool};
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tower::ServiceExt;

const ADMIN_SECRET: &str = "ADMIN-SECRET-never-to-be-stored";
const JWT_SECRET: &str = "a secret of at least thirty-two characters";

fn database_url() -> String {
    std::env::var("DATABASE_URL").expect("DATABASE_URL")
}

/// The database, for one test at a time: there is one log in it.
struct Database {
    pool: PgPool,
    _used: tokio::sync::MutexGuard<'static, ()>,
}

impl Database {
    /// With nothing of the audit log in it.
    async fn bare() -> Self {
        static USED: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let used = USED.lock().await;
        let pool = PgPool::connect(&database_url()).await.unwrap();
        let database = Database { pool, _used: used };
        database
            .run(
                "DO $$ BEGIN
                     IF to_regrole('audit_server') IS NULL THEN
                         CREATE ROLE audit_anon NOLOGIN;
                         CREATE ROLE audit_user NOLOGIN;
                         CREATE ROLE audit_server LOGIN NOINHERIT PASSWORD 'server';
                         GRANT audit_anon, audit_user TO audit_server;
                     END IF;
                 END $$;
                 DROP TABLE IF EXISTS postrust.audit_log;
                 DROP TABLE IF EXISTS public.audit_notes;
                 CREATE TABLE public.audit_notes (id int PRIMARY KEY, body text);
                 GRANT ALL ON public.audit_notes TO audit_user;
                 GRANT SELECT ON public.audit_notes TO audit_anon;",
            )
            .await;
        database
    }

    async fn new() -> Self {
        let database = Self::bare().await;
        // Twice, since it says it can be.
        database.run(&sql::install_sql()).await;
        database.run(&sql::install_sql()).await;
        database.run(&sql::grant_sql("audit_server").unwrap()).await;
        database
    }

    async fn run(&self, sql: &str) {
        sqlx::raw_sql(AssertSqlSafe(sql.to_string()))
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn count(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM postrust.audit_log")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// The rows, oldest first, once there are `expected` of them -- and still
    /// that many a little later, so that one too many is noticed.
    async fn rows(&self, expected: i64) -> Vec<Value> {
        let started = Instant::now();
        while self.count().await < expected && started.elapsed() < Duration::from_secs(40) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        let rows: Vec<Value> =
            sqlx::query_scalar("SELECT to_jsonb(l) FROM postrust.audit_log l ORDER BY at")
                .fetch_all(&self.pool)
                .await
                .unwrap();
        assert_eq!(rows.len() as i64, expected, "{rows:#?}");
        rows
    }

    async fn drop(self) {
        self.run(
            "DROP TABLE IF EXISTS postrust.audit_log;
             DROP TABLE public.audit_notes;
             DROP OWNED BY audit_server, audit_anon, audit_user;
             DROP ROLE audit_server, audit_anon, audit_user;",
        )
        .await;
    }
}

fn config() -> AppConfig {
    let mut url = url::Url::parse(&database_url()).unwrap();
    url.set_username("audit_server").unwrap();
    url.set_password(Some("server")).unwrap();
    let mut config = AppConfig::default();
    config.db_uri = url.to_string();
    config.db_pool_size = 5;
    config.db_schemas = vec!["public".to_string()];
    config.db_anon_role = Some("audit_anon".to_string());
    config.jwt_secret = Some(JWT_SECRET.to_string());
    config.hasura_admin_secret = Some(ADMIN_SECRET.to_string());
    config.hasura_unauthorized_role = Some("stranger".to_string());
    config
}

async fn build(audit: AuditLog) -> Router {
    let builder = Builder::new(config(), Host::SERVER).plugin(audit);
    builder.build().await.unwrap().router
}

async fn refusal(config: AppConfig, audit: AuditLog, host: Host) -> String {
    match Builder::new(config, host).plugin(audit).build().await {
        Ok(_) => panic!("built, and should have been refused"),
        Err(e) => e.to_string(),
    }
}

fn token() -> String {
    let claims = json!({
        "role": "audit_user", "sub": "subject-7", "email": "somebody@example.com",
        "exp": 4_000_000_000_u64,
        "https://hasura.io/jwt/claims": {
            "x-hasura-default-role": "member",
            "x-hasura-allowed-roles": ["member"],
            "x-hasura-user-id": "user-7",
        },
    });
    let key = EncodingKey::from_secret(JWT_SECRET.as_bytes());
    encode(&Header::default(), &claims, &key).unwrap()
}

async fn send(
    app: &Router,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Value,
) -> (u16, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let body = match body {
        Value::Null => Body::empty(),
        body => Body::from(body.to_string()),
    };
    let request = request.body(body).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let answer = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, answer)
}

/// The named columns of a row.
fn pick(row: &Value, columns: &[&str]) -> Value {
    columns.iter().map(|column| row[*column].clone()).collect()
}

const WHO: [&str; 5] = [
    "database_role",
    "hasura_role",
    "user_id",
    "subject",
    "admin_secret",
];
const WHAT: [&str; 6] = ["transport", "kind", "method", "path", "outcome", "status"];

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn rest_writes_are_logged_with_who_made_them() {
    let database = Database::new().await;
    let audit = AuditLog::new();
    let stats = audit.stats();
    let app = build(audit).await;
    let bearer = format!("Bearer {}", token());
    let user = [
        ("authorization", bearer.as_str()),
        ("x-request-id", "the-request"),
        ("cookie", "session=COOKIE-VALUE"),
        (
            "traceparent",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        ),
    ];
    let notes = "/api/audit_notes";
    let one = "/api/audit_notes?id=eq.1&body=neq.QUERY-VALUE";

    let note = |id: i32| json!({"id": id, "body": "BODY-VALUE"});
    assert_eq!(send(&app, "POST", notes, &user, note(1)).await.0, 201);
    let changed = json!({"body": "BODY-VALUE two"});
    assert_eq!(send(&app, "PATCH", one, &user, changed).await.0, 204);
    assert_eq!(send(&app, "DELETE", one, &user, Value::Null).await.0, 204);
    // Neither of these is a write.
    assert_eq!(send(&app, "GET", notes, &user, Value::Null).await.0, 200);
    assert_eq!(send(&app, "GET", "/healthz", &[], Value::Null).await.0, 200);
    // Nobody in particular, and the database says no.
    let (refused, _) = send(&app, "POST", notes, &[], note(2)).await;
    assert_eq!(refused, 401);
    // Somebody whose word is not taken.
    let forged = [("authorization", "Bearer FORGED-TOKEN")];
    assert_eq!(send(&app, "POST", notes, &forged, note(3)).await.0, 401);

    let rows = database.rows(5).await;
    let expected = [
        ("POST", "succeeded", 201),
        ("PATCH", "succeeded", 204),
        ("DELETE", "succeeded", 204),
        ("POST", "failed", 401),
        ("POST", "failed", 401),
    ];
    for (row, (method, outcome, status)) in rows.iter().zip(expected) {
        assert_eq!(
            pick(row, &WHAT),
            json!(["rest", "write", method, notes, outcome, status])
        );
        assert_eq!(row["root_fields"], Value::Null);
        assert!(row["duration_ms"].as_f64().unwrap() > 0.0);
    }
    for row in &rows[..3] {
        assert_eq!(
            pick(row, &WHO),
            json!(["audit_user", null, "user-7", "subject-7", false])
        );
        assert_eq!(row["request_id"], "the-request");
        assert_eq!(row["trace_id"], "4bf92f3577b34da6a3ce929d0e0e4736");
    }
    assert_eq!(
        pick(&rows[3], &WHO),
        json!(["audit_anon", null, null, null, false])
    );
    assert_eq!(pick(&rows[4], &WHO), json!([null, null, null, null, false]));

    let stored = Value::from(rows).to_string();
    let signature = bearer.rsplit('.').next().unwrap().to_string();
    for secret in [
        "BODY-VALUE",
        "QUERY-VALUE",
        "COOKIE-VALUE",
        "FORGED-TOKEN",
        "somebody@example.com",
        "Bearer",
        &signature,
        JWT_SECRET,
    ] {
        assert!(!stored.contains(secret), "{secret} is in {stored}");
    }
    assert_eq!((stats.written(), stats.dropped()), (5, 0));
    database.drop().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn graphql_mutations_are_logged_operation_by_operation() {
    let database = Database::new().await;
    let app = build(AuditLog::new()).await;
    let bearer = format!("Bearer {}", token());
    let user = [("authorization", bearer.as_str())];
    let add = |id: i32| {
        json!({
            "operationName": "AddNote",
            "query": "mutation AddNote($note: audit_notes_insert_input!) {
                note: insert_audit_notes_one(object: $note) { id }
                delete_audit_notes(where: {id: {_eq: -1}}) { affected_rows }
            }",
            "variables": {"note": {"id": id, "body": "VARIABLE-VALUE"}},
        })
    };
    let graphql = "/v1/graphql";

    let (_, answer) = send(&app, "POST", graphql, &user, add(1)).await;
    assert_eq!(answer["errors"], Value::Null, "{answer}");
    // Not logged: a query.
    let query = json!({"query": "{ audit_notes { id } }"});
    send(&app, "POST", graphql, &user, query.clone()).await;
    // A batch: the same key again, a query, and another.
    let batch = json!([add(1), query, add(2)]);
    send(&app, "POST", graphql, &user, batch).await;
    // The administrator, speaking as somebody.
    let admin = [
        ("x-hasura-admin-secret", ADMIN_SECRET),
        ("x-hasura-role", "support"),
        ("x-hasura-user-id", "user-12"),
    ];
    send(&app, "POST", graphql, &admin, add(3)).await;
    // The same claims with a guess at the secret.
    let guess = [
        ("x-hasura-admin-secret", "WRONG-SECRET"),
        admin[1],
        admin[2],
    ];
    send(&app, "POST", graphql, &guess, add(4)).await;
    // A name PostgreSQL could not store.
    let mut unnatural = add(5);
    unnatural["operationName"] = json!("a\u{0}b");
    send(&app, "POST", graphql, &user, unnatural).await;

    let rows = database.rows(6).await;
    let name = json!("AddNote");
    let fields = json!(["insert_audit_notes_one", "delete_audit_notes"]);
    for (row, outcome) in rows.iter().zip([
        "succeeded",
        "failed",
        "succeeded",
        // As `audit_anon`, which may not.
        "failed",
        "failed",
    ]) {
        assert_eq!(
            pick(row, &WHAT),
            json!(["graphql", "write", "POST", graphql, outcome, 200])
        );
        assert_eq!(
            (&row["operation_name"], &row["root_fields"]),
            (&name, &fields)
        );
    }
    for row in &rows[..3] {
        assert_eq!(
            pick(row, &WHO),
            json!(["audit_user", "member", "user-7", "subject-7", false])
        );
    }
    assert_eq!(
        pick(&rows[3], &WHO),
        json!(["audit_anon", "support", "user-12", null, true])
    );
    assert_eq!(pick(&rows[4], &WHO), json!([null, null, null, null, false]));
    assert_eq!(rows[5]["operation_name"], "a\u{fffd}b");
    assert_eq!(rows[5]["outcome"], "failed");

    let stored = Value::from(rows).to_string();
    for secret in [ADMIN_SECRET, "WRONG-SECRET", "VARIABLE-VALUE", "Bearer"] {
        assert!(!stored.contains(secret), "{secret} is in {stored}");
    }
    database.drop().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn reads_are_logged_when_asked_for() {
    let database = Database::new().await;
    let app = build(AuditLog::new().reads(true)).await;
    let bearer = format!("Bearer {}", token());
    let user = [("authorization", bearer.as_str())];

    send(&app, "GET", "/api/audit_notes", &user, Value::Null).await;
    let query = json!({"query": "query All { audit_notes { id } }"});
    send(&app, "POST", "/v1/graphql", &user, query).await;
    let broken = json!({"query": "query {"});
    send(&app, "POST", "/v1/graphql", &user, broken).await;

    let rows = database.rows(3).await;
    assert_eq!(
        pick(&rows[0], &["transport", "kind"]),
        json!(["rest", "read"])
    );
    assert_eq!(
        pick(
            &rows[1],
            &["transport", "kind", "operation_name", "root_fields"]
        ),
        json!(["graphql", "read", "All", ["audit_notes"]])
    );
    assert_eq!(
        pick(&rows[2], &["kind", "outcome"]),
        json!(["unknown", "failed"])
    );
    database.drop().await;
}

/// A mutation over a WebSocket, and the address it came from.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_mutation_over_a_websocket_is_logged() {
    let database = Database::new().await;
    let app = build(AuditLog::new()).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let service = app.into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, service).await });

    let mut stream = TcpStream::connect(address).await.unwrap();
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
    let headers = json!({"Authorization": format!("Bearer {}", token())});
    let init = json!({"type": "connection_init", "payload": {"headers": headers}});
    write_frame(&mut stream, &init).await;
    let query = "mutation Socket { insert_audit_notes_one(object: {id: 9}) { id } }";
    let ask = json!({"type": "subscribe", "id": "1", "payload": {"query": query}});
    write_frame(&mut stream, &ask).await;
    while read_frame(&mut stream).await["type"] != "complete" {}

    let rows = database.rows(1).await;
    assert_eq!(
        pick(&rows[0], &WHAT),
        json!([
            "graphql-ws",
            "write",
            "GET",
            "/v1/graphql/ws",
            "succeeded",
            null
        ])
    );
    assert_eq!(
        pick(&rows[0], &["operation_name", "root_fields", "client_addr"]),
        json!(["Socket", ["insert_audit_notes_one"], "127.0.0.1"])
    );
    assert_eq!(
        pick(&rows[0], &WHO),
        json!(["audit_user", "member", "user-7", "subject-7", false])
    );
    database.drop().await;
}

/// While the database does not take rows, requests are answered all the same,
/// and what does not fit in the queue is counted.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_full_queue_drops_rows_and_not_requests() {
    let database = Database::new().await;
    let audit = AuditLog::new().queue_capacity(3);
    let stats = audit.stats();
    let app = build(audit).await;
    let bearer = format!("Bearer {}", token());
    let user = [("authorization", bearer.as_str())];

    let mut lock = database.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE postrust.audit_log IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    const SENT: u64 = 20;
    for id in 0..SENT {
        let note = json!({"id": id});
        let (status, _) = send(&app, "POST", "/api/audit_notes", &user, note).await;
        assert_eq!(status, 201);
    }
    let dropped = stats.dropped();
    // The queue holds three, and the batch being written at most four more.
    assert!((SENT - 7..=SENT - 3).contains(&dropped), "{dropped}");
    assert_eq!(stats.written(), 0);
    lock.rollback().await.unwrap();

    database.rows((SENT - dropped) as i64).await;
    assert_eq!(stats.written() + stats.dropped(), SENT);
    database.drop().await;
}

/// A table that goes away is waited for, with the rows in hand.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn rows_are_kept_until_they_can_be_written() {
    let database = Database::new().await;
    let audit = AuditLog::new();
    let stats = audit.stats();
    let app = build(audit).await;
    let bearer = format!("Bearer {}", token());
    let user = [("authorization", bearer.as_str())];

    database
        .run("REVOKE INSERT ON postrust.audit_log FROM audit_server")
        .await;
    for id in 0..3 {
        let note = json!({"id": id});
        send(&app, "POST", "/api/audit_notes", &user, note).await;
    }
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!((stats.written(), stats.dropped()), (0, 0));
    database.run(&sql::grant_sql("audit_server").unwrap()).await;
    database.rows(3).await;
    assert_eq!((stats.written(), stats.dropped()), (3, 0));
    database.drop().await;
}

/// One row the table refuses does not take its batch with it.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_row_that_is_refused_is_dropped_alone() {
    let database = Database::new().await;
    database
        .run("ALTER TABLE postrust.audit_log ADD CHECK (method <> 'DELETE')")
        .await;
    let audit = AuditLog::new();
    let stats = audit.stats();
    let app = build(audit).await;
    let bearer = format!("Bearer {}", token());
    let user = [("authorization", bearer.as_str())];
    for (method, body) in [
        ("POST", json!({"id": 1})),
        ("PATCH", json!({"body": "a"})),
        ("DELETE", Value::Null),
        ("PATCH", json!({"body": "b"})),
    ] {
        send(&app, method, "/api/audit_notes?id=eq.1", &user, body).await;
    }
    database.rows(3).await;
    assert_eq!((stats.written(), stats.dropped()), (3, 1));
    database.drop().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn old_rows_are_deleted_and_others_kept() {
    let database = Database::new().await;
    let day = Duration::from_secs(24 * 60 * 60);
    let message = refusal(config(), AuditLog::new().keep_for(day), Host::SERVER).await;
    assert!(message.contains("grant_retention_sql"), "{message}");

    database
        .run(&sql::grant_retention_sql("audit_server").unwrap())
        .await;
    // More than two batches of old ones.
    database
        .run(
            "INSERT INTO postrust.audit_log
                 (id, at, transport, kind, method, path, admin_secret, outcome, duration_ms)
             SELECT gen_random_uuid(),
                    now() - CASE WHEN n <= 2300 THEN interval '25 hours' ELSE interval '23 hours' END,
                    'rest', 'write', 'POST', '/api/x', false, 'succeeded', 1
             FROM generate_series(1, 2307) AS n",
        )
        .await;
    let _app = build(AuditLog::new().keep_for(day)).await;
    let started = Instant::now();
    while database.count().await > 7 && started.elapsed() < Duration::from_secs(40) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    database.rows(7).await;
    database.drop().await;
}

/// Not over REST, not over GraphQL, and not by any role a caller is given --
/// nor by the server's own, which may only add to it.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn the_log_cannot_be_reached_through_the_api() {
    let database = Database::new().await;
    let app = build(AuditLog::new()).await;
    let bearer = format!("Bearer {}", token());
    for profile in [None, Some("postrust")] {
        for method in ["GET", "POST", "PATCH", "DELETE"] {
            let mut headers = vec![("authorization", bearer.as_str())];
            for name in ["accept-profile", "content-profile"] {
                headers.extend(profile.map(|profile| (name, profile)));
            }
            let body = match method {
                "GET" | "DELETE" => Value::Null,
                _ => json!({"outcome": "succeeded"}),
            };
            let (status, answer) = send(&app, method, "/api/audit_log", &headers, body).await;
            assert!(
                (400..500).contains(&status),
                "{method} {profile:?}: {status} {answer}"
            );
        }
    }

    let admin = [("x-hasura-admin-secret", ADMIN_SECRET)];
    let types = json!({"query": "{ __schema { types { name fields { name } } } }"});
    let (_, answer) = send(&app, "POST", "/v1/graphql", &admin, types).await;
    let schema = answer.to_string();
    assert!(schema.contains("audit_notes"), "{schema}");
    assert!(!schema.contains("audit_log"), "{schema}");

    for role in ["audit_server", "audit_user", "audit_anon"] {
        for statement in [
            "SELECT path FROM postrust.audit_log",
            "UPDATE postrust.audit_log SET path = ''",
            "DELETE FROM postrust.audit_log",
            "TRUNCATE postrust.audit_log",
        ] {
            let mut tx = database.pool.begin().await.unwrap();
            let sql = format!("SET LOCAL ROLE {role}; {statement}");
            let refused = sqlx::raw_sql(AssertSqlSafe(sql)).execute(&mut *tx).await;
            let refused = refused.unwrap_err().to_string();
            assert!(refused.contains("permission denied"), "{role}: {refused}");
        }
    }

    // An operator who would serve it is stopped.
    let mut served = config();
    served.db_schemas.push("postrust".to_string());
    let message = refusal(served, AuditLog::new(), Host::SERVER).await;
    assert!(message.contains("PGRST_DB_SCHEMAS"), "{message}");
    database.drop().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_server_that_could_not_log_does_not_start() {
    let database = Database::bare().await;
    let start = || refusal(config(), AuditLog::new(), Host::SERVER);
    let message = start().await;
    assert!(message.contains("plugin \"audit\""), "{message}");
    assert!(message.contains("install_sql"), "{message}");

    database.run(&sql::install_sql()).await;
    let message = start().await;
    assert!(message.contains("grant_sql(\"audit_server\")"), "{message}");

    database.run(&sql::grant_sql("audit_server").unwrap()).await;
    database
        .run("ALTER TABLE postrust.audit_log DROP COLUMN subject")
        .await;
    let message = start().await;
    assert!(message.contains("subject text"), "{message}");
    database.drop().await;
}

/// Refused before anything is connected to, so this needs no database.
#[tokio::test]
async fn a_host_without_background_work_is_refused() {
    let mut config = AppConfig::default();
    config.db_uri = "postgres://nobody@127.0.0.1:1/nowhere".to_string();
    let message = refusal(config, AuditLog::new(), Host::LAMBDA).await;
    assert!(message.contains("background work"), "{message}");
}

/// A text frame with a zero mask, which leaves the payload as it is.
async fn write_frame(stream: &mut TcpStream, message: &Value) {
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
    stream.write_all(&frame).await.unwrap();
}

/// The next text frame. A server's are not masked.
async fn read_frame(stream: &mut TcpStream) -> Value {
    loop {
        let opcode = stream.read_u8().await.unwrap() & 0x0f;
        let length = match stream.read_u8().await.unwrap() & 0x7f {
            126 => u64::from(stream.read_u16().await.unwrap()),
            127 => stream.read_u64().await.unwrap(),
            n => u64::from(n),
        };
        let mut body = vec![0; length as usize];
        stream.read_exact(&mut body).await.unwrap();
        if opcode == 0x1 {
            return serde_json::from_slice(&body).unwrap();
        }
        assert_ne!(opcode, 0x8, "closed: {}", String::from_utf8_lossy(&body));
    }
}
