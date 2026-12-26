//! `HASURA_GRAPHQL_JWT_SECRET`, and the database role from a claim in Hasura's
//! namespace, end to end: a token reaches REST as the right database role and
//! GraphQL as the right Hasura role, and both -- the database, and an observer
//! -- are told the same user.
//!
//! `DATABASE_URL` must name a role that can become `web_anon` and `web_user`,
//! on a database with `scripts/init-db.sql` and `scripts/test-fixtures.sql`
//! loaded (user 1 owns the draft post 5):
//!
//! ```text
//! cargo test --package postrust-server --features graphql --test hasura_jwt -- --ignored
//! ```

#![cfg(feature = "graphql")]

use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::{from_fn, Next};
use axum::routing::get;
use axum::{Json, Router};
use base64::Engine;
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use postrust_core::AppConfig;
use postrust_server::observe::{observe, Identity};
use postrust_server::{Builder, Host, User};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

const SECRET: &str = "a-secret-of-at-least-thirty-two-bytes!";
const NAMESPACE: &str = "https://hasura.io/jwt/claims";
const DEFAULT_ROLE_PATH: &str = r#"."https://hasura.io/jwt/claims"."x-hasura-default-role""#;
const FAR: u64 = 4_000_000_000;

fn fixture(file: &str, name: &str, field: &str) -> Value {
    let all: Value = serde_json::from_str(match file {
        "pem" => include_str!("../../postrust-auth/tests/fixtures/pem.json"),
        _ => include_str!("../../postrust-auth/tests/fixtures/keys.json"),
    })
    .unwrap();
    all[name][field].clone()
}

fn rs256(name: &str, alg: Algorithm, claims: &Value) -> String {
    let der = base64::engine::general_purpose::STANDARD
        .decode(fixture("keys", name, "private_der").as_str().unwrap())
        .unwrap();
    encode(&Header::new(alg), claims, &EncodingKey::from_rsa_der(&der)).unwrap()
}

fn hs256(key: &[u8], claims: &Value) -> String {
    encode(&Header::default(), claims, &EncodingKey::from_secret(key)).unwrap()
}

/// What Nhost Auth puts in the namespace, of user 1.
fn user_claims() -> Value {
    json!({
        "x-hasura-default-role": "web_user",
        "x-hasura-allowed-roles": ["web_user", "me"],
        "x-hasura-user-id": "1",
        "x-hasura-user-is-anonymous": "false",
    })
}

fn nhost_token() -> Value {
    json!({"sub": "1", "iss": "hasura-auth", "exp": FAR, NAMESPACE: user_claims()})
}

/// The configuration a server with these variables, and no others, has.
fn config(vars: &[(&str, &str)]) -> AppConfig {
    let mut config = AppConfig::try_from_vars(vars.to_vec()).unwrap();
    config.db_uri = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    config.db_schemas = vec!["public".to_string()];
    config.db_anon_role = Some("web_anon".to_string());
    config.db_pool_size = 4;
    config
}

struct Api {
    router: Router,
    told: Arc<Mutex<Vec<Identity>>>,
}

impl Api {
    async fn new(vars: &[(&str, &str)]) -> Self {
        let told = Arc::new(Mutex::new(Vec::new()));
        let into = Arc::clone(&told);
        let router = Builder::new(config(vars), Host::SERVER)
            .nest(
                "/app",
                Router::new().route(
                    "/me",
                    get(|user: Option<User>| async move {
                        Json(match user {
                            Some(user) => {
                                json!({"role": user.role(), "anonymous": user.is_anonymous()})
                            }
                            None => Value::Null,
                        })
                    }),
                ),
            )
            .layer(from_fn(move |mut request: Request, next: Next| {
                let into = Arc::clone(&into);
                observe(request.extensions_mut(), move |operation| {
                    into.lock().unwrap().extend(operation.identity.clone());
                });
                next.run(request)
            }))
            .build()
            .await
            .unwrap_or_else(|e| panic!("the application builds: {e}"))
            .router;
        Api { router, told }
    }

    async fn with_secret(secret: Value) -> Self {
        Self::new(&[
            ("HASURA_GRAPHQL_JWT_SECRET", &secret.to_string()),
            ("PGRST_JWT_ROLE_CLAIM_KEY", DEFAULT_ROLE_PATH),
        ])
        .await
    }

    async fn send(&self, request: axum::http::Request<Body>) -> (StatusCode, String, Value) {
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let challenge = response
            .headers()
            .get("www-authenticate")
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
        (status, challenge, body)
    }

    async fn rest(&self, path: &str, headers: &[(&str, &str)]) -> (StatusCode, String, Value) {
        let mut request = axum::http::Request::get(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        self.send(request.body(Body::empty()).unwrap()).await
    }

    async fn drafts(&self, headers: &[(&str, &str)]) -> (StatusCode, String, Value) {
        self.rest("/api/posts?status=eq.draft&select=id&order=id", headers)
            .await
    }

    async fn graphql(&self, headers: &[(&str, &str)]) -> Value {
        let mut request =
            axum::http::Request::post("/v1/graphql").header("content-type", "application/json");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let query = json!({"query": r#"{ posts(where: {status: {_eq: "draft"}}) { id } }"#});
        self.send(request.body(Body::from(query.to_string())).unwrap())
            .await
            .2
    }

    fn told(&self) -> Identity {
        let mut told = std::mem::take(&mut *self.told.lock().unwrap());
        assert_eq!(told.len(), 1, "{told:?}");
        told.remove(0)
    }

    /// A request with these headers is user 1, as `web_user`, to REST, to
    /// GraphQL, to row level security under each, and to an observer of each.
    async fn is_user_1(&self, headers: &[(&str, &str)]) {
        let (status, _, body) = self.drafts(headers).await;
        assert_eq!((status, body), (StatusCode::OK, json!([{"id": 5}])));
        let rest = self.told();

        let body = self.graphql(headers).await;
        assert_eq!(body["data"]["posts"], json!([{"id": 5}]), "{body}");
        let graphql = self.told();

        for identity in [&rest, &graphql] {
            assert_eq!(identity.role, "web_user");
            assert_eq!(identity.user_id.as_deref(), Some("1"));
        }
        assert_eq!(graphql.hasura_role.as_deref(), Some("web_user"));

        // Asking for the other role it was issued, and for one it was not.
        let as_role = |role| [headers, &[("x-hasura-role", role)]].concat();
        self.graphql(&as_role("me")).await;
        assert_eq!(self.told().hasura_role.as_deref(), Some("me"));
        let body = self.graphql(&as_role("admin")).await;
        assert_eq!(code(&body), "access-denied", "{body}");
        self.told.lock().unwrap().clear();
    }

    /// Refused by both, with this code of PostgREST's and this of Hasura's.
    async fn refused(&self, headers: &[(&str, &str)], rest: &str, graphql: &str) -> String {
        let (status, challenge, body) = self.drafts(headers).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["code"], rest, "{body}");
        assert!(challenge.contains("invalid_token"), "{challenge}");

        let body = self.graphql(headers).await;
        assert_eq!(code(&body), graphql, "{body}");
        assert!(body.get("data").is_none_or(Value::is_null), "{body}");
        self.told.lock().unwrap().clear();
        body["errors"][0]["message"].as_str().unwrap().to_string()
    }
}

fn code(body: &Value) -> &str {
    body.pointer("/errors/0/extensions/code")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn bearer(token: &str) -> String {
    format!("Bearer {token}")
}

#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn an_nhost_token_is_the_same_user_to_rest_and_graphql() {
    let token = bearer(&hs256(SECRET.as_bytes(), &nhost_token()));
    let headers = [("authorization", token.as_str())];

    // With Nhost's own variable, `kid` and all.
    Api::with_secret(json!({"type": "HS256", "key": SECRET, "issuer": "hasura-auth", "kid": "k"}))
        .await
        .is_user_1(&headers)
        .await;
    // And with PostgREST's settings alone.
    Api::new(&[
        ("PGRST_JWT_SECRET", SECRET),
        ("PGRST_JWT_ROLE_CLAIM_KEY", DEFAULT_ROLE_PATH),
    ])
    .await
    .is_user_1(&headers)
    .await;
}

/// The claims as a string, and the keys at a URL.
#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn a_cognito_token_with_stringified_claims_and_fetched_keys() {
    let mut jwk = fixture("keys", "rsa_a", "jwk");
    jwk["alg"] = json!("RS256");
    let jwks = json!({ "keys": [jwk] });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/jwks.json", listener.local_addr().unwrap());
    let idp = Router::new().route("/jwks.json", get(|| async move { Json(jwks) }));
    tokio::spawn(async move { axum::serve(listener, idp).await.unwrap() });

    let api = Api::with_secret(
        json!({"type": "RS256", "jwk_url": url, "claims_format": "stringified_json"}),
    )
    .await;
    let (status, _, ready) = api.rest("/_/ready", &[]).await;
    assert_eq!((status, &ready["jwks"]), (StatusCode::OK, &json!(true)));

    let mut claims = json!({"sub": "1", "token_use": "id", "exp": FAR});
    claims[NAMESPACE] = json!(user_claims().to_string());
    let token = bearer(&rs256("rsa_a", Algorithm::RS256, &claims));
    api.is_user_1(&[("authorization", &token)]).await;

    claims[NAMESPACE] = json!("not json");
    let token = bearer(&rs256("rsa_a", Algorithm::RS256, &claims));
    let message = api
        .refused(
            &[("authorization", &token)],
            "PGRST303",
            "jwt-invalid-claims",
        )
        .await;
    assert!(
        message.starts_with("expecting stringified json"),
        "{message}"
    );
}

/// Keys that never loaded: not ready, saying which setting, and every token
/// refused.
#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn a_jwk_url_that_does_not_answer_fails_closed() {
    let reserved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/jwks", reserved.local_addr().unwrap());
    drop(reserved);
    let api = Api::with_secret(json!({ "jwk_url": url })).await;
    let (status, _, ready) = api.rest("/_/ready", &[]).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let message = ready["message"].as_str().unwrap();
    assert!(message.contains("HASURA_GRAPHQL_JWT_SECRET"), "{message}");
    let token = bearer(&rs256("rsa_a", Algorithm::RS256, &nhost_token()));
    api.refused(&[("authorization", &token)], "PGRST301", "invalid-jwt")
        .await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn a_claims_map_is_read_by_both() {
    let api = Api::with_secret(json!({"type": "HS256", "key": SECRET, "claims_map": {
        "x-hasura-allowed-roles": {"path": "$.realm.roles"},
        "x-hasura-default-role": {"path": "$.realm.roles[0]"},
        "x-hasura-user-id": {"path": "$.sub"},
    }}))
    .await;
    let token = |claims: Value| bearer(&hs256(SECRET.as_bytes(), &claims));
    let good = token(
        json!({"sub": "1", "exp": FAR, "realm": {"roles": ["web_user", "me"]},
        // Written by whoever, and read by nobody.
        "x-hasura-user-id": "2", NAMESPACE: {"x-hasura-default-role": "web_admin"}}),
    );
    api.is_user_1(&[("authorization", &good)]).await;

    let bad = token(json!({"exp": FAR, "realm": {"roles": ["web_user"]}}));
    let message = api
        .refused(&[("authorization", &bad)], "PGRST303", "jwt-invalid-claims")
        .await;
    assert_eq!(
        message,
        "JWT claim from claims_map, x-hasura-user-id not found"
    );
}

#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn a_pem_key_verifies_rs256_and_nothing_else() {
    let pem = fixture("pem", "rsa_a", "public");
    let api = Api::with_secret(json!({"type": "RS256", "key": pem})).await;
    let good = bearer(&rs256("rsa_a", Algorithm::RS256, &nhost_token()));
    api.is_user_1(&[("authorization", &good)]).await;

    let text = pem.as_str().unwrap().as_bytes();
    for forged in [
        hs256(text, &nhost_token()),
        rs256("rsa_a", Algorithm::RS512, &nhost_token()),
        rs256("rsa_b", Algorithm::RS256, &nhost_token()),
    ] {
        api.refused(
            &[("authorization", &bearer(&forged))],
            "PGRST301",
            "invalid-jwt",
        )
        .await;
    }
}

/// What Hasura refuses, in its words, on both sides.
#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn role_claims_out_of_shape_are_refused_by_both() {
    let api = Api::with_secret(json!({"type": "HS256", "key": SECRET})).await;
    for (name, value, code, message) in [
        (
            "x-hasura-allowed-roles",
            json!("[\"web_user\"]"),
            "jwt-invalid-claims",
            "expected Array, but encountered String",
        ),
        (
            "x-hasura-allowed-roles",
            json!(["me"]),
            "access-denied",
            "not in allowed roles",
        ),
        (
            "x-hasura-default-role",
            json!(1),
            "jwt-invalid-claims",
            "should be a single role name",
        ),
    ] {
        let mut claims = nhost_token();
        claims[NAMESPACE][name] = value;
        let token = bearer(&hs256(SECRET.as_bytes(), &claims));
        let said = api
            .refused(&[("authorization", &token)], "PGRST303", code)
            .await;
        assert!(said.contains(message), "{said}");
    }
    // A PostgREST token is not a Hasura one.
    let token = bearer(&hs256(
        SECRET.as_bytes(),
        &json!({"role": "web_user", "sub": "1"}),
    ));
    api.refused(
        &[("authorization", &token)],
        "PGRST303",
        "jwt-invalid-claims",
    )
    .await;
}

/// Without a Hasura JWT secret the token is served as it was, and a caller
/// refused a role over a list that is not one is told so.
#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn an_allowed_roles_string_is_named_when_it_costs_the_caller_a_role() {
    let api = Api::new(&[("PGRST_JWT_SECRET", SECRET)]).await;
    let mut claims = nhost_token();
    claims["role"] = json!("web_user");
    claims[NAMESPACE]["x-hasura-allowed-roles"] = json!("[\"web_user\", \"me\"]");
    let token = bearer(&hs256(SECRET.as_bytes(), &claims));
    let body = api.graphql(&[("authorization", &token)]).await;
    assert_eq!(body["data"]["posts"], json!([{"id": 5}]), "{body}");
    let body = api
        .graphql(&[("authorization", &token), ("x-hasura-role", "me")])
        .await;
    assert_eq!(code(&body), "jwt-invalid-claims", "{body}");
    let message = body["errors"][0]["message"].as_str().unwrap();
    assert!(message.contains("should be a list of roles"), "{message}");
}

#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn a_token_in_a_cookie_or_a_header_of_its_own() {
    let token = hs256(SECRET.as_bytes(), &nhost_token());
    let in_cookie = format!("theme=dark; jwt={token}");
    let authorization = bearer(&token);
    for (location, header, value) in [
        (
            json!({"type": "Cookie", "name": "jwt"}),
            "cookie",
            in_cookie.as_str(),
        ),
        (
            json!({"type": "CustomHeader", "name": "X-Token"}),
            "x-token",
            token.as_str(),
        ),
    ] {
        let api =
            Api::with_secret(json!({"type": "HS256", "key": SECRET, "header": location})).await;
        api.is_user_1(&[(header, value)]).await;
        assert_eq!(
            api.rest("/app/me", &[(header, value)]).await.2,
            json!({"role": "web_user", "anonymous": false})
        );
        // Nothing is read from `Authorization`: an anonymous request.
        let elsewhere = [("authorization", authorization.as_str())];
        assert_eq!(api.drafts(&elsewhere).await.2, json!([]));
        assert_eq!(api.rest("/app/me", &elsewhere).await.2, Value::Null);
        assert_eq!(api.graphql(&elsewhere).await["data"]["posts"], json!([]));
        api.told.lock().unwrap().clear();
        // Unreadable, and not anonymous.
        let broken = format!("{header}=x; jwt=nope");
        let broken = if header == "cookie" {
            broken.as_str()
        } else {
            "nope"
        };
        api.refused(&[(header, broken)], "PGRST301", "invalid-jwt")
            .await;
    }
    // Not configured, a cookie is not a credential.
    let api = Api::with_secret(json!({"type": "HS256", "key": SECRET})).await;
    assert_eq!(api.drafts(&[("cookie", &in_cookie)]).await.2, json!([]));
}

/// The status a WebSocket upgrade with these headers is answered with.
async fn upgrade(address: std::net::SocketAddr, headers: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    let request = format!(
        "GET /v1/graphql/ws HTTP/1.1\r\nHost: {address}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: graphql-ws\r\n{headers}\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut status = [0; 12];
    stream.read_exact(&mut status).await.unwrap();
    String::from_utf8_lossy(&status[9..]).to_string()
}

#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn another_sites_page_cannot_open_a_websocket_with_the_users_cookie() {
    let secret = json!({"type": "HS256", "key": SECRET,
        "header": {"type": "Cookie", "name": "jwt"}})
    .to_string();
    let cookie = format!(
        "Cookie: jwt={}\r\n",
        hs256(SECRET.as_bytes(), &nhost_token())
    );
    for origins in ["*", "https://app.example"] {
        let api = Api::new(&[
            ("HASURA_GRAPHQL_JWT_SECRET", &secret),
            ("PGRST_SERVER_CORS_ORIGINS", origins),
        ])
        .await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, api.router).await });

        let from = |origin: &str| format!("{cookie}Origin: {origin}\r\n");
        assert_eq!(upgrade(address, &from("https://evil.example")).await, "403");
        assert_eq!(upgrade(address, &from("null")).await, "403");
        assert_eq!(
            upgrade(address, &from(&format!("http://{address}"))).await,
            "101"
        );
        let listed = match origins {
            "*" => "403",
            _ => "101",
        };
        assert_eq!(upgrade(address, &from("https://app.example")).await, listed);
        // No browser, or no cookie to borrow.
        assert_eq!(upgrade(address, &cookie).await, "101");
        assert_eq!(
            upgrade(address, "Origin: https://evil.example\r\n").await,
            "101"
        );
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn audiences_skew_and_type_hold_on_both_sides() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let token = |aud: &str, exp: u64| {
        let mut claims = nhost_token();
        claims["aud"] = json!(aud);
        claims["exp"] = json!(exp);
        bearer(&hs256(SECRET.as_bytes(), &claims))
    };
    let both = [
        Api::with_secret(json!({"type": "HS256", "key": SECRET,
            "audience": ["web", "mobile"], "allowed_skew": 600}))
        .await,
        Api::new(&[
            ("PGRST_JWT_SECRET", SECRET),
            ("PGRST_JWT_ROLE_CLAIM_KEY", DEFAULT_ROLE_PATH),
            ("PGRST_JWT_AUD", r#"["web", "mobile"]"#),
            ("PGRST_JWT_ALLOWED_SKEW", "600"),
            ("PGRST_JWT_TYP", "jwt"),
        ])
        .await,
    ];
    for api in &both {
        for good in [token("web", FAR), token("mobile", now - 300)] {
            api.is_user_1(&[("authorization", &good)]).await;
        }
        for bad in [token("other", FAR), token("web", now - 700)] {
            api.refused(&[("authorization", &bad)], "PGRST303", "invalid-jwt")
                .await;
        }
    }
    let api = Api::new(&[
        ("PGRST_JWT_SECRET", SECRET),
        ("PGRST_JWT_TYP", "nhost-session+jwt"),
    ])
    .await;
    api.refused(
        &[("authorization", &token("web", FAR))],
        "PGRST303",
        "invalid-jwt",
    )
    .await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn a_list_of_secrets_serves_each_issuer_its_own() {
    let list = json!([
        {"type": "HS256", "key": SECRET, "issuer": "hasura-auth"},
        {"type": "RS256", "key": fixture("pem", "rsa_a", "certificate"), "issuer": "other",
         "claims_format": "stringified_json"},
    ])
    .to_string();
    let api = Api::new(&[
        ("HASURA_GRAPHQL_JWT_SECRETS", &list),
        ("PGRST_JWT_ROLE_CLAIM_KEY", DEFAULT_ROLE_PATH),
    ])
    .await;
    let first = bearer(&hs256(SECRET.as_bytes(), &nhost_token()));
    api.is_user_1(&[("authorization", &first)]).await;

    let mut claims = json!({"sub": "1", "iss": "other", "exp": FAR});
    claims[NAMESPACE] = json!(user_claims().to_string());
    let second = bearer(&rs256("rsa_a", Algorithm::RS256, &claims));
    api.is_user_1(&[("authorization", &second)]).await;

    // The first's key, saying it is the second's.
    let crossed = bearer(&hs256(SECRET.as_bytes(), &claims));
    api.refused(&[("authorization", &crossed)], "PGRST301", "invalid-jwt")
        .await;
}

/// No database: none of these gets as far as one.
#[tokio::test]
async fn settings_that_disagree_or_do_not_parse_stop_the_server_from_starting() {
    let secret = json!({"type": "HS256", "key": SECRET, "audience": ["a", "b"], "issuer": "i",
        "allowed_skew": 5})
    .to_string();
    let error = |vars: Vec<(&'static str, String)>| async move {
        let mut config = AppConfig::try_from_vars(vars).unwrap();
        // Refused at once, were it reached.
        config.db_uri = "postgres://nobody@127.0.0.1:1/none".into();
        config.db_pool_timeout = 1;
        match Builder::new(config, Host::LAMBDA).build().await {
            Ok(_) => panic!("built"),
            Err(e) => e.to_string(),
        }
    };
    for (setting, value) in [
        ("PGRST_JWT_SECRET", "another-secret-another-secret-xxxxxx"),
        ("PGRST_JWT_SECRET_IS_BASE64", "true"),
        ("PGRST_JWT_JWKS_URL", "https://idp.example/jwks"),
        ("PGRST_JWT_AUD", "a"),
        ("PGRST_JWT_ISS", "j"),
        ("PGRST_JWT_ALLOWED_SKEW", "6"),
    ] {
        let e = error(vec![
            ("HASURA_GRAPHQL_JWT_SECRET", secret.clone()),
            (setting, value.into()),
        ])
        .await;
        assert!(
            e.starts_with(setting) && e.contains("HASURA_GRAPHQL_JWT_SECRET"),
            "{setting}: {e}"
        );
        assert!(!e.contains(SECRET) && !e.contains("another-secret"), "{e}");
    }
    // Saying the same is not a disagreement: this one gets to the database.
    let e = error(vec![
        ("HASURA_GRAPHQL_JWT_SECRET", secret.clone()),
        ("PGRST_JWT_SECRET", SECRET.into()),
        ("PGRST_JWT_AUD", r#"["b", "a"]"#.into()),
        ("PGRST_JWT_ISS", "i".into()),
        ("PGRST_JWT_ALLOWED_SKEW", "5".into()),
    ])
    .await;
    assert!(!e.contains("JWT"), "{e}");

    let e = error(vec![("HASURA_GRAPHQL_JWT_SECRET", "hunter2".into())]).await;
    assert!(
        e.starts_with("HASURA_GRAPHQL_JWT_SECRET: ") && !e.contains("hunter2"),
        "{e}"
    );
    let e = error(vec![("PGRST_JWT_ROLE_CLAIM_KEY", ".roles[".into())]).await;
    assert!(e.starts_with("PGRST_JWT_ROLE_CLAIM_KEY: "), "{e}");
}
