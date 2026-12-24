//! A plugin's field answered with a table's rows: `SchemaExtender::rows_field`.
//!
//! One test, in a file of its own, because the permission document reaches
//! `build` through the process environment. Needs `DATABASE_URL`:
//!
//! ```text
//! cargo test --package postrust-server --features graphql --test plugin_rows -- --ignored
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

const AUTHOR: &str = "plugin_rows_author";
const BOOK: &str = "plugin_rows_book";
const SECRET: &str = "plugin-rows-secret";

/// `shelf(owner: Int)`, an object that is not a table's, joined to two.
struct Shelves;

impl SchemaExtension for Shelves {
    fn name(&self) -> &str {
        "shelves"
    }

    fn extend(&self, _: Scope<'_>, schema: &mut SchemaExtender) -> Result<(), String> {
        // The shelf's owner, as the object the root field answered with.
        let key: RowsKey = Arc::new(|ctx| {
            Ok(ctx
                .parent_value
                .try_downcast_ref::<Value>()
                .ok()
                .map(|shelf| vec![shelf["owner"].clone()]))
        });
        let mut shelf = Object::new("Shelf").field(Field::new(
            "owner_id",
            TypeRef::named(TypeRef::INT),
            |ctx| {
                FieldFuture::new(async move {
                    let shelf = ctx.parent_value.try_downcast_ref::<Value>()?;
                    Ok(shelf["owner"].as_i64().map(FieldValue::value))
                })
            },
        ));
        let id = ["id".to_string()];
        let author_id = ["author_id".to_string()];
        for (table, name, rows, columns) in [
            (AUTHOR, "owner", Rows::One, &id[..]),
            (BOOK, "books", Rows::Many, &author_id[..]),
            (BOOK, "books_aggregate", Rows::Aggregate, &author_id[..]),
        ] {
            if let Some(field) =
                schema.rows_field("public", table, name, rows, columns, Arc::clone(&key))?
            {
                shelf = shelf.field(field);
            }
        }
        // On two columns: the book the owner wrote whose id is the owner's.
        let both: RowsKey = Arc::new(|ctx| {
            Ok(ctx
                .parent_value
                .try_downcast_ref::<Value>()
                .ok()
                .map(|shelf| vec![shelf["owner"].clone(), shelf["owner"].clone()]))
        });
        let columns = ["author_id".to_string(), "id".to_string()];
        if let Some(field) =
            schema.rows_field("public", BOOK, "namesake", Rows::One, &columns, both)?
        {
            shelf = shelf.field(field);
        }
        // A number joined to a column of text.
        let title = ["title".to_string()];
        if let Some(field) = schema.rows_field(
            "public",
            BOOK,
            "titled",
            Rows::Many,
            &title,
            Arc::clone(&key),
        )? {
            shelf = shelf.field(field);
        }
        schema.register(shelf);
        schema.query_field(
            RootField::new("shelf", TypeRef::named("Shelf"), |ctx| {
                FieldFuture::new(async move {
                    let owner = ctx.args.get("owner").and_then(|owner| owner.i64().ok());
                    Ok(Some(FieldValue::owned_any(json!({ "owner": owner }))))
                })
            })
            .with(|field| field.argument(InputValue::new("owner", TypeRef::named(TypeRef::INT)))),
        );
        // Many at once, for what is read for them together.
        schema.query_field(
            RootField::new("shelves", TypeRef::named_nn_list_nn("Shelf"), |ctx| {
                FieldFuture::new(async move {
                    let owners = ctx.args.try_get("owners")?.list()?;
                    let shelves: Vec<FieldValue> = owners
                        .iter()
                        .map(|owner| FieldValue::owned_any(json!({ "owner": owner.i64().ok() })))
                        .collect();
                    Ok(Some(FieldValue::list(shelves)))
                })
            })
            .with(|field| {
                field.argument(InputValue::new(
                    "owners",
                    TypeRef::named_list_nn(TypeRef::INT),
                ))
            }),
        );
        // The same below a mutation, which writes nothing itself.
        schema.mutation_field(
            RootField::new("touch_shelf", TypeRef::named("Shelf"), |ctx| {
                FieldFuture::new(async move {
                    let owner = ctx.args.get("owner").and_then(|owner| owner.i64().ok());
                    Ok(Some(FieldValue::owned_any(json!({ "owner": owner }))))
                })
            })
            .with(|field| field.argument(InputValue::new("owner", TypeRef::named(TypeRef::INT)))),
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

async fn ask(app: &Router, role: &str, query: &str) -> Value {
    let request = Request::post("/v1/graphql")
        .header("content-type", "application/json")
        .header("x-hasura-admin-secret", SECRET)
        .header("x-hasura-role", role)
        .header("x-hasura-user-id", "1")
        .body(Body::from(json!({ "query": query }).to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
#[ignore = "needs DATABASE_URL and writes to that database"]
async fn a_plugins_object_is_joined_to_a_tables_rows_as_the_caller_may_read_them() {
    let mut config = AppConfig::default();
    config.db_uri = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    // Small, so that a read that took a second connection beside a
    // mutation's would show.
    config.db_pool_size = 2;
    config.hasura_admin_secret = Some(SECRET.to_string());
    let pool = sqlx::PgPool::connect(&config.db_uri).await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TABLE IF EXISTS public.{BOOK}, public.{AUTHOR};
         CREATE TABLE public.{AUTHOR} (id int PRIMARY KEY, name text);
         CREATE TABLE public.{BOOK} (
             id int PRIMARY KEY,
             author_id int NOT NULL REFERENCES public.{AUTHOR},
             title text
         );
         INSERT INTO public.{AUTHOR} VALUES (1, 'ada'), (2, 'bob');
         INSERT INTO public.{BOOK} VALUES (1, 1, 'a'), (2, 1, 'b'), (3, 1, 'c'), (4, 2, 'd'), (5, 2, '1');"
    )))
    .execute(&pool)
    .await
    .unwrap();
    let me: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&pool)
        .await
        .unwrap();
    config.db_anon_role = Some(me);

    // `reader` reads only its own author row and the books below 3; `narrow`
    // reads books without the column they are joined on, and no authors.
    std::env::set_var(
        "PGRST_GRAPHQL_METADATA",
        json!({"tables": {
            format!("public.{AUTHOR}"): {"permissions": {"reader": {"select": {
                "columns": "*", "filter": {"id": {"_eq": "X-Hasura-User-Id"}}}}}},
            format!("public.{BOOK}"): {"permissions": {
                "reader": {"select": {"columns": "*", "filter": {"id": {"_lt": 3}}}},
                "counter": {"select": {"columns": "*", "filter": {"id": {"_lt": 5}},
                                       "allow_aggregations": true}},
                "narrow": {"select": {"columns": ["id", "title"], "filter": {}}}}}}})
        .to_string(),
    );
    let app = Builder::new(config, Host::LAMBDA)
        .plugin(Shelves)
        .build()
        .await
        .expect("build")
        .router;
    std::env::remove_var("PGRST_GRAPHQL_METADATA");

    // An administrator: the join, the table's own arguments on a list, and a
    // relationship of the table's beyond it.
    let author = AUTHOR;
    let answered = ask(
        &app,
        "admin",
        &format!(
            "{{ shelf(owner: 1) {{ owner_id owner {{ name }}
                all: books(order_by: {{id: desc}}) {{ id }}
                some: books(where: {{title: {{_neq: \"b\"}}}}, order_by: {{id: asc}}, limit: 1)
                    {{ title {author} {{ name }} }} }} }}"
        ),
    )
    .await;
    assert_eq!(
        answered["data"]["shelf"],
        json!({"owner_id": 1, "owner": {"name": "ada"},
            "all": [{"id": 3}, {"id": 2}, {"id": 1}],
            "some": [{"title": "a", author: {"name": "ada"}}]}),
        "{answered}"
    );

    // Every column of a join has to match: book 1 is author 1's, and book 2
    // is not author 2's.
    for (owner, namesake) in [(1, json!({"title": "a"})), (2, Value::Null)] {
        let answered = ask(
            &app,
            "admin",
            &format!("{{ shelf(owner: {owner}) {{ namesake {{ title }} }} }}"),
        )
        .await;
        assert_eq!(
            answered["data"]["shelf"]["namesake"], namesake,
            "{answered}"
        );
    }

    let answered = ask(&app, "admin", "{ shelf(owner: 1) { titled { id } } }").await;
    assert_eq!(
        answered["data"]["shelf"]["titled"],
        json!([{"id": 5}]),
        "{answered}"
    );

    // Joined to nothing: no such owner, and no owner at all, which does not
    // ask the table.
    for owner in ["(owner: 9)", ""] {
        let answered = ask(
            &app,
            "admin",
            &format!("{{ shelf{owner} {{ owner {{ name }} books {{ id }} }} }}"),
        )
        .await;
        assert_eq!(
            answered["data"]["shelf"],
            json!({"owner": null, "books": []}),
            "{answered}"
        );
    }

    // A role reads through the join what it may read of the table, and no
    // more: its row filter is one more condition, whatever it asks for.
    let query = |owner: i64, filter: &str| {
        format!(
            "{{ shelf(owner: {owner}) {{ owner {{ name }}
                books({filter}order_by: {{id: asc}}) {{ id }} }} }}"
        )
    };
    let answered = ask(&app, "reader", &query(1, "")).await;
    assert_eq!(
        answered["data"]["shelf"],
        json!({"owner": {"name": "ada"}, "books": [{"id": 1}, {"id": 2}]}),
        "{answered}"
    );
    let widened = "where: {_or: [{id: {_gte: 3}}, {author_id: {_eq: 2}}]}, ";
    let answered = ask(&app, "reader", &query(1, widened)).await;
    assert_eq!(answered["data"]["shelf"]["books"], json!([]), "{answered}");
    let answered = ask(&app, "reader", &query(2, "")).await;
    assert_eq!(
        answered["data"]["shelf"],
        json!({"owner": null, "books": []}),
        "{answered}"
    );

    // The objects of a list are read together, and each still has its own
    // rows: its own first two, where a limit is asked for, and none where its
    // key is null or matches nothing. The same key twice is the same rows.
    let together = "{ shelves(owners: [2, 1, null, 9, 1]) { owner_id owner { name }
        books(order_by: {id: desc}, limit: 2) { id }
        named: books(where: {title: {_in: [\"a\", \"d\"]}}) { title } } }";
    let answered = ask(&app, "admin", together).await;
    assert_eq!(
        answered["data"]["shelves"],
        json!([
            {"owner_id": 2, "owner": {"name": "bob"},
             "books": [{"id": 5}, {"id": 4}], "named": [{"title": "d"}]},
            {"owner_id": 1, "owner": {"name": "ada"},
             "books": [{"id": 3}, {"id": 2}], "named": [{"title": "a"}]},
            {"owner_id": null, "owner": null, "books": [], "named": []},
            {"owner_id": 9, "owner": null, "books": [], "named": []},
            {"owner_id": 1, "owner": {"name": "ada"},
             "books": [{"id": 3}, {"id": 2}], "named": [{"title": "a"}]},
        ]),
        "{answered}"
    );
    // And as a role may read them: its filter holds for every one.
    let answered = ask(
        &app,
        "reader",
        "{ shelves(owners: [1, 2]) { owner { name } books(order_by: {id: asc}) { id } } }",
    )
    .await;
    assert_eq!(
        answered["data"]["shelves"],
        json!([
            {"owner": {"name": "ada"}, "books": [{"id": 1}, {"id": 2}]},
            {"owner": null, "books": []},
        ]),
        "{answered}"
    );

    // Numbers about each one's rows, and the rows, in one statement apiece:
    // what is asked for holds for each, and a null key has no aggregate.
    let counted = "{ shelves(owners: [2, 1, null, 9]) { books_aggregate(where: {id: {_gt: 1}}) {
        aggregate { count max { id } } nodes { id } }
        first: books_aggregate(order_by: {id: asc}, limit: 1) { aggregate { count } nodes { id } } } }";
    let answered = ask(&app, "admin", counted).await;
    assert_eq!(
        answered["data"]["shelves"],
        json!([
            {"books_aggregate": {"aggregate": {"count": 2, "max": {"id": 5}},
                                 "nodes": [{"id": 4}, {"id": 5}]},
             "first": {"aggregate": {"count": 1}, "nodes": [{"id": 4}]}},
            {"books_aggregate": {"aggregate": {"count": 2, "max": {"id": 3}},
                                 "nodes": [{"id": 2}, {"id": 3}]},
             "first": {"aggregate": {"count": 1}, "nodes": [{"id": 1}]}},
            {"books_aggregate": null, "first": null},
            {"books_aggregate": {"aggregate": {"count": 0, "max": {"id": null}}, "nodes": []},
             "first": {"aggregate": {"count": 0}, "nodes": []}},
        ]),
        "{answered}"
    );
    // A role counts what it may read, where it may aggregate at all.
    let answered = ask(
        &app,
        "counter",
        "{ shelves(owners: [2, 1]) { books_aggregate { aggregate { count } } } }",
    )
    .await;
    assert_eq!(
        answered["data"]["shelves"],
        json!([
            {"books_aggregate": {"aggregate": {"count": 1}}},
            {"books_aggregate": {"aggregate": {"count": 3}}},
        ]),
        "{answered}"
    );
    let answered = ask(
        &app,
        "reader",
        "{ shelves(owners: [1]) { books_aggregate { aggregate { count } } } }",
    )
    .await;
    assert!(answered["data"].is_null(), "{answered}");
    assert!(
        answered["errors"].to_string().contains("books_aggregate"),
        "{answered}"
    );

    // Below a mutation the rows are read in its transaction: what was written
    // before in the operation is there, and gone again when it is undone.
    let wrote = |id: i64| {
        format!(
            "mutation {{
                insert_{BOOK}(objects: [{{id: {id}, author_id: 2, title: \"new\"}}]) {{ affected_rows }}
                touch_shelf(owner: 2) {{ books(order_by: {{id: asc}}) {{ id }} }} }}"
        )
    };
    let answered = ask(&app, "admin", &wrote(9)).await;
    assert_eq!(
        answered["data"]["touch_shelf"]["books"],
        json!([{"id": 4}, {"id": 5}, {"id": 9}]),
        "{answered}"
    );
    // A key that is taken: the write fails, and with it the operation.
    let answered = ask(&app, "admin", &wrote(1)).await;
    assert!(answered["errors"].is_array(), "{answered}");
    let answered = ask(&app, "admin", "{ shelf(owner: 2) { books { id } } }").await;
    assert_eq!(
        answered["data"]["shelf"]["books"].as_array().map(Vec::len),
        Some(3),
        "{answered}"
    );

    // A role that cannot read the column of the join, or the table, has no
    // such field -- and keeps the rest of its schema.
    let answered = ask(&app, "narrow", "{ shelf(owner: 1) { owner_id } }").await;
    assert_eq!(
        answered["data"]["shelf"],
        json!({"owner_id": 1}),
        "{answered}"
    );
    for field in ["books { id }", "owner { name }"] {
        let answered = ask(
            &app,
            "narrow",
            &format!("{{ shelf(owner: 1) {{ {field} }} }}"),
        )
        .await;
        assert_eq!(
            answered.pointer("/errors/0/extensions/code"),
            Some(&json!("validation-failed")),
            "{field}: {answered}"
        );
    }

    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TABLE public.{BOOK}, public.{AUTHOR}"
    )))
    .execute(&pool)
    .await
    .unwrap();
}
