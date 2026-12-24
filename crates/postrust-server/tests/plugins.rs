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
