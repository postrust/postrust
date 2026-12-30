//! Roles granted some of a table's columns, through the server: GraphQL as the
//! token's database role, a plugin's `rows_field`, and what REST makes of the
//! same grants.
//!
//! Needs `DATABASE_URL`, naming a superuser:
//!
//! ```text
//! cargo test --package postrust-server --features graphql --test column_grants -- --ignored
//! ```

#![cfg(feature = "graphql")]

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use postrust_core::AppConfig;
use postrust_server::graphql::async_graphql::dynamic::{
    Field, FieldFuture, FieldValue, InputValue, Object, TypeRef,
};
use postrust_server::graphql::{RootField, Rows, RowsKey, SchemaExtender, SchemaExtension, Scope};
use postrust_server::{Builder, Host, Plugin};
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

const JWT_SECRET: &str = "column-grants-secret-of-32-bytes!";
const ADMIN_SECRET: &str = "column-grants-admin";

/// `shelf`, joined to `cg_note` on a column every role here reads and on one
/// that none but the unrestricted schema may.
struct Shelves;

impl SchemaExtension for Shelves {
    fn name(&self) -> &str {
        "shelves"
    }

    fn extend(&self, _: Scope<'_>, schema: &mut SchemaExtender) -> Result<(), String> {
        let mut shelf = Object::new("Shelf").field(Field::new("id", TypeRef::named("Int"), |_| {
            FieldFuture::new(async { Ok(Some(FieldValue::value(1))) })
        }));
        for (name, rows, column, value) in [
            ("notes", Rows::Many, "id", json!(1)),
            ("notes_aggregate", Rows::Aggregate, "id", json!(1)),
            ("by_secret", Rows::Many, "secret", json!("s1")),
        ] {
            let key: RowsKey = Arc::new(move |_| Ok(Some(vec![value.clone()])));
            let on = [column.to_string()];
            if let Some(field) = schema.rows_field("public", "cg_note", name, rows, &on, key)? {
                shelf = shelf.field(field);
            }
        }
        schema.register(shelf);
        schema.query_field(
            RootField::new("shelf", TypeRef::named("Shelf"), |_| {
                FieldFuture::new(async { Ok(Some(FieldValue::owned_any(Value::Null))) })
            })
            .with(|field| field.argument(InputValue::new("n", TypeRef::named("Int")))),
        );
        Ok(())
    }
}

impl Plugin for Shelves {
    fn name(&self) -> &'static str {
        "shelves"
    }
    fn graphql(&self) -> Option<Arc<dyn SchemaExtension>> {
        Some(Arc::new(Shelves))
    }
}

fn token(role: &str) -> String {
    jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &json!({"role": role, "exp": 4102444800u64}),
        &jsonwebtoken::EncodingKey::from_secret(JWT_SECRET.as_bytes()),
    )
    .unwrap()
}

async fn send(app: &Router, request: axum::http::request::Builder, body: String) -> (u16, Value) {
    let request = request
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn graphql(app: &Router, role: &str, query: &str) -> Value {
    let request = Request::post("/v1/graphql");
    let request = match role {
        "admin" => request.header("x-hasura-admin-secret", ADMIN_SECRET),
        role => request.header("authorization", format!("Bearer {}", token(role))),
    };
    send(app, request, json!({ "query": query }).to_string())
        .await
        .1
}

async fn rest(app: &Router, role: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
    let request = Request::builder()
        .method(method)
        .uri(format!("/api/{path}"))
        .header("authorization", format!("Bearer {}", token(role)))
        .header("prefer", "return=representation");
    send(app, request, body.to_string()).await
}

#[tokio::test]
#[ignore = "needs DATABASE_URL and writes to that database"]
async fn a_role_granted_columns_is_served_them() {
    let mut config = AppConfig::default();
    config.db_uri = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    config.db_pool_size = 2;
    config.db_schemas = vec!["public".to_string()];
    config.jwt_secret = Some(JWT_SECRET.to_string());
    config.hasura_admin_secret = Some(ADMIN_SECRET.to_string());
    let pool = sqlx::PgPool::connect(&config.db_uri).await.unwrap();
    let me: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&pool)
        .await
        .unwrap();
    config.db_anon_role = Some(me);
    const CLEAN: &str = "DROP TABLE IF EXISTS public.cg_note;
         DO $$ BEGIN
             IF EXISTS (SELECT FROM pg_roles WHERE rolname = 'cg_server_writer') THEN
                 DROP OWNED BY cg_server_writer; DROP ROLE cg_server_writer;
             END IF;
         END $$;";
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "{CLEAN}
         CREATE ROLE cg_server_writer;
         CREATE TABLE public.cg_note (
             id int GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
             title text NOT NULL, secret text NOT NULL DEFAULT 's1');
         INSERT INTO public.cg_note (title) VALUES ('one'), ('two');
         GRANT USAGE ON SCHEMA public TO cg_server_writer;
         GRANT SELECT (id, title), INSERT (title), UPDATE (title)
             ON public.cg_note TO cg_server_writer;"
    )))
    .execute(&pool)
    .await
    .unwrap();

    let app = Builder::new(config, Host::LAMBDA)
        .plugin(Shelves)
        .build()
        .await
        .expect("build")
        .router;
    let writer = "cg_server_writer";

    let answered = graphql(
        &app,
        writer,
        "{ cg_note(order_by: {id: asc}) { id title } cg_note_aggregate { aggregate { count } } }",
    )
    .await;
    assert_eq!(
        answered["data"],
        json!({"cg_note": [{"id": 1, "title": "one"}, {"id": 2, "title": "two"}],
               "cg_note_aggregate": {"aggregate": {"count": 2}}}),
        "{answered}"
    );
    let answered = graphql(
        &app,
        writer,
        "mutation { insert_cg_note_one(object: {title: \"three\"}) { id title } }",
    )
    .await;
    assert_eq!(
        answered["data"]["insert_cg_note_one"],
        json!({"id": 3, "title": "three"}),
        "{answered}"
    );

    // The join reads the columns granted, and one on a column that is not is
    // no field at all: which rows it matched would be an answer about it.
    let answered = graphql(
        &app,
        writer,
        "{ shelf { notes { title } notes_aggregate { aggregate { count } nodes { title } } } }",
    )
    .await;
    assert_eq!(
        answered["data"]["shelf"],
        json!({"notes": [{"title": "one"}],
               "notes_aggregate": {"aggregate": {"count": 1}, "nodes": [{"title": "one"}]}}),
        "{answered}"
    );
    for query in [
        "{ cg_note { secret } }",
        "{ shelf { notes { secret } } }",
        "{ shelf { by_secret { id } } }",
        "mutation { insert_cg_note_one(object: {title: \"x\", secret: \"y\"}) { id } }",
    ] {
        let answered = graphql(&app, writer, query).await;
        let message = answered["errors"][0]["message"].as_str().unwrap_or("");
        assert!(message.contains("not found in type"), "{query}: {answered}");
        // An administrator's schema has them all.
        let answered = graphql(&app, "admin", query).await;
        assert!(answered.get("errors").is_none(), "{query}: {answered}");
    }

    // REST, under the same grants, names the columns it reads as `select` does,
    // in what a write answers with too; and without one it reads the row, which
    // this role may not. PostgREST does the same.
    for (method, path, body, status, answer) in [
        (
            "GET",
            "cg_note?id=eq.1&select=title",
            Value::Null,
            200,
            json!([{"title": "one"}]),
        ),
        ("GET", "cg_note?id=eq.1", Value::Null, 403, Value::Null),
        (
            "POST",
            "cg_note?select=title",
            json!({"title": "r"}),
            201,
            json!([{"title": "r"}]),
        ),
        (
            "PATCH",
            "cg_note?id=eq.1&select=id,title",
            json!({"title": "p"}),
            200,
            json!([{"id": 1, "title": "p"}]),
        ),
        (
            "PATCH",
            "cg_note?id=eq.1&select=id",
            json!({"secret": "p"}),
            403,
            Value::Null,
        ),
    ] {
        let (got, answered) = rest(&app, writer, method, path, body).await;
        assert_eq!(got, status, "{method} {path}: {answered}");
        if status < 300 {
            assert_eq!(answered, answer, "{method} {path}");
        }
    }

    sqlx::raw_sql(CLEAN).execute(&pool).await.unwrap();
}
