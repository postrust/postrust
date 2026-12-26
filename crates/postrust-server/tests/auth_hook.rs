//! Webhook authentication: `PGRST_HASURA_AUTH_HOOK` settles who a GraphQL
//! caller is, in place of a token.
//!
//! One test, because the permission document is read from the environment,
//! which a process has one of. The database must have `scripts/init-db.sql`
//! and `scripts/test-fixtures.sql` loaded:
//!
//! ```text
//! cargo test --package postrust-server --features graphql --test auth_hook -- --ignored
//! ```

#![cfg(feature = "graphql")]

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use jsonwebtoken::{encode, EncodingKey, Header};
use postrust_core::AppConfig;
use postrust_server::{build, Host};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tower::ServiceExt;

const ADMIN: &str = "s3cret";
const JWT_SECRET: &str = "reallyreallyreallyreallyverysafe";
const PERMISSIONS: &str = r#"{"tables": {"public.orders": {"permissions": {"user": {"select": {
    "columns": "*", "filter": {"user_id": {"_eq": "X-Hasura-User-Id"}}}}}}}}"#;

/// What the hook was sent: the method, the headers, the body.
type Asked = Arc<Mutex<Vec<(String, HeaderMap, Value)>>>;

/// A hook that knows callers by an `x-who` header, wherever it finds it.
async fn hook() -> (String, Asked) {
    let asked = Asked::default();
    let seen = asked.clone();
    let app = Router::new().fallback(
        move |method: axum::http::Method, headers: HeaderMap, body: String| {
            let seen = seen.clone();
            async move {
                let said: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let who = headers
                    .get("x-who")
                    .and_then(|who| who.to_str().ok())
                    .or_else(|| said.pointer("/headers/x-who").and_then(Value::as_str))
                    .unwrap_or_default()
                    .to_string();
                seen.lock()
                    .unwrap()
                    .push((method.to_string(), headers, said));
                let user = |id: &str| json!({"X-Hasura-Role": "user", "X-Hasura-User-Id": id});
                let plain = |status, body: Value| (status, HeaderMap::new(), body.to_string());
                match who.as_str() {
                    "second" => plain(StatusCode::OK, user("2")),
                    "third" => plain(StatusCode::OK, user("3")),
                    "brief" => {
                        let mut headers = HeaderMap::new();
                        headers.insert("cache-control", "max-age=1".parse().unwrap());
                        (StatusCode::OK, headers, user("2").to_string())
                    }
                    "roleless" => plain(StatusCode::OK, json!({"X-Hasura-User-Id": "1"})),
                    "numbered" => plain(
                        StatusCode::OK,
                        json!({"X-Hasura-Role": "user", "X-Hasura-User-Id": 1}),
                    ),
                    "elsewhere" => {
                        let mut headers = HeaderMap::new();
                        headers.insert("location", "http://127.0.0.1:9/".parse().unwrap());
                        (StatusCode::FOUND, headers, String::new())
                    }
                    "broken" => plain(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!("a secret the client must not see"),
                    ),
                    _ => plain(StatusCode::UNAUTHORIZED, Value::Null),
                }
            }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/who", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (address, asked)
}

fn config(hook: &str) -> AppConfig {
    let mut config = AppConfig::default();
    config.db_uri = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/postrust_test".into());
    config.db_schemas = vec!["public".to_string()];
    config.db_anon_role = Some("postgres".to_string());
    config.jwt_secret = Some(JWT_SECRET.to_string());
    config.hasura_admin_secret = Some(ADMIN.to_string());
    config.hasura_unauthorized_role = Some("user".to_string());
    config.hasura_auth_hook = Some(hook.to_string());
    config
}

async fn post(app: &Router, headers: &[(&str, &str)]) -> Value {
    let mut request = Request::post("/v1/graphql").header("content-type", "application/json");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let body = json!({"query": "{ orders { user_id } }"}).to_string();
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

/// The distinct `user_id`s of the orders an answer holds.
fn owners(answered: &Value) -> Vec<i64> {
    let mut owners: Vec<i64> = answered["data"]["orders"]
        .as_array()
        .unwrap_or_else(|| panic!("{answered}"))
        .iter()
        .filter_map(|order| order["user_id"].as_i64())
        .collect();
    owners.sort_unstable();
    owners.dedup();
    owners
}

fn refused(answered: &Value, code: &str, message: &str) -> bool {
    answered.pointer("/errors/0/extensions/code") == Some(&json!(code))
        && answered.pointer("/errors/0/message") == Some(&json!(message))
        && answered.get("data").is_none_or(Value::is_null)
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn the_hook_says_who_a_graphql_caller_is() {
    std::env::set_var("PGRST_GRAPHQL_METADATA", PERMISSIONS);
    let (address, asked) = hook().await;
    let app = build(config(&address), Host::SERVER)
        .await
        .expect("build")
        .router;
    let count = || asked.lock().unwrap().len();

    // The role and the session variable are the hook's, and decide the rows.
    assert_eq!(owners(&post(&app, &[("x-who", "second")]).await), [2]);
    assert_eq!(owners(&post(&app, &[("x-who", "third")]).await), [3]);

    // What a caller says about itself is the hook's to weigh and not ours:
    // it goes to the hook, and changes nothing here.
    let answered = post(
        &app,
        &[
            ("x-who", "second"),
            ("x-hasura-user-id", "3"),
            ("x-hasura-role", "admin"),
            ("authorization", "Bearer anything"),
            ("user-agent", "a browser"),
        ],
    )
    .await;
    assert_eq!(owners(&answered), [2], "{answered}");
    {
        let asked = asked.lock().unwrap();
        let (method, headers, _) = asked.last().unwrap();
        assert_eq!(method, "GET");
        assert_eq!(headers["authorization"], "Bearer anything");
        assert_eq!(headers["x-hasura-user-id"], "3");
        assert_ne!(headers["user-agent"], "a browser");
        assert!(!headers.contains_key("content-type"));
    }

    // A token this server could verify is not read beside the hook.
    let token = encode(
        &Header::default(),
        &json!({"role": "postgres", "exp": 4_000_000_000_u64,
                "x-hasura-default-role": "user", "x-hasura-user-id": "3"}),
        &EncodingKey::from_secret(JWT_SECRET.as_bytes()),
    )
    .unwrap();
    let answered = post(&app, &[("authorization", &format!("Bearer {token}"))]).await;
    assert!(
        refused(
            &answered,
            "access-denied",
            "Authentication hook unauthorized this request"
        ),
        "{answered}"
    );
    // Nor is the unauthorized role, which is configured: no credentials at
    // all is the hook's to refuse.
    let answered = post(&app, &[]).await;
    assert!(
        refused(
            &answered,
            "access-denied",
            "Authentication hook unauthorized this request"
        ),
        "{answered}"
    );

    // An answer that cannot be trusted whole is not served in part, and why
    // stays in the log.
    for who in ["roleless", "numbered", "elsewhere", "broken"] {
        let answered = post(&app, &[("x-who", who)]).await;
        assert!(
            refused(
                &answered,
                "unexpected",
                "Invalid response from authorization hook"
            ),
            "{who}: {answered}"
        );
        assert!(!answered.to_string().contains("secret"), "{answered}");
    }

    // The admin secret is this server's own business: the hook is not asked,
    // and is never sent it.
    let before = count();
    let answered = post(
        &app,
        &[("x-hasura-admin-secret", ADMIN), ("x-who", "second")],
    )
    .await;
    assert!(owners(&answered).len() > 1, "{answered}");
    let answered = post(
        &app,
        &[("x-hasura-admin-secret", "wrong"), ("x-who", "second")],
    )
    .await;
    assert_eq!(
        answered.pointer("/errors/0/extensions/code"),
        Some(&json!("access-denied")),
        "{answered}"
    );
    assert_eq!(count(), before);
    assert!(asked
        .lock()
        .unwrap()
        .iter()
        .all(|(_, headers, _)| !headers.contains_key("x-hasura-admin-secret")));

    // Over a WebSocket the hook is asked once, at `connection_init`, with the
    // headers the payload carries.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let served = listener.local_addr().unwrap();
    let router = app.clone();
    tokio::spawn(async move { axum::serve(listener, router).await });
    let answered = connection_init(served, "second").await;
    assert_eq!(answered["type"], "connection_ack", "{answered}");
    let answered = connection_init(served, "nobody").await;
    assert_eq!(answered["type"], "connection_error", "{answered}");
    assert_eq!(
        answered["payload"]["message"],
        "Authentication hook unauthorized this request"
    );

    // An answer that says how long it holds is not used past that.
    assert_eq!(owners(&post(&app, &[("x-who", "brief")]).await), [2]);

    // In POST mode the headers travel in the body.
    let mut posted = config(&address);
    posted.hasura_auth_hook_mode = Some("POST".to_string());
    let app = build(posted, Host::SERVER).await.expect("build").router;
    let answered = post(
        &app,
        &[("x-who", "third"), ("x-hasura-admin-secret-2", "x")],
    )
    .await;
    assert_eq!(owners(&answered), [3], "{answered}");
    {
        let asked = asked.lock().unwrap();
        let (method, headers, body) = asked.last().unwrap();
        assert_eq!(method, "POST");
        assert!(!headers.contains_key("x-who"));
        assert_eq!(body["headers"]["x-who"], "third");
        assert!(body["headers"].get("content-type").is_none(), "{body}");
    }

    // A hook with no admin secret, or asked in a way that is neither, stops
    // the start.
    let mut open = config(&address);
    open.hasura_admin_secret = None;
    assert!(build(open, Host::SERVER).await.is_err());
    let mut odd = config(&address);
    odd.hasura_auth_hook_mode = Some("PUT".to_string());
    assert!(build(odd, Host::SERVER).await.is_err());

    std::env::remove_var("PGRST_GRAPHQL_METADATA");
}

/// The first text frame a WebSocket answers a `connection_init` with, the
/// caller named by `x-who` in the payload's headers.
async fn connection_init(address: std::net::SocketAddr, who: &str) -> Value {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let handshake = format!(
        "GET /v1/graphql/ws HTTP/1.1\r\nHost: {address}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: graphql-ws\r\n\r\n"
    );
    stream.write_all(handshake.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.unwrap());
    }
    let head = String::from_utf8_lossy(&head);
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");

    // A client's frames are masked; a zero mask leaves the payload as it is.
    let payload =
        json!({"type": "connection_init", "payload": {"headers": {"x-who": who}}}).to_string();
    assert!(payload.len() < 126);
    let mut frame = vec![0x81, 0x80 | payload.len() as u8, 0, 0, 0, 0];
    frame.extend_from_slice(payload.as_bytes());
    stream.write_all(&frame).await.unwrap();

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
