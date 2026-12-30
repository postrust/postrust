//! Regression tests for the 2026-12-05 runtime security assessment and the
//! 2026-12-18 review that followed it.
//!
//! Each test asserts the secure behaviour. G3 is covered in
//! `graphql_tokens.rs`, P1 in `postrust-proxy`'s forwarder tests and S1 in
//! `build.rs`'s unit tests. S3 and S4 are in `postrust-auth`'s and
//! `postrust-proxy`'s unit tests, and P2 and P3 in the proxy's `data_plane.rs`.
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

/// A WebSocket opened with a short-lived token is closed when it expires, even
/// with nothing running on it (G4).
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

/// A server over a schema of the test's own, so that writes disturb nobody.
/// `authors` 1 and 2 belong to users 2 and 3; user 2 owns two notes and user 3
/// owns three, and `authors.rank` and `notes.score` sort them.
async fn scratch(name: &str, permissions: &str, host: Host) -> (Router, sqlx::PgPool) {
    scratch_as(name, permissions, host, false).await
}

/// The same, with `notes` partitioned where asked: an insert through a
/// partitioned table is one PostgreSQL returns no system column from.
async fn scratch_as(
    name: &str,
    permissions: &str,
    host: Host,
    partitioned: bool,
) -> (Router, sqlx::PgPool) {
    let pool = sqlx::PgPool::connect(&config().db_uri).await.unwrap();
    let ddl = r#"
        DROP SCHEMA IF EXISTS "$S" CASCADE;
        CREATE SCHEMA "$S";
        CREATE TABLE "$S".authors (id int PRIMARY KEY, tenant int NOT NULL, rank int NOT NULL);
        CREATE TABLE "$S".notes (
            id serial PRIMARY KEY, author_id int REFERENCES "$S".authors(id),
            owner int NOT NULL, slug text NOT NULL, body text NOT NULL DEFAULT '',
            score int NOT NULL DEFAULT 0,
            CONSTRAINT notes_slug_key UNIQUE (slug));
        INSERT INTO "$S".authors VALUES (1, 2, 20), (2, 3, 10);
        INSERT INTO "$S".notes (author_id, owner, slug, score) VALUES
            (1, 2, 'mine', 5), (2, 2, 'mine-2', 4),
            (2, 3, 'theirs', 100), (2, 3, 'theirs-2', 100), (1, 3, 'theirs-3', 1);
        GRANT USAGE ON SCHEMA "$S" TO web_user;
        GRANT ALL ON ALL TABLES IN SCHEMA "$S" TO web_user;
        GRANT ALL ON ALL SEQUENCES IN SCHEMA "$S" TO web_user;"#;
    // A unique constraint on a partitioned table has to hold the partition
    // key, so the key is the slug and `id` is left without one.
    let ddl = match partitioned {
        false => ddl.to_string(),
        true => ddl.replace("id serial PRIMARY KEY", "id serial").replace(
            "UNIQUE (slug));",
            r#"UNIQUE (slug)) PARTITION BY HASH (slug);
        CREATE TABLE "$S".notes_0 PARTITION OF "$S".notes FOR VALUES WITH (MODULUS 2, REMAINDER 0);
        CREATE TABLE "$S".notes_1 PARTITION OF "$S".notes FOR VALUES WITH (MODULUS 2, REMAINDER 1);"#,
        ),
    }
    .replace("$S", name);
    sqlx::raw_sql(sqlx::AssertSqlSafe(ddl))
        .execute(&pool)
        .await
        .unwrap();

    let _building = BUILDING.lock().await;
    std::env::set_var("PGRST_GRAPHQL_METADATA", permissions.replace("$S", name));
    let mut config = config();
    config.db_schemas = vec![name.to_string()];
    let router = build(config, host).await.expect("build").router;
    std::env::remove_var("PGRST_GRAPHQL_METADATA");
    (router, pool)
}

/// The permissions of role `user` on a scratch schema's two tables.
fn scratch_permissions(notes: Value) -> String {
    json!({"tables": {
        "$S.authors": {"name": "authors", "permissions": {"user": {
            "select": {"columns": "*", "filter": {"tenant": {"_eq": "X-Hasura-User-Id"}}},
        }}},
        "$S.notes": {"name": "notes", "permissions": {"user": notes}},
    }})
    .to_string()
}

fn own() -> Value {
    json!({"owner": {"_eq": "X-Hasura-User-Id"}})
}

/// With no permission document, a caller with a Hasura role is answered as its
/// database role, as one without is (G6).
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn g6_a_hasura_role_without_a_permission_document_is_not_refused() {
    let app = app(None, Host::LAMBDA).await;
    let answered = graphql(&app, Some(&hasura_token("2")), "{ orders { id } }").await;
    assert_eq!(order_ids(&answered), vec![1, 2, 3, 4, 5], "{answered}");
}

/// `update_x_many` reaches only the rows the update permission does (G9).
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn g9_update_many_is_narrowed_to_the_rows_the_role_may_update() {
    let permissions = scratch_permissions(json!({
        "select": {"columns": "*", "filter": {}},
        "update": {"columns": ["body"], "filter": own()},
    }));
    let (app, pool) = scratch("assess_g9", &permissions, Host::LAMBDA).await;
    let answered = graphql(
        &app,
        Some(&hasura_token("2")),
        r#"mutation { update_notes_many(updates: [
            {where: {slug: {_eq: "theirs"}}, _set: {body: "x"}},
            {where: {slug: {_eq: "mine"}}, _set: {body: "x"}},
            {where: {}, _set: {body: "y"}}
        ]) { affected_rows } }"#,
    )
    .await;
    let counts: Vec<i64> = answered["data"]["update_notes_many"]
        .as_array()
        .unwrap_or_else(|| panic!("{answered}"))
        .iter()
        .map(|entry| entry["affected_rows"].as_i64().unwrap())
        .collect();
    assert_eq!(counts, vec![0, 1, 2], "{answered}");
    let touched: i64 =
        sqlx::query_scalar("SELECT count(*) FROM assess_g9.notes WHERE owner = 3 AND body <> ''")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(touched, 0);
}

fn upsert(slug: &str, owner: i64) -> String {
    format!(
        r#"mutation {{ insert_notes(objects: [{{slug: "{slug}", owner: {owner}, body: "new"}}],
            on_conflict: {{constraint: notes_slug_key, update_columns: [body, owner]}})
            {{ affected_rows }} }}"#
    )
}

/// An upsert answers to the check of whichever write it turned out to be: the
/// update permission's where it overwrote a row, the insert permission's where
/// it added one (G11).
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn g11_an_upsert_is_checked_as_the_write_it_was() {
    let user = hasura_token("2");
    let written = |answer: &Value| answer["data"]["insert_notes"]["affected_rows"].as_i64();

    // Only the update is checked.
    let (app, _) = scratch(
        "assess_g11_update",
        &scratch_permissions(json!({
            "select": {"columns": "*", "filter": {}},
            "insert": {"columns": "*", "check": {}},
            "update": {"columns": "*", "filter": {}, "check": own()},
        })),
        Host::LAMBDA,
    )
    .await;
    let refused = graphql(&app, Some(&user), &upsert("mine", 3)).await;
    assert_eq!(code(&refused), Some("permission-error"), "{refused}");
    let updated = graphql(&app, Some(&user), &upsert("mine", 2)).await;
    assert_eq!(written(&updated), Some(1), "{updated}");
    let inserted = graphql(&app, Some(&user), &upsert("fresh", 3)).await;
    assert_eq!(written(&inserted), Some(1), "{inserted}");

    // Each is checked, differently.
    let (app, pool) = scratch(
        "assess_g11_both",
        &scratch_permissions(json!({
            "select": {"columns": "*", "filter": {}},
            "insert": {"columns": "*", "check": own()},
            "update": {"columns": "*", "filter": {}, "check": {"owner": {"_eq": 3}}},
        })),
        Host::LAMBDA,
    )
    .await;
    let refused = graphql(&app, Some(&user), &upsert("fresh", 3)).await;
    assert_eq!(code(&refused), Some("permission-error"), "{refused}");
    let inserted = graphql(&app, Some(&user), &upsert("fresh", 2)).await;
    assert_eq!(written(&inserted), Some(1), "{inserted}");
    let refused = graphql(&app, Some(&user), &upsert("theirs", 2)).await;
    assert_eq!(code(&refused), Some("permission-error"), "{refused}");
    let updated = graphql(&app, Some(&user), &upsert("theirs", 3)).await;
    assert_eq!(written(&updated), Some(1), "{updated}");

    // What was refused was not written.
    let fresh: i32 =
        sqlx::query_scalar("SELECT owner FROM assess_g11_both.notes WHERE slug = 'fresh'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(fresh, 2);
}

/// The same on a partitioned table, where `xmax` cannot be read to tell the
/// two writes apart: PostgreSQL 12 and later answer `cannot retrieve a system
/// column in this context` (G11).
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn g11_an_upsert_into_a_partitioned_table_is_checked_as_the_write_it_was() {
    let user = hasura_token("2");
    let written = |answer: &Value| answer["data"]["insert_notes"]["affected_rows"].as_i64();
    let (app, pool) = scratch_as(
        "assess_g11_partitioned",
        &scratch_permissions(json!({
            "select": {"columns": "*", "filter": {}},
            "insert": {"columns": "*", "check": own()},
            "update": {"columns": "*", "filter": {}, "check": {"owner": {"_eq": 3}}},
        })),
        Host::LAMBDA,
        true,
    )
    .await;
    let refused = graphql(&app, Some(&user), &upsert("fresh", 3)).await;
    assert_eq!(code(&refused), Some("permission-error"), "{refused}");
    let inserted = graphql(&app, Some(&user), &upsert("fresh", 2)).await;
    assert_eq!(written(&inserted), Some(1), "{inserted}");
    let refused = graphql(&app, Some(&user), &upsert("theirs", 2)).await;
    assert_eq!(code(&refused), Some("permission-error"), "{refused}");
    let updated = graphql(&app, Some(&user), &upsert("theirs", 3)).await;
    assert_eq!(written(&updated), Some(1), "{updated}");

    // One mutation, two upserts: the row the first overwrote does not make
    // the second, which adds one, answer to the update check.
    let both = r#"mutation { insert_notes(objects: [
            {slug: "theirs-2", owner: 3, body: "new"}, {slug: "fresh-2", owner: 2, body: "new"}],
            on_conflict: {constraint: notes_slug_key, update_columns: [body, owner]})
            { affected_rows } }"#;
    let answered = graphql(&app, Some(&user), both).await;
    assert_eq!(written(&answered), Some(2), "{answered}");

    let owners: Vec<(String, i32)> = sqlx::query_as(
        "SELECT slug, owner FROM assess_g11_partitioned.notes
         WHERE slug IN ('fresh', 'fresh-2', 'theirs') ORDER BY slug",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        owners,
        vec![
            ("fresh".to_string(), 2),
            ("fresh-2".to_string(), 2),
            ("theirs".to_string(), 3)
        ]
    );
}

fn ids(answer: &Value, root: &str) -> Vec<i64> {
    answer["data"][root]
        .as_array()
        .unwrap_or_else(|| panic!("no {root} in {answer}"))
        .iter()
        .map(|row| row["id"].as_i64().unwrap())
        .collect()
}

/// Counting, folding and sorting by related rows sees only the ones the caller
/// may read (G12).
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn g12_related_rows_the_caller_may_not_read_decide_nothing() {
    let user = hasura_token("2");
    // Every author is readable here; only the notes are narrowed.
    let permissions = json!({"tables": {
        "$S.authors": {"name": "authors", "permissions": {"user": {
            "select": {"columns": "*", "filter": {}, "allow_aggregations": true}}}},
        "$S.notes": {"name": "notes", "permissions": {"user": {
            "select": {"columns": "*", "filter": own(), "allow_aggregations": true}}}},
    }})
    .to_string();
    let (app, _) = scratch("assess_g12", &permissions, Host::LAMBDA).await;

    // Author 2 has three notes, one of them the caller's.
    let query = "{ authors(where: {notes_aggregate: {count: {predicate: {_gt: 1}}}}) { id } }";
    let answered = graphql(&app, Some(&user), query).await;
    assert_eq!(ids(&answered, "authors"), Vec::<i64>::new(), "{answered}");
    let query = "{ authors(where: {notes_aggregate: {count: {predicate: {_eq: 1}}}}, order_by: {id: asc}) { id } }";
    let answered = graphql(&app, Some(&user), query).await;
    assert_eq!(ids(&answered, "authors"), vec![1, 2], "{answered}");

    // By every note author 2 sorts first (score 100); by the caller's, last.
    // The filter and the limit bind parameters around the ordering's.
    for order in [
        "[{notes_aggregate: {max: {score: desc}}}]",
        "[{notes_aggregate: {sum: {score: desc_nulls_last}}}, {id: asc}]",
        "[{notes_aggregate: {count: desc}}, {id: asc}]",
    ] {
        let query = format!(
            "{{ authors(where: {{rank: {{_gt: 0}}}}, order_by: {order}, limit: 2) {{
                id notes(where: {{score: {{_gt: 0}}}}) {{ id }} }} }}"
        );
        let answered = graphql(&app, Some(&user), &query).await;
        assert_eq!(ids(&answered, "authors"), vec![1, 2], "{order}: {answered}");
    }
    // The aggregate root orders the same way, for its rows and its numbers.
    let query = "{ authors_aggregate(where: {rank: {_gt: 0}}, limit: 1,
        order_by: [{notes_aggregate: {max: {score: desc}}}]) { aggregate { max { id } } nodes { id } } }";
    let answered = graphql(&app, Some(&user), query).await;
    let root = &answered["data"]["authors_aggregate"];
    assert_eq!(root["aggregate"]["max"]["id"], 1, "{answered}");
    assert_eq!(root["nodes"][0]["id"], 1, "{answered}");
}

/// The same for the row a note points at, which a sort can ask about too.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn g12_a_parent_the_caller_may_not_read_decides_nothing() {
    let user = hasura_token("2");
    let permissions = scratch_permissions(json!({
        "select": {"columns": "*", "filter": own()},
    }));
    let (app, _) = scratch("assess_g12_parent", &permissions, Host::LAMBDA).await;

    // Note 2's author, which the caller may not read, has the lower rank: it
    // sorts as no author does, in either direction, nulls where asked.
    for (direction, expected) in [
        ("asc", vec![1, 2]),
        ("asc_nulls_last", vec![1, 2]),
        ("asc_nulls_first", vec![2, 1]),
        ("desc_nulls_first", vec![2, 1]),
        ("desc_nulls_last", vec![1, 2]),
    ] {
        let query = format!("{{ notes(order_by: [{{author: {{rank: {direction}}}}}]) {{ id }} }}");
        let answered = graphql(&app, Some(&user), &query).await;
        assert_eq!(ids(&answered, "notes"), expected, "{direction}: {answered}");
    }
}

/// Matching a write through a parent the caller may not read would say what
/// that parent holds.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn g12_a_write_is_not_matched_through_a_parent_the_caller_may_not_read() {
    let user = hasura_token("2");
    let permissions = scratch_permissions(json!({
        "select": {"columns": "*", "filter": {}},
        "insert": {"columns": "*", "check": {}},
        "update": {"columns": ["body"], "filter": {}},
        "delete": {"filter": {}},
    }));
    let (app, pool) = scratch("assess_g12_write", &permissions, Host::LAMBDA).await;
    for mutation in [
        r#"mutation { r: update_notes(where: {author: {rank: {_eq: 10}}}, _set: {body: "x"}) { affected_rows } }"#,
        "mutation { r: delete_notes(where: {author: {rank: {_eq: 10}}}) { affected_rows } }",
    ] {
        let answered = graphql(&app, Some(&user), mutation).await;
        assert_eq!(
            answered["data"]["r"]["affected_rows"], 0,
            "{mutation}: {answered}"
        );
    }
    let overwrite = r#"mutation { insert_notes(objects: [{slug: "theirs", owner: 2, body: "x"}],
        on_conflict: {constraint: notes_slug_key, update_columns: [body],
                      where: {author: {rank: {_eq: 10}}}}) { affected_rows } }"#;
    let answered = graphql(&app, Some(&user), overwrite).await;
    assert_eq!(
        answered["data"]["insert_notes"]["affected_rows"], 0,
        "{answered}"
    );

    // Control: through an author it may read, the write goes ahead.
    let answered = graphql(
        &app,
        Some(&user),
        r#"mutation { update_notes(where: {author: {rank: {_eq: 20}}}, _set: {body: "x"}) { affected_rows } }"#,
    )
    .await;
    assert_eq!(
        answered["data"]["update_notes"]["affected_rows"], 2,
        "{answered}"
    );
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM assess_g12_write.notes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 5);
}

/// The namespace's session variable is the one a permission compares with, not
/// a top-level claim of the same name (A2).
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a2_a_top_level_claim_does_not_replace_the_namespaced_one() {
    let app = app(Some(PERMISSIONS), Host::LAMBDA).await;
    let bearer = token(json!({
        "role": "web_user",
        "x-hasura-user-id": "2",
        "https://hasura.io/jwt/claims": {
            "x-hasura-default-role": "user",
            "x-hasura-user-id": "3",
        },
        "exp": now() + 3600,
    }));
    let answered = graphql(&app, Some(&bearer), "{ orders { id } }").await;
    assert_eq!(order_ids(&answered), vec![2], "{answered}");
}

/// A server told to verify with an empty secret does not start (S2).
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn s2_an_empty_jwt_secret_refuses_to_start() {
    let _building = BUILDING.lock().await;
    let mut config = config();
    config.jwt_secret = Some(String::new());
    let error = match build(config, Host::LAMBDA).await {
        Ok(_) => panic!("the server started with an empty JWT secret"),
        Err(error) => format!("{error:#}"),
    };
    assert!(error.contains("the JWT secret is empty"), "{error}");
}

/// The starter schema's `published_posts` names an author only to a caller who
/// may read that user (D3).
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn d3_the_starter_posts_view_hides_inactive_authors_from_anon() {
    let app = app(None, Host::LAMBDA).await;
    let pool = sqlx::PgPool::connect(&config().db_uri).await.unwrap();
    // User 5 is inactive, and has no post in the fixtures.
    sqlx::raw_sql(
        "DELETE FROM public.posts WHERE id = 90005;
         INSERT INTO public.posts (id, user_id, title, content, status)
         VALUES (90005, 5, 'd3', 'x', 'published')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let response = app
        .oneshot(
            Request::get(
                "/api/published_posts?select=id,author_name,author_email&id=in.(1,90005)&order=id",
            )
            .body(Body::empty())
            .unwrap(),
        )
        .await
        .unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    sqlx::raw_sql("DELETE FROM public.posts WHERE id = 90005")
        .execute(&pool)
        .await
        .unwrap();
    let rows: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        rows,
        json!([
            {"id": 1, "author_name": "Alice Johnson", "author_email": "alice@example.com"},
            {"id": 90005, "author_name": null, "author_email": null},
        ])
    );
}

/// Serve `app` on a port and open a WebSocket to it as `bearer`.
async fn connect(app: Router, bearer: &str) -> WebSocket {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    let mut ws = WebSocket::open(address, "graphql-transport-ws").await;
    ws.send(json!({"type": "connection_init", "payload": {"headers": {"Authorization": format!("Bearer {bearer}")}}}))
        .await;
    let ack = ws.next_text().await.expect("an answer to connection_init");
    assert_eq!(ack["type"], "connection_ack", "{ack}");
    ws
}

fn subscribe(id: &str, query: &str) -> Value {
    json!({"id": id, "type": "subscribe", "payload": {"query": query}})
}

/// The next message, or a failure rather than a hang.
async fn soon(ws: &mut WebSocket) -> Value {
    tokio::time::timeout(Duration::from_secs(8), ws.next_text())
        .await
        .expect("no message arrived")
        .expect("the connection closed instead")
}

/// A role with permissions may subscribe, and is sent only its own rows (F1).
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn f1_a_role_subscribes_to_the_rows_it_may_read() {
    let app = app(Some(PERMISSIONS), Host::SERVER).await;
    let mut ws = connect(app, &hasura_token("2")).await;
    ws.send(subscribe("1", "subscription { orders { id } }"))
        .await;
    let first = soon(&mut ws).await;
    assert_eq!(first["type"], "next", "{first}");
    assert_eq!(order_ids(&first["payload"]), vec![1], "{first}");

    // A table the role was not granted is not there to subscribe to.
    ws.send(subscribe("2", "subscription { users { id } }"))
        .await;
    let refused = soon(&mut ws).await;
    assert_eq!(refused["id"], "2", "{refused}");
    assert!(
        refused.to_string().contains("validation-failed"),
        "{refused}"
    );
}

/// And a role the document does not name has nothing to subscribe to.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn f1_a_role_with_no_permissions_subscribes_to_nothing() {
    let app = app(Some(PERMISSIONS), Host::SERVER).await;
    let stranger = token(json!({
        "role": "web_user", "x-hasura-default-role": "stranger", "exp": now() + 3600,
    }));
    let mut ws = connect(app, &stranger).await;
    ws.send(subscribe("1", "subscription { orders { id } }"))
        .await;
    let refused = soon(&mut ws).await;
    assert!(
        refused.to_string().contains("validation-failed"),
        "{refused}"
    );
    assert!(!refused.to_string().contains("\"orders\":["), "{refused}");
}

/// An open subscription is told the token expired, completes, and the
/// connection closes with 4401 (G4).
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn g4_a_subscription_stops_when_the_token_expires() {
    let app = app(None, Host::SERVER).await;
    let short = token(json!({"role": "web_user", "sub": "2", "exp": now() + 2}));
    let mut ws = connect(app, &short).await;
    ws.send(subscribe("1", "subscription { orders { id } }"))
        .await;
    let first = soon(&mut ws).await;
    assert!(first["payload"]["data"]["orders"].is_array(), "{first}");

    let last = soon(&mut ws).await;
    assert_eq!(last["type"], "next", "{last}");
    assert_eq!(code(&last["payload"]), Some("invalid-jwt"), "{last}");
    assert!(last.to_string().contains("JWT expired"), "{last}");
    let complete = soon(&mut ws).await;
    assert_eq!(complete["type"], "complete", "{complete}");
    let closed = tokio::time::timeout(Duration::from_secs(8), ws.until_close())
        .await
        .expect("the connection was not closed");
    assert_eq!(closed, Some(4401));
}

/// An operation sent in the moment between the token's expiry and the close is
/// refused (G4).
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn g4_an_operation_after_the_token_expires_is_refused() {
    let app = app(None, Host::SERVER).await;
    let exp = now() + 2;
    let short = token(json!({"role": "web_user", "sub": "2", "exp": exp}));
    let mut ws = connect(app, &short).await;
    // Valid up to and including `exp`; closed a second after it stops being.
    while now() <= exp {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    ws.send(subscribe("1", "{ orders { id } }")).await;
    let refused = soon(&mut ws).await;
    assert_eq!(code(&refused["payload"]), Some("invalid-jwt"), "{refused}");
    assert!(refused["payload"]["data"].is_null(), "{refused}");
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
