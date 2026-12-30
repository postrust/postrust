//! Compatibility mode has PostgreSQL write what a read answers with. It has to
//! say what this server writes itself in default mode, but for what
//! PostgREST does differently.
//!
//! `DATABASE_URL` must name a superuser on a database with
//! `scripts/init-db.sql` loaded (for `web_anon`). Run with:
//!
//! ```text
//! cargo test --package postrust-server --test compat_reads -- --ignored
//! cargo test --package postrust-server --features pg-socket --test compat_reads -- --ignored
//! ```

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use postrust_core::AppConfig;
use postrust_server::{Builder, Host};
use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use sqlx::AssertSqlSafe;
use tower::ServiceExt;

/// A path, the headers it is asked for with, and the status both answer with.
type Asked = (&'static str, &'static [(&'static str, &'static str)], u16);

const OBJECT: &str = "application/vnd.pgrst.object+json";

fn database_url() -> String {
    std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/postrust_test".to_string())
}

/// The same schema, under a name of its own for each test, served in default
/// mode and in compatibility mode.
async fn both_modes(schema: &str) -> [Router; 2] {
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url())
        .await
        .unwrap();
    for statement in [
        format!("DROP SCHEMA IF EXISTS {schema} CASCADE"),
        format!("CREATE SCHEMA {schema}"),
        format!("GRANT USAGE ON SCHEMA {schema} TO web_anon"),
        format!("CREATE TYPE {schema}.mood AS ENUM ('sad', 'ok')"),
        format!("CREATE TYPE {schema}.pair AS (first int, second text)"),
        format!(
            "CREATE TABLE {schema}.types (id int PRIMARY KEY, a bool, b int2, c int8, d float4, \
             e float8, f numeric, g numeric(10, 4), h text, i json, j jsonb, k uuid, \
             l timestamptz, m timestamp, n date, o time, p timetz, q interval, r bytea, \
             s int[], t text[], u {schema}.mood, v varchar(3), w char(3), x inet, y int4range, z {schema}.pair)"
        ),
        format!(
            "INSERT INTO {schema}.types VALUES (1, true, -2, 9007199254740993, 0.1, 1.5, \
             12345678901234567890.5, 0.1, E'a \"b\"\\n\\\\ ✓', '{{\"z\": 1, \"a\": [null]}}', \
             '{{\"z\": 1, \"a\": 1.50}}', '7d5f7a4e-0d6c-4e0b-9f3e-0c7d1f5a2b3c', \
             '2026-01-02 03:04:05.678901+00', '2026-01-02 03:04:05', '2026-01-02', '24:00', \
             '03:04:05+02', '1 day 02:00', '\\xdeadbeef', '{{1,NULL}}', '{{\"a,b\"}}', 'ok', 'ab', \
             'ab', '10.0.0.1/8', '[1,5)', '(1,\"a b\")')"
        ),
        format!("INSERT INTO {schema}.types (id, a) VALUES (2, false)"),
        format!(
            "INSERT INTO {schema}.types (id, l, m, n) VALUES \
             (3, 'infinity', '-infinity', 'infinity')"
        ),
        format!("CREATE TABLE {schema}.parents (id int PRIMARY KEY, name text)"),
        format!(
            "CREATE TABLE {schema}.children (id int PRIMARY KEY, \
             parent_id int REFERENCES {schema}.parents, name text)"
        ),
        format!("INSERT INTO {schema}.parents VALUES (1, 'one'), (2, 'two'), (3, 'three')"),
        format!("INSERT INTO {schema}.children VALUES (1, 1, 'a'), (2, 1, 'b'), (3, 2, 'c')"),
        format!("CREATE TABLE {schema}.none (f numeric)"),
        format!("INSERT INTO {schema}.none VALUES ('NaN')"),
        format!("GRANT SELECT ON ALL TABLES IN SCHEMA {schema} TO web_anon"),
    ] {
        sqlx::query(AssertSqlSafe(statement))
            .execute(&pool)
            .await
            .unwrap();
    }
    let served = async |compat_mode| {
        let mut config = AppConfig::default();
        config.db_uri = database_url();
        config.db_schemas = vec![schema.to_string()];
        config.db_anon_role = Some("web_anon".to_string());
        config.db_pool_size = 2;
        config.db_aggregates_enabled = true;
        config.compat_mode = compat_mode;
        let host = Builder::new(config, Host::SERVER);
        host.build().await.unwrap().router
    };
    [served(false).await, served(true).await]
}

struct Answer {
    status: u16,
    headers: Vec<Option<String>>,
    body: String,
}

async fn get(router: &Router, path: &str, headers: &[(&str, &str)]) -> Answer {
    let mut request = Request::get(format!("/api/{path}"));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request.body(Body::empty()).unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let seen = ["content-type", "content-range", "preference-applied"];
    let header = |name| Some(response.headers().get(name)?.to_str().unwrap().to_string());
    let headers = seen.map(header).to_vec();
    let status = response.status().as_u16();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX);
    let body = String::from_utf8(body.await.unwrap().to_vec()).unwrap();
    Answer {
        status,
        headers,
        body,
    }
}

#[tokio::test]
#[ignore = "needs a PostgreSQL database"]
async fn postgresql_writes_what_this_server_does() {
    let [default, compat] = both_modes("compat_reads").await;
    const COUNTED: &[(&str, &str)] = &[("prefer", "count=exact")];
    const ONE: &[(&str, &str)] = &[("accept", OBJECT)];
    const ONE_OR_NONE: &[(&str, &str)] =
        &[("accept", "application/vnd.pgrst.object+json;nulls=null")];
    const STRIPPED: &[(&str, &str)] =
        &[("accept", "application/vnd.pgrst.object+json;nulls=stripped")];
    let asked: &[Asked] = &[
        ("types?order=id", &[], 200),
        (
            "types?select=h,id,j-%3Ea,renamed:g,c::text&order=id.desc",
            &[],
            200,
        ),
        ("types?id=eq.9", &[], 200),
        ("types?select=id&order=id&limit=1&offset=1", &[], 200),
        ("types?select=id&order=id&limit=1&offset=1", COUNTED, 206),
        ("types?select=id&order=id", COUNTED, 200),
        ("types?select=id&offset=9", COUNTED, 416),
        ("types?select=id,h&id=eq.1", ONE, 200),
        ("types?select=id&id=eq.9", ONE, 406),
        ("types?select=id&id=eq.9", ONE_OR_NONE, 200),
        ("types?select=id&id=eq.1", ONE_OR_NONE, 200),
        ("types?select=id,s&order=id", &[("accept", "*/*")], 200),
        (
            "types?select=id&order=id",
            &[("accept", "application/geo+json")],
            400,
        ),
        ("types?select=s.max(),u.max()", &[], 200),
        ("types?select=id", ONE, 406),
        ("types?select=id,h&id=eq.2", STRIPPED, 200),
        ("types?select=id,h&order=id", &[("accept", "text/csv")], 200),
        ("types?select=id.count(),a&order=a", &[], 200),
        ("types?h=eq.nobody&select=nope", &[], 400),
        ("parents?select=name,children(name,id)&order=id", &[], 200),
        (
            "parents?select=name,children!inner(id)&children.name=eq.c",
            COUNTED,
            200,
        ),
        (
            "children?select=id,parents(name)&order=parents(name)",
            &[],
            200,
        ),
        (
            "children?select=id,...parents(parent:name)&order=id",
            &[],
            200,
        ),
    ];
    for (path, headers, status) in asked {
        // A second time with the statement prepared.
        for _ in 0..2 {
            let ours = get(&default, path, headers).await;
            let theirs = get(&compat, path, headers).await;
            assert_eq!(theirs.status, *status, "{path}: {}", theirs.body);
            assert_eq!(theirs.status, ours.status, "{path}");
            if *status == 400 {
                continue;
            }
            assert_eq!(theirs.headers, ours.headers, "{path}");
            let [ours, theirs] = [ours, theirs].map(|answer| {
                // The last line of a CSV ends in default mode alone.
                let text = Value::String(answer.body.trim_end_matches('\n').to_string());
                serde_json::from_str::<Value>(&answer.body).unwrap_or(text)
            });
            assert_eq!(theirs, ours, "{path}");
        }
    }
}

/// What PostgREST sends, byte for byte: columns as they were selected, rows
/// apart by a line break, times where the client is, and a number that is
/// none as text.
#[tokio::test]
#[ignore = "needs a PostgreSQL database"]
async fn a_read_is_written_as_postgrest_writes_it() {
    let [_, compat] = both_modes("compat_reads_bytes").await;
    let rows = get(&compat, "parents?select=name,id&order=id&limit=2", &[]).await;
    assert_eq!(
        rows.body,
        "[{\"name\":\"one\",\"id\":1}, \n {\"name\":\"two\",\"id\":2}]"
    );
    let one = get(
        &compat,
        "parents?select=name,id&id=eq.1",
        &[("accept", OBJECT)],
    )
    .await;
    assert_eq!(one.body, "{\"name\":\"one\",\"id\":1}");
    let array = [("accept", "application/vnd.pgrst.array+json")];
    let types = get(&compat, "types?select=t,z,s.max()&id=eq.1", &array).await;
    assert_eq!(
        types.body,
        "[{\"t\":[\"a,b\"],\"z\":{\"first\":1,\"second\":\"a b\"},\"max\":[1,null]}]"
    );
    // A column by the name that the rows have in the query.
    let named = get(&compat, "parents?select=pgrst_rows:id,id,id&id=eq.1", &[]).await;
    assert_eq!(named.body, "[{\"pgrst_rows\":1,\"id\":1,\"id\":1}]");
    let there = [("prefer", "timezone=America/Los_Angeles")];
    let time = get(&compat, "types?select=l&id=eq.1", &there).await;
    let time: Value = serde_json::from_str(&time.body).unwrap();
    assert_eq!(time, json!([{ "l": "2026-01-01T19:04:05.678901-08:00" }]));
    let none = get(&compat, "none", &[]).await;
    assert_eq!(none.body, "[{\"f\":\"NaN\"}]");
}
