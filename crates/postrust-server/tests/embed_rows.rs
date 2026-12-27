//! Embeds and the rows they are part of: what an embed is joined on, whatever
//! the answer has under its name.
//!
//! `DATABASE_URL` must name a superuser on a database with
//! `scripts/init-db.sql` loaded (for `web_anon`). Run with:
//!
//! ```text
//! cargo test --package postrust-server --test embed_rows -- --ignored
//! ```

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use postrust_core::AppConfig;
use postrust_server::{Builder, Host};
use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use sqlx::AssertSqlSafe;
use tower::ServiceExt;

fn database_url() -> String {
    std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/postrust_test".to_string())
}

/// A schema of its own for each test, holding `statements`, and both modes'
/// routers over it.
async fn serve(test: &str, statements: &[&str]) -> [(bool, Router); 2] {
    let schema = format!("embed_rows_{test}");
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url())
        .await
        .unwrap();
    let mut all = vec![
        format!("DROP SCHEMA IF EXISTS {schema} CASCADE"),
        format!("CREATE SCHEMA {schema}"),
        format!("GRANT USAGE ON SCHEMA {schema} TO web_anon"),
        format!("SET search_path = {schema}"),
    ];
    all.extend(statements.iter().map(ToString::to_string));
    all.push(format!(
        "GRANT ALL ON ALL TABLES IN SCHEMA {schema} TO web_anon"
    ));
    for statement in all {
        sqlx::query(AssertSqlSafe(statement))
            .execute(&pool)
            .await
            .unwrap();
    }

    let mut routers = Vec::new();
    for compat in [true, false] {
        let mut config = AppConfig::default();
        config.db_uri = database_url();
        config.db_schemas = vec![schema.clone()];
        config.db_anon_role = Some("web_anon".to_string());
        config.db_pool_size = 2;
        config.db_aggregates_enabled = true;
        config.compat_mode = compat;
        let built = Builder::new(config, Host::SERVER).build().await.unwrap();
        routers.push((compat, built.router));
    }
    routers.try_into().unwrap()
}

/// What the server answers to `method path`, the path relative to the API's
/// root in either mode.
async fn send(
    (compat, router): &(bool, Router),
    request: &str,
    accept: &str,
    body: &str,
) -> (StatusCode, String) {
    let (method, path) = request.split_once(' ').unwrap_or(("GET", request));
    let prefix = if *compat { "" } else { "/api" };
    let request = Request::builder()
        .method(method)
        .uri(format!("{prefix}{}", path.replace(' ', "%20")))
        .header("Accept", accept)
        .header("Content-Type", "application/json")
        .header("Prefer", "return=representation")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

/// Each request answers with the JSON beside it, in both modes.
async fn answers(servers: &[(bool, Router)], cases: &[(&str, Value)]) {
    for server in servers {
        for (request, expected) in cases {
            let (status, body) = send(server, request, "application/json", "").await;
            let context = format!("compat={} {request}: {body}", server.0);
            assert_eq!(status, StatusCode::OK, "{context}");
            let body: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(&body, expected, "{context}");
        }
    }
}

const FILMS: [&str; 9] = [
    "CREATE TYPE size AS ENUM ('small', 'big')",
    "CREATE TABLE makers (id int PRIMARY KEY, name text)",
    "INSERT INTO makers VALUES (1, 'm1'), (2, 'm2')",
    "CREATE TABLE films (id int PRIMARY KEY, name text, maker_id int REFERENCES makers)",
    "INSERT INTO films VALUES (1, 'f1', 1), (2, 'f2', 1), (3, 'f3', 2)",
    "CREATE FUNCTION its_maker(films) RETURNS SETOF makers ROWS 1 LANGUAGE sql STABLE AS \
     $$ SELECT * FROM makers WHERE id = $1.maker_id $$",
    "CREATE TABLE sizes (size size PRIMARY KEY, cm int)",
    "INSERT INTO sizes VALUES ('small', 1), ('big', 2)",
    "CREATE TABLE boxes (id int PRIMARY KEY, size size REFERENCES sizes)",
];

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn an_embed_is_joined_on_the_column_itself() {
    let long = "a".repeat(60);
    let keyed = format!("CREATE TABLE long (\"{long}b\" int REFERENCES makers, id int)");
    let mut statements = FILMS.to_vec();
    statements.extend([
        "INSERT INTO boxes VALUES (1, 'big')",
        &keyed,
        "INSERT INTO long VALUES (2, 1)",
        // Two of one name, of which the first returns another table, with the
        // key in another place.
        "CREATE TABLE clips (id int, maker_id int REFERENCES makers)",
        "CREATE FUNCTION pick(a int) RETURNS SETOF clips LANGUAGE sql AS \
         $$ SELECT * FROM clips WHERE id = a $$",
        "CREATE FUNCTION pick(a int, b int) RETURNS SETOF films LANGUAGE sql AS \
         $$ SELECT * FROM films WHERE id = a $$",
        "CREATE FUNCTION choose(a int) RETURNS int LANGUAGE sql AS $$ SELECT 1 $$",
        "CREATE FUNCTION choose(a int, b int) RETURNS SETOF films LANGUAGE sql AS \
         $$ SELECT * FROM films WHERE id = a $$",
    ]);
    let servers = serve("joins", &statements).await;
    answers(
        &servers,
        &[
            // Another column by the key's name, the key cast, the key as JSON.
            (
                "/films?select=maker_id:name,makers(id)&id=eq.3",
                json!([{"maker_id": "f3", "makers": {"id": 2}}]),
            ),
            (
                "/films?select=maker_id::text,id:maker_id,makers(id)&id=eq.3",
                json!([{"maker_id": "2", "id": 2, "makers": {"id": 2}}]),
            ),
            (
                "/films?select=*,name,makers(id)&id=eq.3",
                json!([{"id": 3, "name": "f3", "maker_id": 2, "makers": {"id": 2}}]),
            ),
            (
                "/makers?select=id:name,films(id)&id=eq.2",
                json!([{"id": "m2", "films": [{"id": 3}]}]),
            ),
            (
                "/boxes?select=id,size,sizes(cm)",
                json!([{"id": 1, "size": "big", "sizes": {"cm": 2}}]),
            ),
            (
                "/long?select=id,makers(name)",
                json!([{"id": 1, "makers": {"name": "m2"}}]),
            ),
            (
                "/films?select=name,makers(id)&order=makers(name).desc,id&limit=1",
                json!([{"name": "f3", "makers": {"id": 2}}]),
            ),
            // The rows of a function, by the overload that is called.
            (
                "/rpc/pick?a=3&b=1&select=name,makers(name)",
                json!([{"name": "f3", "makers": {"name": "m2"}}]),
            ),
            (
                "/rpc/choose?a=3&b=1&select=name,makers(name)",
                json!([{"name": "f3", "makers": {"name": "m2"}}]),
            ),
            // Names much like those of the columns the embeds are joined on.
            (
                "/films?select=pgrst_join_x:id,makers(id)&id=eq.3",
                json!([{"pgrst_join_x": 3, "makers": {"id": 2}}]),
            ),
            // A computed relationship alone, which joins on no column.
            (
                "/films?select=its_maker(name)&id=eq.3",
                json!([{"its_maker": {"name": "m2"}}]),
            ),
        ],
    )
    .await;

    // Rows without a column, which there are as many of all the same.
    for server in &servers {
        for request in ["/films?select=makers()", "PATCH /films?select=its_maker()"] {
            let (status, body) = send(server, request, "text/csv", "{\"name\": \"f\"}").await;
            assert_eq!((status, body.trim()), (StatusCode::OK, ""), "{request}");
        }
    }
}

/// A type that the schema renders is given the columns that were asked for, and
/// none that is there for the embeds.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_media_handler_gets_no_column_of_ours() {
    let mut statements = FILMS.to_vec();
    statements.extend([
        "CREATE DOMAIN \"text/keys\" AS text",
        "CREATE FUNCTION keys_step(state \"text/keys\", next anyelement) RETURNS \"text/keys\" \
         LANGUAGE sql AS $$ SELECT (SELECT string_agg(k, ' ') FROM \
         json_object_keys(to_json(next)) k)::\"text/keys\" $$",
        "CREATE AGGREGATE keys_of (anyelement) \
         (initcond = '', stype = \"text/keys\", sfunc = keys_step)",
    ]);
    let servers = serve("media", &statements).await;
    for server in &servers {
        for (request, keys) in [
            ("/films?select=*,makers(name)", "id name maker_id makers"),
            ("/films?select=id,makers(name)", "id makers"),
            ("/films?select=id,its_maker(name)", "id its_maker"),
        ] {
            let (status, body) = send(server, request, "text/keys", "").await;
            assert_eq!((status, body.as_str()), (StatusCode::OK, keys), "{request}");
        }
    }
}
