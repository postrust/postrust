//! `postrust_server::observe`: what a layer is told of each operation the API
//! answered, and who it was for.
//!
//! The database must have `scripts/init-db.sql` loaded and `DATABASE_URL` must
//! name a role that can become `web_anon` and `web_user`:
//!
//! ```text
//! cargo test --package postrust-server --features graphql --test observe -- --include-ignored
//! ```

#![cfg(feature = "graphql")]

use axum::body::Body;
use axum::extract::Request;
use axum::middleware::{from_fn, Next};
use axum::Router;
use jsonwebtoken::{encode, EncodingKey, Header};
use postrust_core::AppConfig;
use postrust_server::observe::{
    admit, observe, Operation, OperationKind, Outcome, Refusal, Transport,
};
use postrust_server::{Builder, Host};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tower::ServiceExt;

const JWT_SECRET: &str = "reallyreallyreallyreallyverysafe";
const ADMIN_SECRET: &str = "observe-admin-secret";

struct Observed {
    app: Router,
    told: Arc<Mutex<Vec<Operation>>>,
    pool: sqlx::PgPool,
    table: &'static str,
}

impl Observed {
    /// An application with `table` in it, and a layer that observes it all.
    async fn new(table: &'static str) -> Self {
        let mut config = AppConfig::default();
        config.db_uri = std::env::var("DATABASE_URL").expect("DATABASE_URL");
        config.db_schemas = vec!["public".to_string()];
        config.db_anon_role = Some("web_anon".to_string());
        config.db_pool_size = 4;
        config.jwt_secret = Some(JWT_SECRET.to_string());
        config.hasura_admin_secret = Some(ADMIN_SECRET.to_string());
        config.hasura_unauthorized_role = Some("guest".to_string());

        let pool = sqlx::PgPool::connect(&config.db_uri).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP TABLE IF EXISTS public.{table};
             CREATE TABLE public.{table} (id int PRIMARY KEY, note text);
             GRANT ALL ON public.{table} TO web_user;
             GRANT SELECT ON public.{table} TO web_anon;
             CREATE OR REPLACE FUNCTION public.{table}_reads() RETURNS int
                 LANGUAGE sql STABLE AS 'SELECT 1';
             CREATE OR REPLACE FUNCTION public.{table}_writes() RETURNS int
                 LANGUAGE sql VOLATILE AS 'SELECT 1';
             CREATE OR REPLACE FUNCTION public.{table}_sleeps() RETURNS text
                 LANGUAGE sql VOLATILE AS 'SELECT pg_sleep(3)::text';"
        )))
        .execute(&pool)
        .await
        .unwrap();

        let told = Arc::new(Mutex::new(Vec::new()));
        let into = Arc::clone(&told);
        let app = Builder::new(config, Host::SERVER)
            .layer(from_fn(move |mut request: Request, next: Next| {
                let into = Arc::clone(&into);
                observe(request.extensions_mut(), move |operation| {
                    into.lock().unwrap().push(operation.clone());
                });
                // User 13 may read and may not write.
                admit(request.extensions_mut(), |operation| {
                    let barred = operation
                        .identity
                        .as_ref()
                        .is_some_and(|who| who.user_id.as_deref() == Some("13"));
                    match barred && operation.kind.may_write() {
                        true => Err(Refusal::new(429, "user 13 has written enough")
                            .code("too-many")
                            .retry_after(30)),
                        false => Ok(()),
                    }
                });
                // The role `suspended` may do nothing at all.
                admit(request.extensions_mut(), |operation| {
                    let role = operation.identity.as_ref();
                    match role.and_then(|who| who.hasura_role.as_deref()) {
                        Some("suspended") => {
                            Err(Refusal::new(403, "this role is suspended").code("suspended"))
                        }
                        _ => Ok(()),
                    }
                });
                next.run(request)
            }))
            .build()
            .await
            .unwrap_or_else(|e| panic!("the application builds: {e}"))
            .router;
        Observed {
            app,
            told,
            pool,
            table,
        }
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Value,
    ) -> (u16, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .header("x-request-id", "the-request");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let body = match body {
            Value::Null => Body::empty(),
            body => Body::from(body.to_string()),
        };
        let response = self
            .app
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// Serve the application on a port of its own.
    async fn listen(&self) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = self.app.clone();
        tokio::spawn(async move { axum::serve(listener, app).await });
        address
    }

    fn take(&self) -> Vec<Operation> {
        std::mem::take(&mut *self.told.lock().unwrap())
    }

    /// The one operation there was since the last look.
    fn one(&self) -> Operation {
        let mut told = self.take();
        assert_eq!(told.len(), 1, "{told:?}");
        told.remove(0)
    }

    async fn drop(self) {
        let table = self.table;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP TABLE public.{table};
             DROP FUNCTION public.{table}_reads(), public.{table}_writes(),
                 public.{table}_sleeps();"
        )))
        .execute(&self.pool)
        .await
        .unwrap();
    }
}

fn bearer(claims: Value) -> String {
    let key = EncodingKey::from_secret(JWT_SECRET.as_bytes());
    format!(
        "Bearer {}",
        encode(&Header::default(), &claims, &key).unwrap()
    )
}

fn user() -> String {
    bearer(json!({
        "role": "web_user", "sub": "user-7", "exp": 4_000_000_000_u64,
        "https://hasura.io/jwt/claims": {
            "x-hasura-default-role": "member",
            "x-hasura-allowed-roles": ["member"],
            "x-hasura-user-id": "7",
        },
    }))
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_rest_request_is_told_of_with_its_verified_caller() {
    let api = Observed::new("observe_rest").await;
    let user = user();
    let auth = [("authorization", user.as_str())];
    let path = "/api/observe_rest";

    let (status, _) = api.send("POST", path, &auth, json!({"id": 1})).await;
    let told = api.one();
    assert_eq!((status, told.status), (201, Some(201)));
    assert_eq!(told.transport, Transport::Rest);
    assert_eq!(told.kind, OperationKind::Write);
    assert_eq!(told.outcome, Outcome::Succeeded);
    assert_eq!(told.request_id.as_deref(), Some("the-request"));
    assert!(told.trace_id.is_some());
    let who = told.identity.unwrap();
    assert_eq!(who.role, "web_user");
    assert_eq!(who.hasura_role, None);
    assert_eq!(who.subject.as_deref(), Some("user-7"));
    assert_eq!(who.user_id.as_deref(), Some("7"));
    assert!(!who.admin_secret);

    // Refused by the database, as the anonymous role.
    let (status, _) = api.send("POST", path, &[], json!({"id": 2})).await;
    let told = api.one();
    assert_eq!(told.status, Some(status));
    assert_eq!(told.outcome, Outcome::Failed);
    let who = told.identity.unwrap();
    assert_eq!((who.role.as_str(), who.subject), ("web_anon", None));

    // Not authenticated at all.
    let bad = [("authorization", "Bearer nope")];
    api.send("DELETE", path, &bad, Value::Null).await;
    let told = api.one();
    assert_eq!((told.status, told.identity), (Some(401), None));
    assert_eq!(told.kind, OperationKind::Write);

    for (method, path, kind) in [
        ("GET", "/api/observe_rest", OperationKind::Read),
        ("POST", "/api/rpc/observe_rest_reads", OperationKind::Read),
        ("POST", "/api/rpc/observe_rest_writes", OperationKind::Write),
        // Not a function it can say anything about.
        ("POST", "/api/rpc/observe_rest_none", OperationKind::Write),
    ] {
        api.send(method, path, &auth, Value::Null).await;
        assert_eq!(api.one().kind, kind, "{method} {path}");
    }

    // A client that does not wait for the answer.
    let sleeps = api.send("POST", "/api/rpc/observe_rest_sleeps", &auth, Value::Null);
    let gone = tokio::time::timeout(Duration::from_millis(500), sleeps).await;
    assert!(gone.is_err());
    let told = api.one();
    assert_eq!((told.outcome, told.status), (Outcome::Unanswered, None));
    assert_eq!(told.kind, OperationKind::Write);
    assert_eq!(told.identity.unwrap().role, "web_user");

    // Not the API's.
    api.send("GET", "/healthz", &[], Value::Null).await;
    assert!(api.take().is_empty());
    api.drop().await;
}

/// A gate decides by the verified caller, before anything runs.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_gate_refuses_an_operation_by_its_verified_caller() {
    let api = Observed::new("observe_gate").await;
    let barred = bearer(json!({
        "role": "web_user", "sub": "user-13", "exp": 4_000_000_000_u64,
        "https://hasura.io/jwt/claims": {
            "x-hasura-default-role": "member",
            "x-hasura-allowed-roles": ["member"],
            "x-hasura-user-id": "13",
        },
    }));
    let auth = [("authorization", barred.as_str())];
    let path = "/api/observe_gate";

    // Over REST the refusal is the response, and nothing was written.
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json")
        .header("authorization", barred.as_str())
        .body(Body::from(json!({"id": 1}).to_string()))
        .unwrap();
    let response = api.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status().as_u16(), 429);
    assert_eq!(response.headers()["retry-after"], "30");
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["code"], "too-many", "{body}");
    assert_eq!(body["message"], "user 13 has written enough", "{body}");
    let told = api.one();
    assert_eq!((told.status, told.outcome), (Some(429), Outcome::Failed));
    assert_eq!(told.identity.unwrap().user_id.as_deref(), Some("13"));

    // Reading is let through, and so is another user's write.
    let (status, rows) = api.send("GET", path, &auth, Value::Null).await;
    assert_eq!((status, rows), (200, json!([])));
    let user = user();
    let other = [("authorization", user.as_str())];
    let (status, _) = api.send("POST", path, &other, json!({"id": 2})).await;
    assert_eq!(status, 201);
    api.take();

    // Of a GraphQL batch, the part that is refused, and only that.
    let batch = json!([
        {"query": "mutation { insert_observe_gate(objects: [{id: 3}]) { affected_rows } }"},
        {"query": "{ observe_gate { id } }"},
    ]);
    let (status, answers) = api
        .send(
            "POST",
            "/v1/graphql",
            &[
                ("x-hasura-admin-secret", ADMIN_SECRET),
                ("x-hasura-user-id", "13"),
            ],
            batch,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        answers[0],
        json!({"errors": [{"message": "user 13 has written enough",
                           "extensions": {"path": "$", "code": "too-many"}}]}),
        "{answers}"
    );
    assert_eq!(
        answers[1]["data"]["observe_gate"],
        json!([{"id": 2}]),
        "{answers}"
    );
    let told = api.take();
    assert_eq!(told.len(), 2, "{told:?}");
    assert_eq!(told[0].outcome, Outcome::Failed);
    assert_eq!(told[1].outcome, Outcome::Succeeded);

    // A token for a database role there is none of.
    let stranger = bearer(json!({"role": "observe_no_such_role", "exp": 4_000_000_000_u64}));
    let stranger = [("authorization", stranger.as_str())];
    let (status, body) = api.send("GET", path, &stranger, Value::Null).await;
    assert_eq!(status, 401, "{body}");
    assert_eq!(body["code"], "PGRST505", "{body}");
    assert_eq!(
        body["message"], "The role this token names is not one the server has",
        "{body}"
    );
    let (status, body) = api.send("POST", path, &stranger, json!({"id": 9})).await;
    assert_eq!(status, 401, "{body}");
    api.take();

    // A caller who is not verified is the server's to refuse, as ever.
    let bad = [("authorization", "Bearer nope")];
    let (status, _) = api.send("POST", path, &bad, json!({"id": 4})).await;
    assert_eq!(status, 401);
    api.drop().await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_graphql_request_is_told_of_operation_by_operation() {
    let api = Observed::new("observe_graphql").await;
    let user = user();
    let auth = [("authorization", user.as_str())];
    let path = "/v1/graphql";
    let insert = |id: i32| {
        json!({
            "operationName": "Add",
            "query": format!(
                "mutation Add {{ x: insert_observe_graphql_one(object: {{id: {id}}}) {{ id }} }}"
            ),
        })
    };

    let (_, answer) = api.send("POST", path, &auth, insert(1)).await;
    assert!(answer.get("errors").is_none(), "{answer}");
    let told = api.one();
    assert_eq!(told.transport, Transport::GraphQl);
    assert_eq!(told.kind, OperationKind::Write);
    assert_eq!(told.name.as_deref(), Some("Add"));
    assert_eq!(told.fields, ["insert_observe_graphql_one"]);
    assert_eq!(told.outcome, Outcome::Succeeded);
    let who = told.identity.unwrap();
    assert_eq!(who.role, "web_user");
    assert_eq!(who.hasura_role.as_deref(), Some("member"));
    assert_eq!(who.subject.as_deref(), Some("user-7"));
    assert_eq!(who.user_id.as_deref(), Some("7"));

    // A batch: a duplicate key, which is an error in a 200, and a query.
    let batch = json!([insert(1), {"query": "{ observe_graphql { id } }"}]);
    api.send("POST", path, &auth, batch).await;
    let told = api.take();
    assert_eq!(told.len(), 2, "{told:?}");
    assert_eq!(told[0].kind, OperationKind::Write);
    assert_eq!(told[0].outcome, Outcome::Failed);
    assert_eq!(told[0].status, Some(200));
    assert_eq!(told[1].kind, OperationKind::Read);
    assert_eq!(told[1].outcome, Outcome::Succeeded);

    // The admin secret, speaking as somebody.
    let admin = [
        ("x-hasura-admin-secret", ADMIN_SECRET),
        ("x-hasura-role", "member"),
        ("x-hasura-user-id", "12"),
    ];
    api.send("POST", path, &admin, insert(2)).await;
    let who = api.one().identity.unwrap();
    assert!(who.admin_secret);
    assert_eq!(who.role, "web_anon");
    assert_eq!(who.hasura_role.as_deref(), Some("member"));
    assert_eq!(who.user_id.as_deref(), Some("12"));

    // Headers that would say so without the secret say nothing.
    api.send("POST", path, &admin[1..], insert(3)).await;
    let who = api.one().identity.unwrap();
    assert!(!who.admin_secret);
    assert_eq!(who.hasura_role.as_deref(), Some("guest"));
    assert_eq!(who.user_id, None);

    let bad = [("authorization", "Bearer nope")];
    api.send("POST", path, &bad, insert(4)).await;
    let told = api.one();
    assert_eq!(told.identity, None);
    assert_eq!(told.kind, OperationKind::Write);
    assert_eq!(told.outcome, Outcome::Failed);
    api.drop().await;
}

/// Each operation over a WebSocket, long after the request that opened it was
/// answered.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn an_operation_over_a_websocket_is_told_of() {
    let api = Observed::new("observe_socket").await;
    let mut stream = open_socket(api.listen().await, &user()).await;
    assert!(api.take().is_empty(), "opening one is not an operation");

    for (id, outcome) in [("1", Outcome::Succeeded), ("2", Outcome::Failed)] {
        let query = "mutation M { insert_observe_socket_one(object: {id: 1}) { id } }";
        let subscribe = json!({"type": "subscribe", "id": id, "payload": {"query": query}});
        write_frame(&mut stream, &subscribe).await;
        while read_frame(&mut stream).await["type"] != "complete" {}
        let started = Instant::now();
        while api.told.lock().unwrap().is_empty() && started.elapsed() < Duration::from_secs(10) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let told = api.one();
        assert_eq!(told.transport, Transport::GraphQlWebSocket);
        assert_eq!(told.kind, OperationKind::Write);
        assert_eq!(told.name.as_deref(), Some("M"));
        assert_eq!(told.fields, ["insert_observe_socket_one"]);
        assert_eq!((told.outcome, told.status), (outcome, None));
        assert_eq!(told.request_id.as_deref(), Some("the-socket"));
        assert_eq!(told.identity.unwrap().subject.as_deref(), Some("user-7"));
    }
    api.drop().await;
}

/// A gate is asked about each operation over a WebSocket, and its refusal is
/// that operation's answer: the connection stays open.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_gate_refuses_an_operation_over_a_websocket() {
    let api = Observed::new("observe_socket_gate").await;
    let address = api.listen().await;
    let subscription = "subscription { observe_socket_gate { id } }";
    let query = "{ observe_socket_gate { id } }";
    let mutation = "mutation { insert_observe_socket_gate_one(object: {id: 1}) { id } }";
    let subscribe =
        |id: &str, query: &str| json!({"type": "subscribe", "id": id, "payload": {"query": query}});

    let suspended = bearer(json!({
        "role": "web_user", "exp": 4_000_000_000_u64,
        "https://hasura.io/jwt/claims": {
            "x-hasura-default-role": "suspended",
            "x-hasura-allowed-roles": ["suspended"],
        },
    }));
    let mut refused = open_socket(address, &suspended).await;
    // One after another on the one connection, which none of them closes.
    for (id, document) in [("1", subscription), ("2", mutation), ("3", query)] {
        write_frame(&mut refused, &subscribe(id, document)).await;
        assert_eq!(
            next_frame(&mut refused).await,
            json!({"type": "next", "id": id, "payload": {
                "data": null,
                "errors": [{"message": "this role is suspended",
                            "extensions": {"path": "$", "code": "suspended"}}],
            }}),
            "{document}"
        );
        assert_eq!(
            next_frame(&mut refused).await,
            json!({"type": "complete", "id": id}),
            "{document}"
        );
        let told = api.one();
        assert_eq!(told.transport, Transport::GraphQlWebSocket);
        assert_eq!((told.outcome, told.status), (Outcome::Failed, None));
        let who = told.identity.unwrap();
        assert_eq!(who.hasura_role.as_deref(), Some("suspended"));
    }

    // Another role is served, and finds that the mutation wrote nothing.
    let mut served = open_socket(address, &user()).await;
    for (id, document) in [("1", subscription), ("2", query)] {
        write_frame(&mut served, &subscribe(id, document)).await;
        let answer = next_frame(&mut served).await;
        assert_eq!(
            (&answer["type"], &answer["id"]),
            (&json!("next"), &json!(id))
        );
        assert_eq!(
            answer["payload"],
            json!({"data": {"observe_socket_gate": []}}),
            "{document}"
        );
    }
    api.drop().await;
}

/// A `graphql-transport-ws` connection, initialised with this token.
async fn open_socket(address: SocketAddr, token: &str) -> TcpStream {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let handshake = format!(
        "GET /v1/graphql/ws HTTP/1.1\r\nHost: {address}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: graphql-transport-ws\r\n\
         x-request-id: the-socket\r\n\r\n"
    );
    stream.write_all(handshake.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.unwrap());
    }
    let init = json!({"type": "connection_init",
                      "payload": {"headers": {"Authorization": token}}});
    write_frame(&mut stream, &init).await;
    assert_eq!(read_frame(&mut stream).await["type"], "connection_ack");
    stream
}

/// The next text frame, or a failure where none comes.
async fn next_frame(stream: &mut TcpStream) -> Value {
    tokio::time::timeout(Duration::from_secs(20), read_frame(stream))
        .await
        .expect("an answer over the socket")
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
