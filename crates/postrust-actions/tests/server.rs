//! The plugin in a built application, asked over its own routes: what only the
//! server can show, from reading metadata to the admin secret.
//!
//! Needs `DATABASE_URL` naming a role that may create a table. The one made
//! here is called `actions_notes`, and is dropped at the end of each test.
//!
//! ```text
//! cargo test --package postrust-actions --test server -- --include-ignored
//! ```

mod stub;

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use postrust_actions::{Action, Actions, CustomType, ObjectType, ScalarType, TableRelationship};
use postrust_core::AppConfig;
use postrust_server::{Builder, Host};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use std::sync::Once;
use tower::ServiceExt;

const SECRET: &str = "the admin secret";
const NOTES: &str = "actions_notes";

/// `reader` and `other` read all of the table, and `blind` not the column that
/// is a uuid. The document is an environment variable, so every test here
/// shares one.
const PERMISSIONS: &str = r#"{"tables": {"public.actions_notes": {"permissions": {
    "reader": {"select": {"columns": "*", "filter": {}}},
    "other": {"select": {"columns": "*", "filter": {}}},
    "blind": {"select": {"columns": ["id"], "filter": {}}}}}}}"#;

fn database_url() -> String {
    std::env::var("DATABASE_URL").expect("DATABASE_URL")
}

/// The table, for as long as a test uses it: the tests share it.
struct Notes {
    pool: sqlx::PgPool,
    _used: tokio::sync::MutexGuard<'static, ()>,
}

impl Notes {
    async fn make() -> Self {
        static USED: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let used = USED.lock().await;
        let pool = sqlx::PgPool::connect(&database_url()).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP TABLE IF EXISTS public.{NOTES};
             CREATE TABLE public.{NOTES} (id int PRIMARY KEY, token uuid);"
        )))
        .execute(&pool)
        .await
        .unwrap();
        Notes { pool, _used: used }
    }

    async fn count(&self) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM public.{NOTES}"
        )))
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn drop(self) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP TABLE public.{NOTES}")))
            .execute(&self.pool)
            .await
            .unwrap();
    }
}

async fn build(actions: Actions, adjust: impl FnOnce(&mut AppConfig)) -> anyhow::Result<Router> {
    static DOCUMENT: Once = Once::new();
    DOCUMENT.call_once(|| std::env::set_var("PGRST_GRAPHQL_METADATA", PERMISSIONS));

    let pool = sqlx::PgPool::connect(&database_url()).await?;
    let me: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&pool)
        .await?;
    pool.close().await;

    let mut config = AppConfig::default();
    config.db_uri = database_url();
    config.db_pool_size = 4;
    config.db_anon_role = Some(me);
    config.hasura_admin_secret = Some(SECRET.to_string());
    adjust(&mut config);
    let app = Builder::new(config, Host::LAMBDA)
        .plugin(actions)
        .build()
        .await?;
    Ok(app.router)
}

async fn send(app: &Router, headers: &[(&str, &str)], body: Value) -> Value {
    let mut request = Request::post("/v1/graphql").header("content-type", "application/json");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request.body(Body::from(body.to_string())).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

/// Ask as an administrator, or as the role an administrator asks to be.
async fn ask(app: &Router, role: Option<&str>, query: &str) -> Value {
    let mut headers = vec![
        ("x-hasura-admin-secret", SECRET),
        ("x-hasura-user-id", "42"),
        ("cookie", "session=1"),
    ];
    headers.extend(role.map(|role| ("x-hasura-role", role)));
    send(app, &headers, json!({ "query": query })).await
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn the_server_serves_the_actions_of_a_metadata_export() {
    let notes = Notes::make().await;
    let handler = stub::always(200, json!({"id": "7", "secret": 1})).await;
    let action = |name: &str, extra: Value| {
        let mut definition = json!({
            "handler": handler.url, "output_type": "Made!", "forward_client_headers": true,
            "arguments": [{"name": "name", "type": "String!"}]
        });
        let extra = extra.as_object().unwrap().clone();
        definition.as_object_mut().unwrap().extend(extra);
        json!({"name": name, "definition": definition, "permissions": [{"role": "reader"}]})
    };
    let metadata = json!({
        "version": 3,
        "sources": [],
        "actions": [
            action("make", json!({"type": "mutation"})),
            action("find", json!({"type": "query"})),
            action("change", json!({
                "handler": format!("{}/base", handler.url),
                "request_transform": {
                    "version": 2, "template_engine": "Kriti", "method": "PUT",
                    "url": "{{$base_url}}/{{escapeUri($body.input.name)}}",
                    "query_params": {"as": "{{$session_variables['x-hasura-user-id']}}"},
                    "body": {"action": "transform", "template": "{\"n\": {{$body.input.name}}}"}},
                "response_transform": {"version": 2, "body": {
                    "action": "transform", "template": "{\"id\": \"{{$response.status}}\"}"}}})),
        ],
        "custom_types": {"objects": [{
            "name": "Made", "fields": [{"name": "id", "type": "ID!"}]}]}
    });
    let read = Action::from_hasura_metadata(&metadata).unwrap();
    assert!(read.ignored.is_empty());
    let actions = Actions::new(read.actions, read.types).unwrap();
    let app = build(actions, |_| {}).await.unwrap();

    let query = "mutation { make(name: \"a\") { id __typename } }";
    let made = json!({"data": {"make": {"id": "7", "__typename": "Made"}}});
    for (role, known_as) in [(None, "admin"), (Some("reader"), "reader")] {
        assert_eq!(ask(&app, role, query).await, made);
        let received = handler.only();
        assert_eq!(
            received.body,
            json!({
                "action": {"name": "make"},
                "input": {"name": "a"},
                "session_variables": {"x-hasura-role": known_as, "x-hasura-user-id": "42"},
                "request_query": query,
            })
        );
        assert_eq!(received.headers["cookie"], "session=1");
        for (name, value) in &received.headers {
            assert!(!name.as_str().starts_with("x-hasura"), "{name} went out");
            assert!(value != SECRET, "the admin secret went out as {name}");
        }
    }
    let answer = ask(&app, Some("reader"), "{ find(name: \"a\") { id } }").await;
    assert_eq!(answer, json!({"data": {"find": {"id": "7"}}}));
    handler.received();

    for role in ["other", "nobody"] {
        let answer = ask(&app, Some(role), query).await;
        assert!(answer["errors"].is_array(), "{role}: {answer}");
        let types = ask(&app, Some(role), "{ __schema { types { name } } }").await;
        assert!(types["data"].is_object(), "{role}: {types}");
        assert!(!types.to_string().contains("Made"), "{role}: {types}");
    }
    assert!(handler.received().is_empty());

    let query = "mutation { change(name: \"a/b\") { id } }";
    let answer = ask(&app, Some("reader"), query).await;
    assert_eq!(answer, json!({"data": {"change": {"id": "200"}}}));
    let received = handler.only();
    assert_eq!(received.method, "PUT");
    assert_eq!(received.path, "/base/a%2Fb");
    assert_eq!(received.query.as_deref(), Some("as=42"));
    assert_eq!(received.body, json!({"n": "a/b"}));
    for (name, value) in &received.headers {
        assert!(value != SECRET, "the admin secret went out as {name}");
    }
    notes.drop().await;
}

/// Without the admin secret the headers are only what the client says.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_client_cannot_say_who_it_is() {
    let notes = Notes::make().await;
    let handler = stub::always(200, json!(1)).await;
    let action = |name: &str| Action::query(name, &handler.url).returns("Int");
    let actions = Actions::new(
        [
            action("open").roles(["reader"]).forward_client_headers(),
            action("closed"),
        ],
        [],
    )
    .unwrap();
    let app = build(actions, |config| {
        config.hasura_unauthorized_role = Some("reader".to_string());
    })
    .await
    .unwrap();
    let headers = [
        ("x-hasura-role", "admin"),
        ("x-hasura-user-id", "999"),
        ("x_hasura_user_id", "999"),
    ];
    let answer = send(&app, &headers, json!({"query": "{ open }"})).await;
    assert_eq!(answer, json!({"data": {"open": 1}}));
    let received = handler.only();
    assert_eq!(
        received.body["session_variables"],
        json!({"x-hasura-role": "reader"})
    );
    assert!(!format!("{:?}", received.headers).contains("999"));
    let answer = send(&app, &headers, json!({"query": "{ closed }"})).await;
    assert!(answer["errors"].is_array(), "{answer}");
    assert!(handler.received().is_empty());
    notes.drop().await;
}

/// The message arrives as it is, and so do the handler's `extensions`: a
/// code of its own, and whatever it put beside it.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_refusal_reaches_the_client_and_undoes_the_write_before_it() {
    let notes = Notes::make().await;
    let handler = stub::always(
        400,
        json!({"message": "no more", "extensions": {"code": "out-of-stock", "left": 0}}),
    )
    .await;
    let actions = Actions::new([Action::mutation("take", &handler.url).returns("Int")], []);
    let app = build(actions.unwrap(), |_| {}).await.unwrap();
    let insert = format!("insert_{NOTES}(objects: [{{id: 1}}]) {{ affected_rows }}");
    let answer = ask(&app, None, &format!("mutation {{ {insert} take }}")).await;
    assert_eq!(
        answer,
        json!({"errors": [{"message": "no more", "extensions": {
            "code": "out-of-stock", "left": 0, "path": "$.selectionSet.take"}}]})
    );
    assert_eq!(handler.received().len(), 1);
    assert_eq!(notes.count().await, 0, "the write stayed");
    notes.drop().await;
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_name_a_table_has_stops_the_start() {
    let notes = Notes::make().await;
    let field = Actions::new(
        [Action::query(NOTES, "http://localhost").returns("Int")],
        [],
    );
    let ty: CustomType = ObjectType::new(NOTES).field("a", "Int").into();
    let ty = Actions::new(
        [Action::query("a", "http://localhost").returns(NOTES)],
        [ty],
    );
    for actions in [field, ty] {
        let refused = build(actions.unwrap(), |_| {}).await.err().unwrap();
        let refused = format!("{refused:#}");
        assert!(refused.contains("actions ("), "{refused}");
        assert!(refused.contains(NOTES), "{refused}");
    }
    notes.drop().await;
}

/// A role with no column of the type still has the scalar, and its schema.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_scalar_of_the_tables_is_there_for_a_role_with_no_such_column() {
    let notes = Notes::make().await;
    let handler = stub::always(200, json!(1)).await;
    let action = Action::query("by_token", &handler.url)
        .argument("token", "uuid!")
        .returns("Int")
        .roles(["reader", "blind"]);
    let actions = Actions::new([action], [ScalarType::of_tables("uuid").into()]).unwrap();
    let app = build(actions, |_| {}).await.unwrap();
    let query = "{ by_token(token: \"a\") }";
    let answer = json!({"data": {"by_token": 1}});
    assert_eq!(ask(&app, None, query).await, answer);
    assert_eq!(ask(&app, Some("reader"), query).await, answer);
    assert_eq!(ask(&app, Some("blind"), query).await, answer);
    assert_eq!(handler.received().len(), 3);
    notes.drop().await;
}

/// An action's answer is joined to a table, as whoever asks may read it. Read
/// from metadata, as Hasura writes it.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn an_answer_is_joined_to_the_rows_of_a_table() {
    let notes = Notes::make().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO public.{NOTES} (id) VALUES (1), (2), (3)"
    )))
    .execute(&notes.pool)
    .await
    .unwrap();
    let handler = stub::always(200, json!({"note_id": 2, "none": null})).await;
    let read = Action::from_hasura_metadata(&json!({
        "actions": [{"name": "pick", "definition": {
            "type": "query", "handler": handler.url, "output_type": "Pick"},
            "permissions": [{"role": "reader"}, {"role": "blind"}]}],
        "custom_types": {"objects": [{"name": "Pick",
            "fields": [{"name": "note_id", "type": "Int"}, {"name": "none", "type": "Int"}],
            "relationships": [
                {"name": "note", "type": "object", "remote_table": NOTES,
                 "field_mapping": {"note_id": "id"}},
                {"name": "notes", "type": "array",
                 "remote_table": {"schema": "public", "name": NOTES},
                 "field_mapping": {"note_id": "id"}},
                {"name": "missing", "type": "object", "remote_table": NOTES,
                 "field_mapping": {"none": "id"}},
                {"name": "by_token", "type": "array", "remote_table": NOTES,
                 "field_mapping": {"none": "token"}}]}]}
    }))
    .unwrap();
    assert!(read.ignored.is_empty(), "{:?}", read.ignored);
    let app = build(Actions::new(read.actions, read.types).unwrap(), |_| {})
        .await
        .unwrap();

    // The fields joined on need not be selected.
    let query = "{ pick { note { id } notes(where: {id: {_gt: 0}}) { id } missing { id } } }";
    let joined = json!({"data": {"pick": {
        "note": {"id": 2}, "notes": [{"id": 2}], "missing": null}}});
    assert_eq!(ask(&app, None, query).await, joined);
    assert_eq!(ask(&app, Some("reader"), query).await, joined);

    // A role that may not read a column has the joins that do not need it,
    // and not the one that does.
    let answer = ask(&app, Some("reader"), "{ pick { by_token { id } } }").await;
    assert_eq!(answer, json!({"data": {"pick": {"by_token": []}}}));
    let answer = ask(&app, Some("blind"), "{ pick { note_id note { id } } }").await;
    assert_eq!(
        answer,
        json!({"data": {"pick": {"note_id": 2, "note": {"id": 2}}}})
    );
    let answer = ask(&app, Some("blind"), "{ pick { by_token { id } } }").await;
    assert_eq!(
        answer["errors"][0]["extensions"]["code"],
        json!("validation-failed"),
        "{answer}"
    );

    // A relationship nobody could be answered stops the start.
    let wrong: CustomType = ObjectType::new("Pick")
        .field("note_id", "Int")
        .relationship(TableRelationship::object("note", "public", NOTES).on("note_id", "nope"))
        .into();
    let actions = Actions::new(
        [Action::query("pick", &handler.url).returns("Pick")],
        [wrong],
    );
    let refused = build(actions.unwrap(), |_| {}).await.err().unwrap();
    assert!(format!("{refused:#}").contains("nope"), "{refused:#}");
    notes.drop().await;
}

/// A handler's cookies are the client's, when the operation succeeded.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_handlers_cookies_reach_the_client() {
    let notes = Notes::make().await;
    let handler = stub::start(
        |received| match received.body["input"]["ok"] == json!(true) {
            true => (
                200,
                vec![
                    ("set-cookie", "a=1; HttpOnly".to_string()),
                    ("set-cookie", "b=2".to_string()),
                    ("x-other", "not passed on".to_string()),
                ],
                json!({"id": "7"}).to_string(),
            ),
            false => (
                400,
                vec![("set-cookie", "c=3".to_string())],
                json!({"message": "no"}).to_string(),
            ),
        },
    )
    .await;
    let made: CustomType = ObjectType::new("Made").field("id", "ID!").into();
    let action = Action::mutation("sign_in", &handler.url)
        .argument("ok", "Boolean")
        .returns("Made");
    let app = build(Actions::new([action], [made]).unwrap(), |_| {})
        .await
        .unwrap();
    let cookies = |query: &'static str| {
        let app = app.clone();
        async move {
            let request = Request::post("/v1/graphql")
                .header("content-type", "application/json")
                .header("x-hasura-admin-secret", SECRET)
                .body(Body::from(json!({ "query": query }).to_string()))
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            assert!(response.headers().get("x-other").is_none());
            let set: Vec<String> = response
                .headers()
                .get_all("set-cookie")
                .iter()
                .map(|value| value.to_str().unwrap().to_string())
                .collect();
            set
        }
    };
    assert_eq!(
        cookies("mutation { sign_in(ok: true) { id } }").await,
        ["a=1; HttpOnly", "b=2"]
    );
    // Refused by the handler, and failed beside one that succeeded.
    assert!(cookies("mutation { sign_in(ok: false) { id } }")
        .await
        .is_empty());
    let both = "mutation { a: sign_in(ok: true) { id } b: sign_in(ok: false) { id } }";
    assert!(cookies(both).await.is_empty());
    notes.drop().await;
}
