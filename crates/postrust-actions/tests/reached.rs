//! The roads to an action beside a request of its own: a batch, a WebSocket
//! and an enforced allowlist, each with who the caller is taken from a token
//! and not from the admin secret. And what a number is after both ways.
//!
//! Needs `DATABASE_URL` naming a superuser.
//!
//! ```text
//! cargo test --package postrust-actions --test reached -- --include-ignored
//! ```

#[path = "../../postrust-server/tests/socket/mod.rs"]
#[allow(dead_code)]
mod socket;
mod stub;

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use jsonwebtoken::{encode, EncodingKey, Header};
use postrust_actions::{sql, Action, Actions, InputType, ObjectType, ScalarType};
use postrust_core::AppConfig;
use postrust_server::{Builder, Host};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use socket::Socket;
use std::time::{Duration, Instant};
use tower::ServiceExt;

const SECRET: &str = "reallyreallyreallyreallyverysafe";
const LISTED: &str = "query Listed($n: numeric!) { ask(n: $n) { n } }";

/// More digits than a double has, and an end a careless one would drop.
const LONG: &str = "20000000000000000001.50";

/// The document and the allowlist reach the server through the environment, and
/// `action_log` is the whole database's.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn build(actions: Actions, allowlist: bool) -> Router {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    let me: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&pool)
        .await
        .unwrap();
    let script = format!(
        "{} DROP TABLE IF EXISTS public.actions_reached;
         CREATE TABLE public.actions_reached (id int PRIMARY KEY, n numeric);",
        sql::install_sql()
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(script))
        .execute(&pool)
        .await
        .unwrap();
    let document = json!({
        "tables": {"public.actions_reached": {"permissions": {
            "reader": {"select": {"columns": "*", "filter": {}}},
            "other": {"select": {"columns": "*", "filter": {}}}}}},
        "allowlist": [{"name": "listed", "query": LISTED}],
    });
    std::env::set_var("PGRST_GRAPHQL_METADATA", document.to_string());
    std::env::set_var("PGRST_GRAPHQL_ENABLE_ALLOWLIST", allowlist.to_string());
    let mut config = AppConfig::default();
    config.db_uri = url;
    config.db_anon_role = Some(me);
    config.jwt_secret = Some(SECRET.to_string());
    let app = Builder::new(config, Host::SERVER)
        .plugin(actions)
        .build()
        .await;
    std::env::remove_var("PGRST_GRAPHQL_METADATA");
    std::env::remove_var("PGRST_GRAPHQL_ENABLE_ALLOWLIST");
    app.unwrap().router
}

/// `ask`, `make` and, in the background, `later`, all answered by a handler
/// that gives back what it was given.
async fn echo(allowlist: bool) -> (Router, stub::Handler) {
    let handler = stub::start(|received| {
        let input = received.body["input"].to_string();
        (200, Vec::new(), input)
    })
    .await;
    let defined = |action: Action| {
        action
            .argument("n", "numeric!")
            .returns("Same!")
            .roles(["reader"])
    };
    let actions = Actions::new(
        [
            defined(Action::query("ask", &handler.url)),
            defined(Action::mutation("make", &handler.url)),
            defined(Action::asynchronous("later", &handler.url)),
            Action::mutation("nested", &handler.url)
                .argument("order", "OrderInput!")
                .returns("Order!")
                .roles(["reader"]),
        ],
        [
            ScalarType::of_tables("numeric").into(),
            ObjectType::new("Same").field("n", "numeric!").into(),
            InputType::new("OrderInput")
                .field("note", "String")
                .field("sizes", "[numeric!]")
                .into(),
            ObjectType::new("Order").field("order", "OrderOut!").into(),
            ObjectType::new("OrderOut")
                .field("note", "String")
                .field("sizes", "[numeric!]")
                .into(),
        ],
    )
    .unwrap();
    (build(actions, allowlist).await, handler)
}

fn bearer(role: &str) -> String {
    let claims = json!({"exp": 4_102_444_800_u64, "x-hasura-default-role": role,
        "x-hasura-allowed-roles": [role], "x-hasura-user-id": "7"});
    let key = EncodingKey::from_secret(SECRET.as_bytes());
    format!(
        "Bearer {}",
        encode(&Header::default(), &claims, &key).unwrap()
    )
}

/// As text too, since how a number was written is what some of this is about.
async fn send(app: &Router, role: &str, body: String) -> (Value, String) {
    let request = Request::post("/v1/graphql")
        .header("content-type", "application/json")
        .header("authorization", bearer(role))
        // Said by the client, and worth nothing.
        .header("x-hasura-user-id", "1")
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    (serde_json::from_str(&text).unwrap(), text)
}

async fn ask(app: &Router, role: &str, query: &str) -> (Value, String) {
    send(app, role, json!({ "query": query }).to_string()).await
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_number_keeps_its_digits_to_the_handler_and_back() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let (app, handler) = echo(false).await;

    let inline = json!({"query": format!("{{ ask(n: {LONG}) {{ n }} }}")}).to_string();
    let variable = format!(
        r#"{{"query": "mutation ($n: numeric!) {{ make(n: $n) {{ n }} }}", "variables": {{"n": {LONG}}}}}"#
    );
    let mut wrong = Vec::new();
    for (road, body) in [("inline", inline), ("variable", variable)] {
        let (answer, text) = send(&app, "reader", body).await;
        assert!(answer["errors"].is_null(), "{road}: {answer}");
        let sent = handler.only().text;
        for (what, text) in [("sent", &sent), ("answered", &text)] {
            if !text.contains(&format!(r#""n":{LONG}"#)) {
                wrong.push(format!("{road} {what}: {text}"));
            }
        }
    }

    let start = format!(
        r#"{{"query": "mutation ($n: numeric!) {{ later(n: $n) }}", "variables": {{"n": {LONG}}}}}"#
    );
    let (answer, _) = send(&app, "reader", start).await;
    let id = answer["data"]["later"]
        .as_str()
        .unwrap_or_else(|| panic!("{answer}"))
        .to_string();
    let since = Instant::now();
    let text = loop {
        let (answer, text) = ask(
            &app,
            "reader",
            &format!("{{ later(id: \"{id}\") {{ output {{ n }} errors }} }}"),
        )
        .await;
        if !answer["data"]["later"]["output"].is_null() {
            break text;
        }
        assert!(since.elapsed() < Duration::from_secs(30), "{answer}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let sent = handler.only().text;
    for (what, text) in [("sent", &sent), ("answered", &text)] {
        if !text.contains(&format!(r#""n":{LONG}"#)) {
            wrong.push(format!("later {what}: {text}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Left out, null and empty are three things, in a variable as in the query.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn an_input_object_arrives_as_it_was_given() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let (app, handler) = echo(false).await;
    for (given, literal) in [
        (json!({}), "{}"),
        (
            json!({"note": null, "sizes": []}),
            "{note: null, sizes: []}",
        ),
        (
            json!({"note": "", "sizes": [1, 2]}),
            r#"{note: "", sizes: [1, 2]}"#,
        ),
        // One where a list is asked for is a list of one, says GraphQL.
        (json!({"sizes": [3]}), "{sizes: 3}"),
    ] {
        let answer = "{ order { note sizes } }";
        let inline = json!({"query": format!("mutation {{ nested(order: {literal}) {answer} }}")});
        let variable = json!({"query": format!("mutation ($o: OrderInput!) {{ nested(order: $o) {answer} }}"),
            "variables": {"o": given}});
        for body in [inline, variable] {
            let (answer, _) = send(&app, "reader", body.to_string()).await;
            assert_eq!(
                handler.only().body["input"],
                json!({ "order": given }),
                "{body}"
            );
            let back = &answer["data"]["nested"]["order"];
            assert_eq!(back["note"], given["note"], "{answer}");
            assert_eq!(back["sizes"], given["sizes"], "{answer}");
        }
    }
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn no_road_to_an_action_goes_round_its_roles() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let (app, handler) = echo(false).await;
    let queries = [
        "{ ask(n: 1) { n } }",
        "mutation { make(n: 2) { n } }",
        "mutation { later(n: 3) }",
    ];
    let session = json!({"x-hasura-role": "reader", "x-hasura-user-id": "7"});

    // In a batch, each part is held to it and none stops another.
    let mut parts: Vec<Value> = queries[..2]
        .iter()
        .map(|query| json!({ "query": query }))
        .collect();
    parts.insert(1, json!({"query": "{ nothing_here }"}));
    let (answer, _) = send(&app, "reader", json!(parts).to_string()).await;
    assert_eq!(answer[0]["data"]["ask"]["n"], json!(1), "{answer}");
    assert!(answer[1]["errors"].is_array(), "{answer}");
    assert_eq!(answer[2]["data"]["make"]["n"], json!(2), "{answer}");
    let received = handler.received();
    assert_eq!(received.len(), 2);
    assert!(
        received
            .iter()
            .all(|call| call.body["session_variables"] == session),
        "{received:#?}"
    );

    let (answer, _) = send(&app, "other", json!(parts).to_string()).await;
    for part in answer.as_array().unwrap() {
        assert!(
            part["errors"].is_array() && part["data"]["ask"].is_null(),
            "{answer}"
        );
    }
    for query in queries {
        let (answer, _) = ask(&app, "other", query).await;
        assert!(answer["errors"].is_array(), "{query}: {answer}");
    }

    // And over a WebSocket, where the token came once.
    let address = socket::listen(&app).await;
    let mut other = Socket::ready(address, json!({"authorization": bearer("other")})).await;
    let mut reader = Socket::ready(address, json!({"authorization": bearer("reader")})).await;
    for query in queries {
        let answer = other.run("1", json!({ "query": query })).await;
        assert!(answer.to_string().contains("rror"), "{query}: {answer}");
    }
    assert_eq!(handler.received().len(), 0, "called for a role without it");
    let answer = reader.run("1", json!({ "query": queries[1] })).await;
    assert!(answer.to_string().contains(r#""n":2"#), "{answer}");
    assert_eq!(handler.only().body["session_variables"], session);
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn an_allowlist_holds_for_actions() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let (app, handler) = echo(true).await;
    let listed = json!({"query": LISTED, "variables": {"n": 1}});
    let (answer, _) = send(&app, "reader", listed.to_string()).await;
    assert_eq!(answer["data"]["ask"]["n"], json!(1), "{answer}");
    assert_eq!(handler.received().len(), 1);

    let refused = "query is not allowed";
    for query in [
        "{ ask(n: 1) { n } }",
        "mutation { make(n: 1) { n } }",
        "mutation { later(n: 1) }",
    ] {
        let (answer, _) = ask(&app, "reader", query).await;
        assert_eq!(answer["errors"][0]["message"], refused, "{query}: {answer}");
    }
    let (answer, _) = send(
        &app,
        "reader",
        json!([listed, {"query": "{ ask(n: 1) { n } }"}]).to_string(),
    )
    .await;
    assert_eq!(answer[1]["errors"][0]["message"], refused, "{answer}");
    // The listed part of the batch may have run, and nothing else.
    let received = handler.received();
    assert!(received.len() <= 1, "{received:#?}");
    let address = socket::listen(&app).await;
    let mut reader = Socket::ready(address, json!({"authorization": bearer("reader")})).await;
    let answer = reader
        .run("1", json!({"query": "mutation { make(n: 1) { n } }"}))
        .await;
    assert!(answer.to_string().contains(refused), "{answer}");
    assert_eq!(handler.received().len(), 0);
}
