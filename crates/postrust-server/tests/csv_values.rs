//! The values in a `text/csv` response, as PostgreSQL writes them.
//!
//! PostgREST builds its CSV in the database, so a cell is what the type's own
//! output gives: `t`, `{x,y}`, `12.50`. The expected values are PostgREST
//! 16.1's, compared once by hand, except where a test says otherwise. It also
//! puts spaces into the JSON of an embed, and quotes more than CSV asks for.
//!
//! `DATABASE_URL` must name a superuser on a database with
//! `scripts/init-db.sql` loaded (for `web_anon`). Run with:
//!
//! ```text
//! cargo test --package postrust-server --test csv_values -- --ignored
//! ```

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use postrust_core::AppConfig;
use postrust_server::{Builder, Host};
use sqlx::postgres::PgPoolOptions;
use sqlx::AssertSqlSafe;
use tower::ServiceExt;

fn database_url() -> String {
    std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/postrust_test".to_string())
}

/// A router over a schema of its own holding what `statements` create.
async fn serve(name: &str, compat_mode: bool, statements: &[&str]) -> Router {
    let schema = format!("csv_values_{name}");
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

    let mut config = AppConfig::default();
    config.db_uri = database_url();
    config.db_schemas = vec![schema];
    config.db_anon_role = Some("web_anon".to_string());
    config.db_pool_size = 2;
    config.db_aggregates_enabled = true;
    config.compat_mode = compat_mode;
    Builder::new(config, Host::SERVER)
        .build()
        .await
        .unwrap()
        .router
}

async fn send(
    router: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (StatusCode, String) {
    let mut request = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = router
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

/// The CSV a `GET` answers.
async fn csv(router: &Router, uri: &str) -> String {
    let (status, body) = send(router, "GET", uri, &[("Accept", "text/csv")], "").await;
    assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    body
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_value_is_written_as_its_type_writes_it() {
    // Each column's definition, the value stored, and the cell it gives.
    let columns = [
        ("boolean", "true", "t"),
        ("numeric(10, 2)", "12.5", "12.50"),
        ("numeric", "12.5", "12.5"),
        ("numeric", "0.000000012", "0.000000012"),
        ("numeric", "NaN", "NaN"),
        ("real", "0.1", "0.1"),
        ("float8", "Infinity", "Infinity"),
        ("text[]", r#"{x,"y z"}"#, r#""{x,""y z""}""#),
        ("int[]", "{1,NULL}", r#""{1,NULL}""#),
        ("int[]", "{}", "{}"),
        ("mood", "happy", "happy"),
        ("mood[]", "{happy}", "{happy}"),
        ("pair", "(,x)", r#""(,x)""#),
        ("pair", "(,)", r#""(,)""#),
        (
            "timestamp",
            "2026-01-02 03:04:05.5",
            "2026-01-02 03:04:05.5",
        ),
        (
            "timestamptz",
            "2026-01-02 03:04:05Z",
            "2026-01-02 03:04:05+00",
        ),
        ("timetz", "03:04:05+02", "03:04:05+02"),
        ("date", "0044-03-15 BC", "0044-03-15 BC"),
        ("interval", "1 day", "1 day"),
        ("json", r#"{"k" : 1}"#, r#""{""k"" : 1}""#),
        ("json", "null", "null"),
        ("jsonb", r#"{"k":1}"#, r#""{""k"": 1}""#),
        ("char(4)", "ab", "ab  "),
        ("inet", "::1", "::1"),
        // PostgREST doubles the backslash, which CSV gives no reason to do:
        // reading its answer back gives two.
        ("bytea", r"\x00ff", r"\x00ff"),
        ("text", "", r#""""#),
    ];
    let definitions: Vec<String> = columns
        .iter()
        .enumerate()
        .map(|(index, (pg_type, _, _))| format!("v{index} {pg_type}"))
        .collect();
    let values: Vec<String> = columns
        .iter()
        .map(|(_, value, _)| format!("'{value}'"))
        .collect();
    let router = serve(
        "types",
        false,
        &[
            "CREATE TYPE mood AS ENUM ('sad', 'happy')",
            "CREATE TYPE pair AS (a int, b text)",
            &format!("CREATE TABLE typed (id int, {})", definitions.join(", ")),
            "SET TimeZone = 'UTC'",
            &format!("INSERT INTO typed VALUES (1, {})", values.join(", ")),
            "INSERT INTO typed VALUES (2)",
        ],
    )
    .await;

    for (index, (pg_type, value, cell)) in columns.iter().enumerate() {
        let body = csv(&router, &format!("/api/typed?select=v{index}&order=id")).await;
        assert_eq!(body, format!("v{index}\n{cell}\n\n"), "{pg_type} {value}");
    }
}

/// An array is the case where it matters most: PostgreSQL cannot read JSON's
/// `["x","y"]` as one, so an exported table could not be imported.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn an_export_with_arrays_can_be_imported() {
    let router = serve(
        "import",
        false,
        &["CREATE TABLE lists (id int PRIMARY KEY, words text[], ok boolean, at timestamptz)"],
    )
    .await;
    let both = [("Content-Type", "text/csv"), ("Accept", "text/csv")];
    let rows = r#"[{"id":1,"words":["a","b,c","d \"e\"",null,"NULL",""],"ok":true,"at":"infinity"},
                   {"id":2,"words":[],"ok":false,"at":"2026-01-02T03:04:05Z"},
                   {"id":3,"words":null,"ok":null,"at":null}]"#;
    let json = [("Content-Type", "application/json")];
    let (status, body) = send(&router, "POST", "/api/lists", &json, rows).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let before = send(&router, "GET", "/api/lists?order=id", &[], "").await;
    let exported = csv(&router, "/api/lists?order=id").await;
    let (status, body) = send(&router, "DELETE", "/api/lists?id=gt.0", &[], "").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = send(&router, "POST", "/api/lists", &both, &exported).await;
    assert_eq!(status, StatusCode::CREATED, "{exported}\n{body}");
    let after = send(&router, "GET", "/api/lists?order=id", &[], "").await;
    assert_eq!(before, after, "{exported}");
}

const FILMS: [&str; 7] = [
    "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy')",
    "CREATE TABLE directors (id int PRIMARY KEY, name text, alive boolean, langs text[])",
    "INSERT INTO directors VALUES (1, 'A', true, '{en,fr}'), (2, 'B', false, NULL)",
    "CREATE TABLE films (id int PRIMARY KEY, director_id int REFERENCES directors, \
     seen boolean, price numeric(6, 2), tags text[], mood mood)",
    "INSERT INTO films VALUES (1, 1, true, 1.5, '{x,y}', 'happy'), \
     (2, 1, false, 2, '{}', 'sad'), (3, NULL, NULL, NULL, NULL, 'ok')",
    "CREATE FUNCTION shouted(films) RETURNS text[] LANGUAGE sql STABLE AS \
     $$ SELECT array_agg(upper(t)) FROM unnest($1.tags) t $$",
    "CREATE FUNCTION changed() RETURNS SETOF films LANGUAGE sql VOLATILE AS \
     $$ UPDATE films SET seen = seen RETURNING * $$",
];

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn whatever_shapes_the_rows_the_values_are_written_alike() {
    let router = serve("shapes", false, &FILMS).await;
    for (uri, expected) in [
        // Renamed, cast, computed, and out of a JSON path.
        (
            "/api/films?select=a:seen,b:tags&order=id&limit=1",
            "a,b\nt,\"{x,y}\"\n",
        ),
        (
            "/api/films?select=a:seen::text,b:price::int,c:tags::_varchar&id=eq.1",
            "a,b,c\ntrue,2,\"{x,y}\"\n",
        ),
        ("/api/films?select=shouted&id=eq.1", "shouted\n\"{X,Y}\"\n"),
        ("/api/films?select=a:tags,b:tags&id=eq.2", "a,b\n{},{}\n"),
        // The names of this server's own columns are free to use.
        (
            "/api/films?select=pgrst_inserted:tags,pgrst_parent_row:seen&id=eq.1",
            "pgrst_inserted,pgrst_parent_row\n\"{x,y}\",t\n",
        ),
        // Ordered as the type orders, not as its text does.
        (
            "/api/films?select=mood&order=mood",
            "mood\nsad\nok\nhappy\n",
        ),
        // Aggregated, over groups of a type that is not plain text.
        (
            "/api/films?select=n:id.count(),p:price.sum(),tags&order=tags",
            "n,p,tags\n1,2.00,{}\n1,1.50,\"{x,y}\"\n1,,\n",
        ),
        (
            "/api/films?select=a:tags.max(),b:tags::_text.max(),c:price.max()::real,\
             d:tags::_text.max()::_varchar,e:price::numeric.sum()::int4",
            "a,b,c,d,e\n\"{x,y}\",\"{x,y}\",2,\"{x,y}\",4\n",
        ),
        // An embed is JSON; the columns of a spread are the row's own.
        (
            "/api/films?select=a:seen,d:directors(alive)&id=eq.1",
            "a,d\nt,\"{\"\"alive\"\":true}\"\n",
        ),
        // An aggregate in one is not worked out, and so its cast is not either.
        (
            "/api/films?select=d:directors(alive::text.max())&id=eq.1",
            "d\n\"{\"\"alive\"\":true}\"\n",
        ),
        (
            "/api/films?select=...directors(alive,langs)&order=id",
            "alive,langs\nt,\"{en,fr}\"\nt,\"{en,fr}\"\n,\n",
        ),
        (
            "/api/directors?select=a:alive,...films(s:seen)&id=eq.1",
            "a,s\nt,\"[true,false]\"\n",
        ),
        (
            "/api/directors?select=films(...directors(alive))&id=eq.1&films.id=eq.1",
            "films\n\"[{\"\"alive\"\":true}]\"\n",
        ),
        // A page, in its order.
        (
            "/api/films?select=a:seen&order=id.desc&limit=2&offset=1",
            "a\nf\nt\n",
        ),
        (
            "/api/films?select=...directors(id::text,l:langs)&id=eq.1",
            "id,l\n1,\"{en,fr}\"\n",
        ),
        // Rows of a function, which are read as a table's.
        (
            "/api/rpc/changed?select=seen,tags&id=eq.1",
            "seen,tags\nt,\"{x,y}\"\n",
        ),
    ] {
        let method = if uri.contains("/rpc/") { "POST" } else { "GET" };
        let (status, body) = send(&router, method, uri, &[("Accept", "text/csv")], "").await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert_eq!(body, expected, "{uri}");
    }

    // CSV comes first, so GeoJSON's need of a geometry is not asked after.
    let either = [("Accept", "text/csv, application/geo+json")];
    let answer = send(
        &router,
        "GET",
        "/api/films?select=seen&id=eq.1",
        &either,
        "",
    )
    .await;
    assert_eq!(answer, (StatusCode::OK, "seen\nt\n".to_string()));
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_write_answers_in_csv_as_a_read_does() {
    let router = serve("writes", false, &FILMS).await;
    let headers = [
        ("Accept", "text/csv"),
        ("Content-Type", "application/json"),
        (
            "Prefer",
            "return=representation,resolution=merge-duplicates",
        ),
    ];
    for (method, uri, body, status, expected) in [
        (
            "POST",
            "/api/films?select=seen,tags",
            r#"{"id":9,"seen":true,"tags":["n"]}"#,
            StatusCode::CREATED,
            "seen,tags\nt,{n}\n",
        ),
        // Merged into the row above: the statement says so in a column, which
        // is read here and must not reach the client.
        (
            "POST",
            "/api/films?select=seen,tags",
            r#"{"id":9,"seen":false,"tags":["n"]}"#,
            StatusCode::OK,
            "seen,tags\nf,{n}\n",
        ),
        (
            "PATCH",
            "/api/films?id=eq.9&select=price",
            r#"{"price":3}"#,
            StatusCode::OK,
            "price\n3.00\n",
        ),
        (
            "PUT",
            "/api/films?id=eq.9&select=seen,tags",
            r#"{"id":9,"seen":true,"tags":["m"]}"#,
            StatusCode::OK,
            "seen,tags\nt,{m}\n",
        ),
        (
            "DELETE",
            "/api/films?id=eq.9&select=seen",
            "",
            StatusCode::OK,
            "seen\nt\n",
        ),
    ] {
        let answer = send(&router, method, uri, &headers, body).await;
        assert_eq!(answer, (status, expected.to_string()), "{method} {uri}");
    }
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_scalar_result_is_a_column() {
    let functions = [
        "CREATE FUNCTION yes() RETURNS boolean LANGUAGE sql STABLE AS $$ SELECT true $$",
        "CREATE FUNCTION nothing() RETURNS int LANGUAGE sql STABLE AS $$ SELECT NULL::int $$",
        "CREATE FUNCTION lists() RETURNS SETOF int[] LANGUAGE sql STABLE AS \
         $$ VALUES ('{1,2}'::int[]), ('{3}') $$",
        "CREATE FUNCTION doc() RETURNS json LANGUAGE sql STABLE AS $$ SELECT '{\"a\": 1}'::json $$",
        "CREATE FUNCTION loose() RETURNS record LANGUAGE sql STABLE AS $$ SELECT 1 AS a, true AS b $$",
        "CREATE FUNCTION pieces(OUT a boolean, OUT b int[]) LANGUAGE sql STABLE AS \
         $$ SELECT true, '{1}'::int[] $$",
    ];

    // In compatibility mode under the name PostgREST gives it. The body used
    // to be empty.
    let router = serve("scalars_compat", true, &functions).await;
    for (uri, expected) in [
        ("/rpc/yes", "pgrst_scalar\nt\n"),
        ("/rpc/nothing", "pgrst_scalar\n\n"),
        ("/rpc/lists", "pgrst_scalar\n\"{1,2}\"\n{3}\n"),
        ("/rpc/doc", "pgrst_scalar\n\"{\"\"a\"\": 1}\"\n"),
        ("/rpc/pieces", "a,b\nt,{1}\n"),
        // PostgREST has one column holding `(1,t)`.
        ("/rpc/loose", "a,b\n1,t\n"),
    ] {
        assert_eq!(csv(&router, uri).await, expected, "{uri}");
    }

    // By default under the function's, as in JSON.
    let router = serve("scalars", false, &functions).await;
    for (uri, expected) in [
        ("/api/rpc/yes", "yes\nt\n"),
        ("/api/rpc/lists", "lists\n\"{1,2}\"\n{3}\n"),
        ("/api/rpc/pieces", "a,b\nt,{1}\n"),
    ] {
        assert_eq!(csv(&router, uri).await, expected, "{uri}");
    }
}

/// `Prefer: timezone` moves the text as it moves the JSON.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_timestamp_is_written_in_the_zone_asked_for() {
    let router = serve(
        "zone",
        false,
        &[
            "CREATE TABLE times (at timestamptz)",
            "INSERT INTO times VALUES ('2026-01-02 03:04:05Z')",
        ],
    )
    .await;
    let headers = [
        ("Accept", "text/csv"),
        ("Prefer", "timezone=America/New_York"),
    ];
    let (_, body) = send(&router, "GET", "/api/times", &headers, "").await;
    assert_eq!(body, "at\n2026-01-01 22:04:05-05\n");
}

/// Writing a value out names it twice, which must not work it out twice.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_computed_column_is_called_once_for_each_row() {
    let router = serve(
        "once",
        false,
        &[
            "CREATE TABLE items (id int)",
            "INSERT INTO items VALUES (1)",
            "CREATE SEQUENCE calls",
            "GRANT ALL ON SEQUENCE calls TO web_anon",
            // Stable to the planner, so that nothing but the query's own shape
            // keeps it from being repeated.
            "CREATE FUNCTION called(items) RETURNS bigint LANGUAGE plpgsql STABLE AS \
             $$ BEGIN RETURN nextval('csv_values_once.calls'); END $$",
        ],
    )
    .await;
    // A `POST` runs outside a read-only transaction, which `nextval` needs.
    let headers = [
        ("Accept", "text/csv"),
        ("Content-Type", "application/json"),
        ("Prefer", "return=representation"),
    ];
    let uri = "/api/items?select=called";
    for expected in ["called\n1\n", "called\n2\n"] {
        let (status, body) = send(&router, "POST", uri, &headers, r#"{"id":2}"#).await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::CREATED, expected),
            "{body}"
        );
    }
}
