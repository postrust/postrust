//! `PGRST_GRAPHQL_HASURA_METADATA`: Hasura's metadata read at start-up.
//!
//! One test, in steps, because the setting is an environment variable and the
//! environment is the process's: two tests setting it would be setting it for
//! each other.
//!
//! Needs the `hasura-metadata` feature and `DATABASE_URL` naming a superuser
//! on a database this may create `hdb_catalog` in. There is no default: the
//! test writes to whatever it is pointed at.
//!
//! ```text
//! cargo test --package postrust-server --features hasura-metadata \
//!     --test hasura_metadata -- --include-ignored
//! ```
#![cfg(feature = "hasura-metadata")]

use postrust_core::AppConfig;
use postrust_server::{Builder, Host};
use sqlx::postgres::PgPoolOptions;

const VAR: &str = "PGRST_GRAPHQL_HASURA_METADATA";

fn fixture(name: &str) -> String {
    format!(
        "{}/../postrust-hasura-metadata/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    )
}

async fn start(database_url: &str) -> Result<(), String> {
    let mut config = AppConfig::default();
    config.db_uri = database_url.to_string();
    config.db_pool_size = 2;
    Builder::new(config, Host::LAMBDA)
        .build()
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tokio::test]
#[ignore = "needs DATABASE_URL and writes to that database"]
async fn metadata_is_read_or_the_server_does_not_start() {
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await
        .unwrap();
    sqlx::query("DROP SCHEMA IF EXISTS hdb_catalog CASCADE")
        .execute(&pool)
        .await
        .unwrap();
    std::env::remove_var("PGRST_GRAPHQL_METADATA");
    std::env::remove_var("PGRST_GRAPHQL_NAMES");

    // An export whose input check reads its address from the environment does
    // not start without it: the first write would otherwise be the first
    // anyone heard of it.
    std::env::set_var(VAR, fixture("export/permissions.yaml"));
    std::env::remove_var("VALIDATION_HOST");
    std::env::set_var("VALIDATION_KEY", "k");
    let refused = start(&database_url).await.unwrap_err();
    assert!(refused.contains("VALIDATION_HOST"), "{refused}");
    std::env::set_var("VALIDATION_HOST", "http://127.0.0.1:9");

    // An export and a directory both start.
    start(&database_url).await.expect("an export");
    std::env::set_var(VAR, fixture("directory"));
    start(&database_url).await.expect("a directory");

    // Beside the document it would replace, neither is chosen.
    std::env::set_var("PGRST_GRAPHQL_METADATA", "{}");
    let refused = start(&database_url).await.unwrap_err();
    assert!(refused.contains("both set"), "{refused}");
    std::env::remove_var("PGRST_GRAPHQL_METADATA");

    // A path to nothing is an error, not "no metadata".
    std::env::set_var(VAR, fixture("export/no-such-file.json"));
    let refused = start(&database_url).await.unwrap_err();
    assert!(refused.starts_with(VAR), "{refused}");

    // `database`, with no Hasura catalogue in it.
    std::env::set_var(VAR, "database");
    let refused = start(&database_url).await.unwrap_err();
    assert!(refused.contains("hdb_catalog"), "{refused}");

    // With one, as Hasura creates it, holding metadata that tracks nothing:
    // refused, because it would be served with no permission layer.
    sqlx::raw_sql(
        "CREATE SCHEMA hdb_catalog;
         CREATE TABLE hdb_catalog.hdb_metadata (
             id integer PRIMARY KEY,
             metadata json NOT NULL,
             resource_version integer NOT NULL DEFAULT 1 UNIQUE
         );
         INSERT INTO hdb_catalog.hdb_metadata (id, metadata)
         VALUES (1, '{\"version\": 3, \"sources\": []}');",
    )
    .execute(&pool)
    .await
    .unwrap();
    let refused = start(&database_url).await.unwrap_err();
    assert!(refused.contains("tracks no tables"), "{refused}");

    // And holding real metadata: started.
    let export = std::fs::read_to_string(fixture("export/names.json")).unwrap();
    sqlx::query("UPDATE hdb_catalog.hdb_metadata SET metadata = $1::json WHERE id = 1")
        .bind(&export)
        .execute(&pool)
        .await
        .unwrap();
    start(&database_url)
        .await
        .expect("metadata from the database");

    // Strict: metadata asking for something this server does not enforce
    // (here a key no Hasura has yet) is refused, and what it was is said.
    std::env::set_var(VAR, fixture("export/permissions.yaml"));
    std::env::set_var("PGRST_GRAPHQL_HASURA_METADATA_STRICT", "true");
    let refused = start(&database_url).await.unwrap_err();
    assert!(refused.contains("would not be enforced"), "{refused}");
    assert!(refused.contains("a_key_from_a_later_hasura"), "{refused}");
    std::env::remove_var("PGRST_GRAPHQL_HASURA_METADATA_STRICT");

    sqlx::query("DROP SCHEMA hdb_catalog CASCADE")
        .execute(&pool)
        .await
        .unwrap();

    reloaded(&database_url, &pool).await;
    tracked_only(&database_url, &pool).await;
    input_checks(&database_url, &pool).await;
    std::env::remove_var(VAR);

    // Tracked-only with nothing to say what is tracked is refused.
    std::env::set_var("PGRST_GRAPHQL_TRACKED_ONLY", "true");
    let refused = start(&database_url).await.unwrap_err();
    assert!(refused.contains("PGRST_GRAPHQL_TRACKED_ONLY"), "{refused}");
    std::env::remove_var("PGRST_GRAPHQL_TRACKED_ONLY");
}

/// With `PGRST_GRAPHQL_TRACKED_ONLY`, an administrator is served the tables
/// the metadata names and no others. Run after `reloaded`, which makes the role.
async fn tracked_only(database_url: &str, pool: &sqlx::PgPool) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TABLE IF EXISTS public.{PROBE}, public.{PROBE}_untracked;
         CREATE TABLE public.{PROBE} (id int PRIMARY KEY);
         CREATE TABLE public.{PROBE}_untracked (id int PRIMARY KEY);
         GRANT SELECT ON public.{PROBE}, public.{PROBE}_untracked TO {ROLE};"
    )))
    .execute(pool)
    .await
    .unwrap();

    let file = std::env::temp_dir().join(format!("{PROBE}-tracked-{}.json", std::process::id()));
    std::fs::write(&file, metadata(true)).unwrap();
    std::env::set_var(VAR, &file);

    let as_admin = |tracked: bool| async move {
        use tower::ServiceExt;
        match tracked {
            true => std::env::set_var("PGRST_GRAPHQL_TRACKED_ONLY", "true"),
            false => std::env::remove_var("PGRST_GRAPHQL_TRACKED_ONLY"),
        }
        let mut config = AppConfig::default();
        config.db_uri = database_url.to_string();
        config.db_pool_size = 2;
        config.hasura_admin_secret = Some(SECRET.to_string());
        config.db_anon_role = Some(ROLE.to_string());
        let app = Builder::new(config, Host::LAMBDA)
            .build()
            .await
            .expect("build")
            .router;
        let mut answers = Vec::new();
        for table in [PROBE.to_string(), format!("{PROBE}_untracked")] {
            let body = serde_json::json!({"query": format!("{{ {table} {{ id }} }}")});
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::post("/v1/graphql")
                        .header("content-type", "application/json")
                        .header("x-hasura-admin-secret", SECRET)
                        .body(axum::body::Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let answer: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            answers.push(answer.get("errors").is_none());
        }
        answers
    };

    assert_eq!(as_admin(false).await, [true, true]);
    assert_eq!(as_admin(true).await, [true, false]);
    let _ = std::fs::remove_file(&file);
    std::env::remove_var("PGRST_GRAPHQL_TRACKED_ONLY");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP TABLE public.{PROBE}, public.{PROBE}_untracked"
    )))
    .execute(pool)
    .await
    .unwrap();
}

/// What the stub webhook was sent: the path, the headers, and the body.
type Asked =
    std::sync::Arc<std::sync::Mutex<Vec<(String, axum::http::HeaderMap, serde_json::Value)>>>;

/// A webhook that refuses anything with the word `bad` in it, breaks on
/// `explode`, and accepts the rest.
async fn checker() -> (String, Asked) {
    let asked = Asked::default();
    let seen = asked.clone();
    let app = axum::Router::new().fallback(
        move |uri: axum::http::Uri, headers: axum::http::HeaderMap, body: String| {
            let seen = seen.clone();
            async move {
                let said = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                seen.lock()
                    .unwrap()
                    .push((uri.path().to_string(), headers, said));
                if body.contains("\"bad\"") {
                    (
                        axum::http::StatusCode::BAD_REQUEST,
                        r#"{"message": "no bad words"}"#.to_string(),
                    )
                } else if body.contains("\"explode\"") {
                    (
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        "a secret the client must not see".to_string(),
                    )
                } else {
                    (axum::http::StatusCode::OK, String::new())
                }
            }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (address, asked)
}

/// A permission's `validate_input` is asked before the write, told what
/// Hasura tells it, and obeyed. Run after `reloaded`, which makes the role.
async fn input_checks(database_url: &str, pool: &sqlx::PgPool) {
    use tower::ServiceExt;
    let post = format!("{PROBE}_post");
    let note = format!("{PROBE}_note");
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TABLE IF EXISTS public.{note}, public.{post};
         CREATE TABLE public.{post} (id int PRIMARY KEY, title text);
         CREATE TABLE public.{note} (
             id int PRIMARY KEY,
             post_id int REFERENCES public.{post},
             body text
         );
         GRANT ALL ON public.{post}, public.{note} TO {ROLE};"
    )))
    .execute(pool)
    .await
    .unwrap();

    let (address, asked) = checker().await;
    std::env::set_var("HASURA_METADATA_TEST_CHECKER", &address);
    std::env::set_var("HASURA_METADATA_TEST_KEY", "the-key");
    let check = |path: &str| {
        serde_json::json!({"type": "http", "definition": {
            "url": format!("{{{{HASURA_METADATA_TEST_CHECKER}}}}/{path}"),
            "headers": [{"name": "x-check-key", "value_from_env": "HASURA_METADATA_TEST_KEY"}],
            "forward_client_headers": true,
            "timeout": 5
        }})
    };
    let everything = serde_json::json!({"columns": "*", "filter": {}});
    let document = serde_json::json!({"version": 3, "sources": [{
        "name": "default", "kind": "postgres", "tables": [
            {
                "table": {"schema": "public", "name": post},
                "array_relationships": [{"name": "notes", "using": {
                    "foreign_key_constraint_on": {
                        "column": "post_id", "table": {"schema": "public", "name": note}
                    }
                }}],
                "select_permissions": [{"role": "user", "permission": everything}],
                "insert_permissions": [{"role": "user", "permission": {
                    "columns": "*", "check": {}, "validate_input": check("post")
                }}],
                "update_permissions": [{"role": "user", "permission": {
                    "columns": "*", "filter": {}, "validate_input": check("post-update")
                }}],
                "delete_permissions": [{"role": "user", "permission": {
                    "filter": {}, "validate_input": check("post-delete")
                }}]
            },
            {
                "table": {"schema": "public", "name": note},
                "select_permissions": [{"role": "user", "permission": everything}],
                "insert_permissions": [{"role": "user", "permission": {
                    "columns": "*", "check": {}, "validate_input": check("note")
                }}]
            }
        ]
    }]});
    let file = std::env::temp_dir().join(format!("{PROBE}-checks-{}.json", std::process::id()));
    std::fs::write(&file, document.to_string()).unwrap();
    std::env::set_var(VAR, &file);

    // A header read from a variable that is not set stops the start.
    std::env::remove_var("HASURA_METADATA_TEST_KEY");
    let refused = start(database_url).await.unwrap_err();
    assert!(refused.contains("HASURA_METADATA_TEST_KEY"), "{refused}");
    std::env::set_var("HASURA_METADATA_TEST_KEY", "the-key");

    let mut config = AppConfig::default();
    config.db_uri = database_url.to_string();
    config.db_pool_size = 2;
    config.hasura_admin_secret = Some(SECRET.to_string());
    config.db_anon_role = Some(ROLE.to_string());
    let app = Builder::new(config, Host::LAMBDA)
        .build()
        .await
        .expect("build")
        .router;
    let ask = |role: Option<&'static str>, query: String| {
        let app = app.clone();
        async move {
            let mut request = axum::http::Request::post("/v1/graphql")
                .header("content-type", "application/json")
                .header("x-hasura-admin-secret", SECRET)
                .header("x-request-source", "the-test");
            if let Some(role) = role {
                request = request
                    .header("x-hasura-role", role)
                    .header("x-hasura-user-id", "7");
            }
            let response = app
                .oneshot(
                    request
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
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        }
    };
    let user = |query: String| ask(Some("user"), query);
    let count = |table: String| async move {
        sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM public.{table}"
        )))
        .fetch_one(pool)
        .await
        .unwrap()
    };
    let taken = || std::mem::take(&mut *asked.lock().unwrap());

    // Accepted: the parent's webhook is sent the row as it was written, nested
    // rows and all, and the nested table's webhook its own rows.
    let answer = user(format!(
        "mutation {{ insert_{post}(objects: [{{id: 1, title: \"fine\", notes: {{data: [
            {{id: 1, body: \"a\"}}, {{id: 2, body: \"b\"}}]}}}}]) {{ affected_rows }} }}"
    ))
    .await;
    assert!(answer.get("errors").is_none(), "{answer}");
    let calls = taken();
    assert_eq!(calls.len(), 2, "{calls:?}");
    let (path, headers, body) = &calls[0];
    assert_eq!(path, "/post");
    assert_eq!(body["version"], 1);
    assert_eq!(body["role"], "user");
    assert_eq!(body["session_variables"]["x-hasura-role"], "user");
    assert_eq!(body["session_variables"]["x-hasura-user-id"], "7");
    assert_eq!(
        body["data"]["input"],
        serde_json::json!([{"id": 1, "title": "fine", "notes": {"data": [
            {"id": 1, "body": "a"}, {"id": 2, "body": "b"}
        ]}}])
    );
    assert_eq!(headers["x-check-key"], "the-key");
    assert_eq!(headers["x-request-source"], "the-test");
    assert!(headers.get("x-hasura-admin-secret").is_none());
    let (path, _, body) = &calls[1];
    assert_eq!(path, "/note");
    assert_eq!(
        body["data"]["input"],
        serde_json::json!([{"id": 1, "body": "a"}, {"id": 2, "body": "b"}])
    );
    assert_eq!(
        (count(post.clone()).await, count(note.clone()).await),
        (1, 2)
    );

    // Refused, with the webhook's words; nothing is written.
    let answer = user(format!(
        "mutation {{ insert_{post}_one(object: {{id: 2, title: \"bad\"}}) {{ id }} }}"
    ))
    .await;
    assert_eq!(answer["errors"][0]["message"], "no bad words", "{answer}");
    assert_eq!(
        answer["errors"][0]["extensions"]["code"],
        "validation-failed"
    );
    assert_eq!(count(post.clone()).await, 1);

    // Refused by the nested table's webhook: the parent is not written either.
    let answer = user(format!(
        "mutation {{ insert_{post}(objects: [{{id: 3, title: \"fine\", notes: {{data: [
            {{id: 3, body: \"bad\"}}]}}}}]) {{ affected_rows }} }}"
    ))
    .await;
    assert_eq!(answer["errors"][0]["message"], "no bad words", "{answer}");
    assert_eq!(
        (count(post.clone()).await, count(note.clone()).await),
        (1, 2)
    );

    // A webhook that breaks refuses the write and says nothing of why.
    let answer = user(format!(
        "mutation {{ insert_{post}_one(object: {{id: 4, title: \"explode\"}}) {{ id }} }}"
    ))
    .await;
    assert_eq!(
        answer["errors"][0]["message"], "internal error when validating input data",
        "{answer}"
    );
    assert_eq!(answer["errors"][0]["extensions"]["code"], "unexpected");
    assert!(!answer.to_string().contains("a secret"), "{answer}");
    assert_eq!(count(post.clone()).await, 1);
    taken();

    // An update is sent its arguments: by key, the key.
    let answer = user(format!(
        "mutation {{ update_{post}_by_pk(pk_columns: {{id: 1}}, _set: {{title: \"bad\"}}) {{ id }} }}"
    ))
    .await;
    assert_eq!(answer["errors"][0]["message"], "no bad words", "{answer}");
    let calls = taken();
    assert_eq!(calls[0].0, "/post-update");
    assert_eq!(
        calls[0].2["data"]["input"],
        serde_json::json!([{"_set": {"title": "bad"}, "pk_columns": {"id": 1}}])
    );
    let answer = user(format!(
        "mutation {{ update_{post}(where: {{id: {{_eq: 1}}}}, _set: {{title: \"bad\"}}) {{ affected_rows }} }}"
    ))
    .await;
    assert_eq!(answer["errors"][0]["message"], "no bad words", "{answer}");
    assert_eq!(
        taken()[0].2["data"]["input"],
        serde_json::json!([{"_set": {"title": "bad"}, "where": {"id": {"_eq": 1}}}])
    );
    // Several updates are sent together, before the first is made.
    let answer = user(format!(
        "mutation {{ update_{post}_many(updates: [
            {{where: {{id: {{_eq: 1}}}}, _set: {{title: \"changed\"}}}},
            {{where: {{id: {{_eq: 1}}}}, _set: {{title: \"bad\"}}}}]) {{ affected_rows }} }}"
    ))
    .await;
    assert_eq!(answer["errors"][0]["message"], "no bad words", "{answer}");
    let calls = taken();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(
        calls[0].2["data"]["input"],
        serde_json::json!([
            {"where": {"id": {"_eq": 1}}, "_set": {"title": "changed"}},
            {"where": {"id": {"_eq": 1}}, "_set": {"title": "bad"}}
        ])
    );
    let title: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT title FROM public.{post} WHERE id = 1"
    )))
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(title, "fine");

    // A delete is sent which rows it was aimed at.
    let answer = user(format!(
        "mutation {{ delete_{post}(where: {{title: {{_eq: \"bad\"}}}}) {{ affected_rows }} }}"
    ))
    .await;
    assert_eq!(answer["errors"][0]["message"], "no bad words", "{answer}");
    let calls = taken();
    assert_eq!(calls[0].0, "/post-delete");
    assert_eq!(
        calls[0].2["data"]["input"],
        serde_json::json!([{"where": {"title": {"_eq": "bad"}}}])
    );

    // An administrator is under no permission, so nothing is asked.
    let answer = ask(
        None,
        format!("mutation {{ insert_{post}_one(object: {{id: 5, title: \"bad\"}}) {{ id }} }}"),
    )
    .await;
    assert!(answer.get("errors").is_none(), "{answer}");
    assert!(taken().is_empty());
    assert_eq!(count(post.clone()).await, 2);

    let _ = std::fs::remove_file(&file);
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP TABLE public.{note}, public.{post}"
    )))
    .execute(pool)
    .await
    .unwrap();
}

/// A table `user` may read, or may not.
fn metadata(readable: bool) -> String {
    let select = if readable {
        r#""select_permissions": [{"role": "user", "permission": {"columns": "*", "filter": {}}}]"#
    } else {
        r#""select_permissions": []"#
    };
    format!(
        r#"{{"version": 3, "sources": [{{"name": "default", "kind": "postgres", "tables": [
            {{"table": {{"schema": "public", "name": "{PROBE}"}}, {select}}}
        ]}}]}}"#
    )
}

const PROBE: &str = "hasura_metadata_probe";
const CHANNEL: &str = "hasura_metadata_test";
/// The database role requests run as. The Hasura role `user` is not one: it
/// decides which permissions apply, not who the transaction is.
const ROLE: &str = "hasura_metadata_anon";
const SECRET: &str = "hasura-metadata-test-secret";

async fn as_user(app: &axum::Router) -> serde_json::Value {
    use tower::ServiceExt;
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::post("/v1/graphql")
                .header("content-type", "application/json")
                .header("x-hasura-admin-secret", SECRET)
                .header("x-hasura-role", "user")
                .body(axum::body::Body::from(
                    serde_json::json!({ "query": format!("{{ {PROBE} {{ id }} }}") }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

/// Notify until `user` is answered the way `wanted` says, or give up.
async fn until(app: &axum::Router, pool: &sqlx::PgPool, wanted: fn(&serde_json::Value) -> bool) {
    let mut last = serde_json::Value::Null;
    for _ in 0..50 {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "NOTIFY {CHANNEL}, 'reload schema'"
        )))
        .execute(pool)
        .await
        .unwrap();
        last = as_user(app).await;
        if wanted(&last) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("never answered as wanted; last answer: {last}");
}

fn readable(answer: &serde_json::Value) -> bool {
    answer["data"][PROBE] == serde_json::json!([{ "id": 1 }])
}

fn refused(answer: &serde_json::Value) -> bool {
    answer["data"].is_null() && answer["errors"].is_array()
}

/// The metadata is read again when the schema is: a permission taken away is
/// gone after a notification, and metadata that can no longer be read leaves
/// the last readable one in force rather than none.
async fn reloaded(database_url: &str, pool: &sqlx::PgPool) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TABLE IF EXISTS public.{PROBE};
         CREATE TABLE public.{PROBE} (id int PRIMARY KEY);
         INSERT INTO public.{PROBE} VALUES (1);
         DO $$ BEGIN
             CREATE ROLE {ROLE} NOLOGIN;
         EXCEPTION WHEN duplicate_object THEN NULL;
         END $$;
         GRANT SELECT ON public.{PROBE} TO {ROLE};"
    )))
    .execute(pool)
    .await
    .unwrap();

    let file = std::env::temp_dir().join(format!("{PROBE}-{}.json", std::process::id()));
    std::fs::write(&file, metadata(true)).unwrap();
    std::env::set_var(VAR, &file);

    let mut config = AppConfig::default();
    config.db_uri = database_url.to_string();
    config.db_pool_size = 4;
    config.db_channel_enabled = true;
    config.db_channel = CHANNEL.to_string();
    config.hasura_admin_secret = Some(SECRET.to_string());
    config.db_anon_role = Some(ROLE.to_string());
    let app = Builder::new(config, Host::SERVER)
        .build()
        .await
        .expect("build")
        .router;
    let first = as_user(&app).await;
    assert!(readable(&first), "{first}");

    // A subscription opened while `user` may read.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let served = app.clone();
    tokio::spawn(async move { axum::serve(listener, served).await });
    let mut ws = WebSocket::open(address).await;
    ws.send(
        serde_json::json!({"type": "connection_init", "payload": {"headers": {
        "x-hasura-admin-secret": SECRET, "x-hasura-role": "user"}}}),
    )
    .await;
    let ack = ws.next_text().await.expect("an answer to connection_init");
    assert_eq!(ack["type"], "connection_ack", "{ack}");
    ws.send(
        serde_json::json!({"id": "1", "type": "subscribe", "payload": {
        "query": format!("subscription {{ {PROBE} {{ id }} }}")}}),
    )
    .await;
    let rows = ws
        .next_text()
        .await
        .expect("the subscription's first answer");
    assert_eq!(
        rows["payload"]["data"][PROBE],
        serde_json::json!([{ "id": 1 }]),
        "{rows}"
    );

    // Taken away.
    std::fs::write(&file, metadata(false)).unwrap();
    until(&app, pool, refused).await;

    // The open subscription is told, and is not answered again under the
    // permission it started with: a row written now must not reach it.
    let told = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next_text())
        .await
        .expect("the subscription was not ended when its permission was taken away")
        .expect("a last message");
    let said = told.to_string();
    assert!(said.contains("permissions"), "{told}");
    assert!(told["payload"]["data"].is_null(), "{told}");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO public.{PROBE} VALUES (2)"
    )))
    .execute(pool)
    .await
    .unwrap();
    let mut after = Vec::new();
    while let Ok(Some(message)) =
        tokio::time::timeout(std::time::Duration::from_millis(1500), ws.next_text()).await
    {
        after.push(message);
    }
    assert!(
        after.iter().all(|message| message["type"] != "next"),
        "rows were sent after the permission was taken away: {after:?}"
    );
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DELETE FROM public.{PROBE} WHERE id = 2"
    )))
    .execute(pool)
    .await
    .unwrap();

    // Unreadable: the last one read stays, so `user` is still refused. Given
    // back afterwards, which also shows the reloads in between were heard.
    std::fs::write(&file, "{ not metadata").unwrap();
    for _ in 0..5 {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "NOTIFY {CHANNEL}, 'reload schema'"
        )))
        .execute(pool)
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let answer = as_user(&app).await;
        assert!(refused(&answer), "{answer}");
    }
    std::fs::write(&file, metadata(true)).unwrap();
    until(&app, pool, readable).await;

    let _ = std::fs::remove_file(&file);
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP TABLE public.{PROBE}")))
        .execute(pool)
        .await
        .unwrap();
}

/// Just enough of a WebSocket client, spoken by hand as `graphql_tokens.rs`
/// and `security_assessment.rs` do.
struct WebSocket(tokio::net::TcpStream);

impl WebSocket {
    async fn open(address: std::net::SocketAddr) -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let handshake = format!(
            "GET /v1/graphql/ws HTTP/1.1\r\nHost: {address}\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: graphql-transport-ws\r\n\r\n"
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

    async fn send(&mut self, message: serde_json::Value) {
        use tokio::io::AsyncWriteExt;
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

    /// The next text frame, or `None` once the server closes.
    async fn next_text(&mut self) -> Option<serde_json::Value> {
        use tokio::io::AsyncReadExt;
        loop {
            let opcode = self.0.read_u8().await.ok()? & 0x0f;
            let length = match self.0.read_u8().await.ok()? & 0x7f {
                126 => u64::from(self.0.read_u16().await.ok()?),
                127 => self.0.read_u64().await.ok()?,
                n => u64::from(n),
            };
            let mut body = vec![0; length as usize];
            self.0.read_exact(&mut body).await.ok()?;
            match opcode {
                0x1 => return Some(serde_json::from_slice(&body).unwrap()),
                0x8 => return None,
                _ => continue,
            }
        }
    }
}
