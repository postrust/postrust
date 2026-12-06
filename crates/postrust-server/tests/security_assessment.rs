//! Regression tests for the 2026-12-05 runtime security assessment.
//!
//! Each test asserts the secure behaviour. G3 is covered in
//! `graphql_tokens.rs`, P1 in `postrust-proxy`'s forwarder tests and S1 in
//! `build.rs`'s unit tests.
//!
//! The database must have `scripts/init-db.sql` and `scripts/test-fixtures.sql`
//! loaded, and `DATABASE_URL` must name a role that can become `web_anon` and
//! `web_user`. The permission document is read from the environment while the
//! server is built, so [`app`] builds one server at a time; the tests
//! themselves run in parallel like any others:
//!
//! ```text
//! cargo test -p postrust-server --features graphql --test security_assessment -- --ignored
//! ```

#![cfg(feature = "graphql")]

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use jsonwebtoken::{encode, EncodingKey, Header};
use postrust_core::AppConfig;
use postrust_server::{build, Host};
use serde_json::{json, Value};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tower::ServiceExt;

const SECRET: &str = "reallyreallyreallyreallyverysafe";

/// Role `user` may read only its own orders and write nothing.
const PERMISSIONS: &str = r#"{"tables": {"public.orders": {"permissions": {"user": {"select": {
    "columns": "*", "filter": {"user_id": {"_eq": "X-Hasura-User-Id"}}}}}}}}"#;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn config() -> AppConfig {
    let mut config = AppConfig::default();
    config.db_uri = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/postrust_test".into());
    config.db_schemas = vec!["public".to_string(), "api".to_string()];
    config.db_anon_role = Some("web_anon".to_string());
    config.jwt_secret = Some(SECRET.to_string());
    config
}

/// Held while a server is built. The permission document reaches `build`
/// through the process environment, which every test in this file shares:
/// without this, a test building with no document could pick up another's, and
/// each would then assert against the wrong server.
static BUILDING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn app(permissions: Option<&str>, host: Host) -> Router {
    let _building = BUILDING.lock().await;
    match permissions {
        Some(document) => std::env::set_var("PGRST_GRAPHQL_METADATA", document),
        None => std::env::remove_var("PGRST_GRAPHQL_METADATA"),
    }
    let router = build(config(), host).await.expect("build").router;
    std::env::remove_var("PGRST_GRAPHQL_METADATA");
    router
}

fn token(claims: Value) -> String {
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .unwrap()
}

/// The shape every PostgREST deployment already mints: a database role, no
/// Hasura claims.
fn postgrest_token(user: &str) -> String {
    token(json!({"role": "web_user", "sub": user, "exp": now() + 3600}))
}

fn hasura_token(user: &str) -> String {
    token(json!({
        "role": "web_user",
        "x-hasura-default-role": "user",
        "x-hasura-allowed-roles": ["user"],
        "x-hasura-user-id": user,
        "exp": now() + 3600,
    }))
}

async fn graphql(app: &Router, bearer: Option<&str>, query: &str) -> Value {
    let mut request = Request::post("/v1/graphql").header("content-type", "application/json");
    if let Some(bearer) = bearer {
        request = request.header("authorization", format!("Bearer {bearer}"));
    }
    let response = app
        .clone()
        .oneshot(
            request
                .body(Body::from(json!({"query": query}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

fn order_ids(answer: &Value) -> Vec<i64> {
    let mut ids: Vec<i64> = answer["data"]["orders"]
        .as_array()
        .unwrap_or_else(|| panic!("no orders in {answer}"))
        .iter()
        .map(|order| order["id"].as_i64().unwrap())
        .collect();
    ids.sort_unstable();
    ids
}

fn code(answer: &Value) -> Option<&str> {
    answer
        .pointer("/errors/0/extensions/code")
        .and_then(Value::as_str)
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn g1_a_token_without_hasura_claims_cannot_read_past_the_permissions() {
    let app = app(Some(PERMISSIONS), Host::LAMBDA).await;

    // Control: the permission narrows a Hasura-shaped caller to its own rows.
    let own = graphql(&app, Some(&hasura_token("2")), "{ orders { id } }").await;
    assert_eq!(order_ids(&own), vec![1], "{own}");

    // The same database role without Hasura claims used to read every order.
    let answered = graphql(&app, Some(&postgrest_token("2")), "{ orders { id } }").await;
    assert_eq!(
        code(&answered),
        Some("jwt-missing-role-claims"),
        "{answered}"
    );
    assert!(answered["data"].is_null(), "{answered}");
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn g1_a_token_without_hasura_claims_cannot_write_past_the_permissions() {
    let app = app(Some(PERMISSIONS), Host::LAMBDA).await;
    let mutation = r#"mutation { insert_comments_one(object: {post_id: 1, user_id: 2, content: "x"}) { id } }"#;

    let answered = graphql(&app, Some(&postgrest_token("2")), mutation).await;
    assert_eq!(
        code(&answered),
        Some("jwt-missing-role-claims"),
        "{answered}"
    );

    // And the same under a document that grants nothing at all (G2).
    let empty = app_with_no_grants().await;
    let answered = graphql(&empty, Some(&postgrest_token("2")), mutation).await;
    assert_eq!(
        code(&answered),
        Some("jwt-missing-role-claims"),
        "{answered}"
    );
}

async fn app_with_no_grants() -> Router {
    app(
        Some(r#"{"tables": {"public.orders": {"permissions": {}}}}"#),
        Host::LAMBDA,
    )
    .await
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn g1_an_anonymous_caller_does_not_see_the_unrestricted_schema() {
    let app = app(Some(PERMISSIONS), Host::LAMBDA).await;
    let answered = graphql(&app, None, "{ __schema { queryType { fields { name } } } }").await;
    let roots: Vec<&str> = answered
        .pointer("/data/__schema/queryType/fields")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("no roots in {answered}"))
        .iter()
        .filter_map(|field| field["name"].as_str())
        .collect();
    assert!(
        !roots.iter().any(|root| root.starts_with("orders")),
        "anonymous sees {roots:?}"
    );

    let answered = graphql(&app, None, "{ orders { id } }").await;
    assert!(answered["data"].is_null(), "{answered}");
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn g2_a_role_under_a_document_with_no_grants_sees_the_empty_schema() {
    let app = app_with_no_grants().await;
    let answered = graphql(
        &app,
        Some(&hasura_token("2")),
        "{ __schema { queryType { fields { name } } } }",
    )
    .await;
    let roots = answered
        .pointer("/data/__schema/queryType/fields")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("no roots in {answered}"));
    assert!(roots.len() <= 1, "role user sees {roots:?}");
}

/// No permission document: a PostgREST token is still answered as its
/// database role, exactly as before.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn without_a_permission_document_a_postgrest_token_still_works() {
    let app = app(None, Host::LAMBDA).await;
    let answered = graphql(&app, Some(&postgrest_token("2")), "{ orders { id } }").await;
    assert_eq!(order_ids(&answered), vec![1, 2, 3, 4, 5], "{answered}");
}

/// A WebSocket opened with a short-lived token is closed when it expires,
/// and an open subscription stops with it (G4).
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn g4_a_websocket_is_closed_when_the_token_expires() {
    let app = app(None, Host::SERVER).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });

    let short = token(json!({"role": "web_user", "sub": "2", "exp": now() + 2}));
    let mut ws = WebSocket::open(address, "graphql-transport-ws").await;
    ws.send(json!({"type": "connection_init", "payload": {"headers": {"Authorization": format!("Bearer {short}")}}}))
        .await;
    let ack = ws.next_text().await.expect("an answer to connection_init");
    assert_eq!(ack["type"], "connection_ack", "{ack}");

    // Before expiry, an operation runs.
    ws.send(json!({"id": "1", "type": "subscribe", "payload": {"query": "{ orders { id } }"}}))
        .await;
    let first = ws.next_text().await.expect("a result");
    assert_eq!(first["type"], "next", "{first}");

    // After expiry the connection is closed with 4401.
    let closed = tokio::time::timeout(Duration::from_secs(8), ws.until_close())
        .await
        .expect("the connection was not closed after the token expired");
    assert_eq!(closed, Some(4401));
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn d2_the_starter_users_view_hides_inactive_users_from_anon() {
    let app = app(None, Host::LAMBDA).await;
    let request = |profile: &'static str| {
        Request::get("/api/users?select=status")
            .header("accept-profile", profile)
            .body(Body::empty())
            .unwrap()
    };
    for profile in ["public", "api"] {
        let response = app.clone().oneshot(request(profile)).await.unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let rows: Value = serde_json::from_slice(&body).unwrap();
        let rows = rows
            .as_array()
            .unwrap_or_else(|| panic!("{profile}: {rows}"));
        assert!(!rows.is_empty(), "{profile}: no rows");
        assert!(
            rows.iter().all(|row| row["status"] == "active"),
            "{profile} shows anonymous callers inactive users: {rows:?}"
        );
    }
}

/// Just enough of a WebSocket client, spoken by hand as `graphql_tokens.rs`
/// does.
struct WebSocket(TcpStream);

impl WebSocket {
    async fn open(address: std::net::SocketAddr, protocol: &str) -> Self {
        let mut stream = TcpStream::connect(address).await.unwrap();
        let handshake = format!(
            "GET /v1/graphql/ws HTTP/1.1\r\nHost: {address}\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: {protocol}\r\n\r\n"
        );
        stream.write_all(handshake.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
        }
        let head = String::from_utf8_lossy(&head);
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        Self(stream)
    }

    async fn send(&mut self, message: Value) {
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

    /// The next frame: its opcode and body, or `None` at end of stream.
    async fn frame(&mut self) -> Option<(u8, Vec<u8>)> {
        let opcode = self.0.read_u8().await.ok()? & 0x0f;
        let length = match self.0.read_u8().await.ok()? & 0x7f {
            126 => u64::from(self.0.read_u16().await.ok()?),
            127 => self.0.read_u64().await.ok()?,
            n => u64::from(n),
        };
        let mut body = vec![0; length as usize];
        self.0.read_exact(&mut body).await.ok()?;
        Some((opcode, body))
    }

    async fn next_text(&mut self) -> Option<Value> {
        loop {
            let (opcode, body) = self.frame().await?;
            match opcode {
                0x1 => return Some(serde_json::from_slice(&body).unwrap()),
                0x8 => return None,
                _ => continue,
            }
        }
    }

    /// Read until the server closes; the close code it sent, if any.
    async fn until_close(&mut self) -> Option<u16> {
        loop {
            let (opcode, body) = self.frame().await?;
            if opcode == 0x8 {
                return body
                    .get(..2)
                    .map(|code| u16::from_be_bytes([code[0], code[1]]));
            }
        }
    }
}
