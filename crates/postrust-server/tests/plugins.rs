//! Plugins, added with `Builder::plugin`.
//!
//! What `build` refuses about a set of plugins is refused before anything is
//! connected to, so none of these needs a database: the configuration names
//! one that does not exist, and a test that reached it would fail on that
//! rather than on what it asserts.

use axum::routing::get;
use axum::Router;
use postrust_core::AppConfig;
use postrust_server::plugin::{BackgroundTask, Plugin, PluginContext};
use postrust_server::{AppState, Builder, Host};
use std::sync::Arc;

fn config() -> AppConfig {
    let mut config = AppConfig::default();
    config.db_uri = "postgres://nobody@127.0.0.1:1/nowhere".to_string();
    config
}

struct Routes(&'static str, &'static str);

impl Plugin for Routes {
    fn name(&self) -> &'static str {
        self.0
    }
    fn routes(&self) -> Option<(String, Router<Arc<AppState>>)> {
        Some((
            self.1.to_string(),
            Router::new().route("/", get(|| async { "ok" })),
        ))
    }
}

struct Worker;

impl Plugin for Worker {
    fn name(&self) -> &'static str {
        "worker"
    }
    fn requires_background(&self) -> bool {
        true
    }
    fn background(&self, _ctx: PluginContext) -> Option<BackgroundTask> {
        Some(Box::pin(std::future::pending()))
    }
}

async fn refusal(builder: Builder) -> String {
    match builder.build().await {
        Ok(_) => panic!("built, and should have been refused"),
        Err(e) => e.to_string(),
    }
}

#[tokio::test]
async fn two_plugins_of_one_name_are_refused() {
    let builder = Builder::new(config(), Host::SERVER)
        .plugin(Routes("same", "/a"))
        .plugin(Routes("same", "/b"));
    let message = refusal(builder).await;
    assert!(message.contains("added twice"), "{message}");
}

#[tokio::test]
async fn a_plugin_needing_background_work_is_refused_on_lambda() {
    let message = refusal(Builder::new(config(), Host::LAMBDA).plugin(Worker)).await;
    assert!(message.contains("\"worker\""), "{message}");
    assert!(message.contains("background"), "{message}");
}

#[tokio::test]
async fn a_plugin_route_on_a_reserved_prefix_is_refused() {
    let builder = Builder::new(config(), Host::SERVER).plugin(Routes("graph", "/v1/graphql"));
    let message = refusal(builder).await;
    assert!(message.contains("overlaps /v1/graphql"), "{message}");
}

#[tokio::test]
async fn a_plugin_route_overlapping_a_nest_is_refused() {
    let nested: Router<Arc<AppState>> = Router::new().route("/", get(|| async { "mine" }));
    let builder = Builder::new(config(), Host::SERVER)
        .nest("/hooks", nested)
        .plugin(Routes("hooks", "/hooks/events"));
    let message = refusal(builder).await;
    assert!(message.contains("overlaps /hooks"), "{message}");
}

/// `init` runs once the database is connected, so a plugin that needs
/// something of it is refused at start-up, by name. Needs a database:
///
/// ```text
/// cargo test --package postrust-server --test plugins -- --include-ignored
/// ```
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_failing_init_stops_the_build_and_names_the_plugin() {
    struct Missing;

    impl Plugin for Missing {
        fn name(&self) -> &'static str {
            "missing"
        }
        fn init<'a>(&'a self, ctx: &'a PluginContext) -> postrust_server::plugin::Init<'a> {
            Box::pin(async move {
                sqlx::query("SELECT 1 FROM no_such_schema.no_such_table")
                    .execute(&ctx.state.pool)
                    .await?;
                Ok(())
            })
        }
    }

    let mut config = AppConfig::default();
    config.db_uri = std::env::var("DATABASE_URL").unwrap_or_else(|_| {
        "postgres://postgres:postgres@localhost:5432/postrust_test".to_string()
    });
    config.db_pool_size = 2;
    let message = refusal(Builder::new(config, Host::LAMBDA).plugin(Missing)).await;
    assert!(message.contains("plugin \"missing\""), "{message}");
    assert!(message.contains("no_such_schema"), "{message}");
}

/// A plugin's GraphQL field is served beside the tables', and answers. Needs
/// a database, as the test above does.
#[cfg(feature = "graphql")]
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_plugin_adds_a_graphql_field() {
    use postrust_server::graphql::async_graphql::dynamic::{FieldFuture, TypeRef};
    use postrust_server::graphql::async_graphql::Value;
    use postrust_server::graphql::{RootField, SchemaExtender, SchemaExtension, Scope};
    use tower::ServiceExt;

    struct Hello;

    impl SchemaExtension for Hello {
        fn name(&self) -> &str {
            "hello"
        }
        fn extend(&self, _: Scope<'_>, schema: &mut SchemaExtender) -> Result<(), String> {
            schema.query_field(RootField::new(
                "plugin_hello",
                TypeRef::named_nn(TypeRef::STRING),
                |_| FieldFuture::new(async { Ok(Some(Value::from("from a plugin"))) }),
            ));
            Ok(())
        }
    }

    impl Plugin for Hello {
        fn name(&self) -> &'static str {
            "hello"
        }
        fn graphql(&self) -> Option<Arc<dyn SchemaExtension>> {
            Some(Arc::new(Hello))
        }
    }

    let mut config = AppConfig::default();
    config.db_uri = std::env::var("DATABASE_URL").unwrap_or_else(|_| {
        "postgres://postgres:postgres@localhost:5432/postrust_test".to_string()
    });
    config.db_pool_size = 2;
    config.hasura_admin_secret = Some("plugins-test-secret".to_string());
    // A request with no token needs a role to run as. The one the test
    // connects as exists in whatever database this is pointed at.
    let pool = sqlx::PgPool::connect(&config.db_uri).await.unwrap();
    let me: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    config.db_anon_role = Some(me);
    let app = Builder::new(config, Host::LAMBDA)
        .plugin(Hello)
        .build()
        .await
        .unwrap_or_else(|e| panic!("the application builds: {e}"));

    let response = app
        .router
        .oneshot(
            axum::http::Request::post("/v1/graphql")
                .header("content-type", "application/json")
                .header("x-hasura-admin-secret", "plugins-test-secret")
                .body(axum::body::Body::from(r#"{"query": "{ plugin_hello }"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let answered: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        answered,
        serde_json::json!({"data": {"plugin_hello": "from a plugin"}}),
    );
}

/// A plugin whose field cannot be added stops the start, rather than leaving
/// a server that runs with no GraphQL schema and a line in the log.
#[cfg(feature = "graphql")]
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_plugin_field_that_cannot_be_added_stops_the_start() {
    use postrust_server::graphql::async_graphql::dynamic::{FieldFuture, TypeRef};
    use postrust_server::graphql::async_graphql::Value;
    use postrust_server::graphql::{RootField, SchemaExtender, SchemaExtension, Scope};

    struct Reserved;

    impl SchemaExtension for Reserved {
        fn name(&self) -> &str {
            "reserved"
        }
        fn extend(&self, _: Scope<'_>, schema: &mut SchemaExtender) -> Result<(), String> {
            schema.query_field(RootField::new(
                "__not_a_plugins_to_take",
                TypeRef::named_nn(TypeRef::STRING),
                |_| FieldFuture::new(async { Ok(Some(Value::from("never served"))) }),
            ));
            Ok(())
        }
    }

    impl Plugin for Reserved {
        fn name(&self) -> &'static str {
            "reserved"
        }
        fn graphql(&self) -> Option<Arc<dyn SchemaExtension>> {
            Some(Arc::new(Reserved))
        }
    }

    let mut config = AppConfig::default();
    config.db_uri = std::env::var("DATABASE_URL").unwrap_or_else(|_| {
        "postgres://postgres:postgres@localhost:5432/postrust_test".to_string()
    });
    config.db_pool_size = 2;
    let refused = match Builder::new(config, Host::LAMBDA)
        .plugin(Reserved)
        .build()
        .await
    {
        Ok(_) => panic!("built with a field no plugin may add"),
        Err(e) => e.to_string(),
    };
    assert!(refused.contains("plugins add"), "{refused}");
    assert!(refused.contains("__not_a_plugins_to_take"), "{refused}");
}

/// A plugin's field on a table's rows is answered wherever a row is: at the
/// root, by key, through a relationship, under an aggregate's `nodes`, and in
/// what a mutation returns -- from a column the request did not name.
#[cfg(feature = "graphql")]
#[tokio::test]
#[ignore = "needs DATABASE_URL and writes to that database"]
async fn a_plugin_adds_a_field_to_a_tables_rows() {
    use postrust_server::graphql::async_graphql::dynamic::{FieldFuture, TypeRef};
    use postrust_server::graphql::async_graphql::Value;
    use postrust_server::graphql::{SchemaExtender, SchemaExtension, Scope, TableField};
    use tower::ServiceExt;

    const AUTHOR: &str = "plugins_row_author";
    const BOOK: &str = "plugins_row_book";

    struct Shout;

    impl SchemaExtension for Shout {
        fn name(&self) -> &str {
            "shout"
        }
        fn extend(&self, _: Scope<'_>, schema: &mut SchemaExtender) -> Result<(), String> {
            schema.table_field(
                TableField::new(
                    "public",
                    AUTHOR,
                    "shout",
                    TypeRef::named(TypeRef::STRING),
                    |_, row| {
                        FieldFuture::new(async move {
                            Ok(row
                                .get("name")
                                .and_then(|name| name.as_str())
                                .map(|name| Value::from(name.to_uppercase())))
                        })
                    },
                )
                .requires(["name"]),
            );
            Ok(())
        }
    }

    impl Plugin for Shout {
        fn name(&self) -> &'static str {
            "shout"
        }
        fn graphql(&self) -> Option<Arc<dyn SchemaExtension>> {
            Some(Arc::new(Shout))
        }
    }

    let mut config = AppConfig::default();
    config.db_uri = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    config.db_pool_size = 2;
    config.hasura_admin_secret = Some("plugins-test-secret".to_string());
    let pool = sqlx::PgPool::connect(&config.db_uri).await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TABLE IF EXISTS public.{BOOK}, public.{AUTHOR};
         CREATE TABLE public.{AUTHOR} (id int PRIMARY KEY, name text);
         CREATE TABLE public.{BOOK} (
             id int PRIMARY KEY,
             author_id int NOT NULL REFERENCES public.{AUTHOR}
         );
         INSERT INTO public.{AUTHOR} VALUES (1, 'ada'), (2, NULL);
         INSERT INTO public.{BOOK} VALUES (1, 1);"
    )))
    .execute(&pool)
    .await
    .unwrap();
    let me: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&pool)
        .await
        .unwrap();
    config.db_anon_role = Some(me);

    let app = Builder::new(config, Host::LAMBDA)
        .plugin(Shout)
        .build()
        .await
        .unwrap_or_else(|e| panic!("the application builds: {e}"))
        .router;
    let ask = |query: String| {
        let app = app.clone();
        async move {
            let response = app
                .oneshot(
                    axum::http::Request::post("/v1/graphql")
                        .header("content-type", "application/json")
                        .header("x-hasura-admin-secret", "plugins-test-secret")
                        .body(axum::body::Body::from(
                            serde_json::json!({ "query": query }).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let answer: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert!(answer.get("errors").is_none(), "{query}: {answer}");
            answer["data"].clone()
        }
    };

    // At the root, without the column it is answered from being asked for,
    // and null where the resolver says so.
    let data = ask(format!("{{ {AUTHOR}(order_by: {{id: asc}}) {{ shout }} }}")).await;
    assert_eq!(
        data[AUTHOR],
        serde_json::json!([{"shout": "ADA"}, {"shout": null}])
    );
    let data = ask(format!("{{ {AUTHOR}_by_pk(id: 1) {{ id shout }} }}")).await;
    assert_eq!(
        data[format!("{AUTHOR}_by_pk")],
        serde_json::json!({"id": 1, "shout": "ADA"})
    );

    // Through whatever the relationship from a book to its author is called.
    let data = ask(format!(
        "{{ __type(name: \"{BOOK}\") {{ fields {{ name type {{ name ofType {{ name }} }} }} }} }}"
    ))
    .await;
    let relationship = data["__type"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["type"]["name"] == AUTHOR || field["type"]["ofType"]["name"] == AUTHOR)
        .unwrap_or_else(|| panic!("no relationship to the author in {data}"))["name"]
        .as_str()
        .unwrap()
        .to_string();
    let data = ask(format!("{{ {BOOK} {{ {relationship} {{ shout }} }} }}")).await;
    assert_eq!(data[BOOK][0][&relationship]["shout"], "ADA");

    // Under an aggregate's rows, which are built from what was asked for.
    let data = ask(format!(
        "{{ {AUTHOR}_aggregate(where: {{id: {{_eq: 1}}}}) {{ aggregate {{ count }} nodes {{ shout }} }} }}"
    ))
    .await;
    assert_eq!(
        data[format!("{AUTHOR}_aggregate")],
        serde_json::json!({"aggregate": {"count": 1}, "nodes": [{"shout": "ADA"}]})
    );

    // In what a write returns.
    let data = ask(format!(
        "mutation {{ insert_{AUTHOR}(objects: [{{id: 3, name: \"grace\"}}]) {{ returning {{ shout }} }} }}"
    ))
    .await;
    assert_eq!(
        data[format!("insert_{AUTHOR}")]["returning"],
        serde_json::json!([{"shout": "GRACE"}])
    );
    let data = ask(format!(
        "mutation {{ update_{AUTHOR}_by_pk(pk_columns: {{id: 3}}, _set: {{name: \"hopper\"}}) {{ shout }} }}"
    ))
    .await;
    assert_eq!(data[format!("update_{AUTHOR}_by_pk")]["shout"], "HOPPER");
    let data = ask(format!(
        "mutation {{ delete_{AUTHOR}(where: {{id: {{_eq: 3}}}}) {{ returning {{ shout }} }} }}"
    ))
    .await;
    assert_eq!(
        data[format!("delete_{AUTHOR}")]["returning"],
        serde_json::json!([{"shout": "HOPPER"}])
    );

    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TABLE public.{BOOK}, public.{AUTHOR}"
    )))
    .execute(&pool)
    .await
    .unwrap();
}
