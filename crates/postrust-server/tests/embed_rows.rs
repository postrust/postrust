//! Embeds and the rows they are part of: what an embed is joined on, whatever
//! the answer has under its name, the order and the page of the rows where an
//! embed decides which of them there are, and what can be asked of one.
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
        .uri(format!("{prefix}{}", path.replace('>', "%3E")))
        .header("Accept", accept)
        .header("Content-Type", "application/json")
        .header("Prefer", "return=representation, count=exact")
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
            // 206 for a page of a counted answer.
            assert!(status.is_success(), "{context}");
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

/// Enough rows, stored apart from the order of their keys, for PostgreSQL to
/// answer by a join whether an embed matched.
const GOODS: [&str; 8] = [
    "CREATE TYPE grade AS ENUM ('poor', 'fair', 'good')",
    "CREATE TABLE makers (id int PRIMARY KEY, name text)",
    "INSERT INTO makers SELECT g, 'm' || 9 - g FROM generate_series(1, 9) g",
    "CREATE TABLE goods (id int PRIMARY KEY, maker_id int REFERENCES makers, grade grade)",
    "INSERT INTO goods SELECT g, nullif(g % 10, 0), \
     (ARRAY['good', 'poor', 'fair'])[1 + g % 3]::grade \
     FROM (SELECT * FROM generate_series(1, 300) g ORDER BY g * 37 % 300) g",
    "CREATE FUNCTION all_goods() RETURNS SETOF goods LANGUAGE sql AS $$ SELECT * FROM goods $$",
    "CREATE FUNCTION backwards(goods) RETURNS int LANGUAGE sql STABLE AS $$ SELECT -$1.id $$",
    "ANALYZE goods",
];

/// The body of a write, and none for a read.
fn written(request: &str) -> &'static str {
    match request.starts_with("PATCH") {
        true => r#"{"grade":null}"#,
        false => "",
    }
}

/// The `id`s of the rows of each answer, which has nothing of ours in it.
async fn ids(servers: &[(bool, Router)], rows: &str, cases: &[(&str, Value)]) {
    for server in servers {
        for (query, expected) in cases {
            let request = format!("{rows}?{query}");
            let (status, body) =
                send(server, &request, "application/json", written(&request)).await;
            let context = format!("compat={} {request}: {body}", server.0);
            // 206 for a page of a counted answer.
            assert!(status.is_success(), "{context}");
            assert!(!body.contains("pgrst_"), "{context}");
            let rows: Vec<Value> = serde_json::from_str(&body).unwrap();
            let ids: Vec<_> = rows.iter().map(|row| row["id"].clone()).collect();
            assert_eq!(&json!(ids), expected, "{context}");
        }
    }
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn rows_are_ordered_and_paged_after_the_embeds() {
    let servers = serve("order", &GOODS).await;
    let cases = [
        (
            "select=id,makers!inner(name)&order=id&limit=3",
            json!([1, 2, 3]),
        ),
        (
            "select=id,makers!inner(name)&order=id.desc&limit=3&offset=1",
            json!([298, 297, 296]),
        ),
        (
            "select=id,makers!inner()&order=id&offset=268",
            json!([298, 299]),
        ),
        (
            "select=id,makers()&makers=is.null&order=id&limit=2",
            json!([10, 20]),
        ),
        (
            "select=id,makers()&makers=not.is.null&order=id.desc&limit=2",
            json!([299, 298]),
        ),
        (
            "select=id,makers()&or=(makers.is.null)&order=id&limit=1&offset=2",
            json!([30]),
        ),
        // By a column that is not selected, one that is as JSON, a function of
        // the row, and one of the embed.
        (
            "select=id,makers!inner(name)&order=grade,id&limit=2",
            json!([1, 4]),
        ),
        (
            "select=id,grade,makers!inner(name)&order=grade.desc,id&limit=2",
            json!([3, 6]),
        ),
        (
            "select=id,makers!inner(name)&order=backwards&limit=2",
            json!([299, 298]),
        ),
        (
            "select=id,makers(name)&order=makers(name).nullslast,id.desc&limit=2",
            json!([299, 289]),
        ),
        (
            "select=id,id,makers!inner(name)&order=id&limit=2",
            json!([1, 2]),
        ),
    ];
    ids(&servers, "/goods", &cases).await;
    ids(&servers, "/rpc/all_goods", &cases).await;

    // The rows a write answers with. All it writes is there, whatever the page.
    ids(
        &servers,
        "PATCH /goods",
        &[
            (
                "id=lt.5&select=id,makers!inner(name)&order=id.desc&limit=2",
                json!([4, 3]),
            ),
            (
                "id=lt.5&select=id,makers(name)&order=makers(name),id&limit=2",
                json!([4, 3]),
            ),
            (
                "id=gt.297&select=id,makers!inner(name)&order=id&limit=1",
                json!([298]),
            ),
            ("id=lt.5&select=id&order=backwards", json!([4, 3, 2, 1])),
        ],
    )
    .await;
    let (_, body) = send(
        &servers[0],
        "/goods?select=count()&grade=is.null",
        "text/csv",
        "",
    )
    .await;
    assert_eq!(body, "count\n7\n");
    let csv = "/goods?select=a:id,b:id,makers!inner(name)&order=backwards&limit=1";
    let (_, body) = send(&servers[0], csv, "text/csv", "").await;
    assert_eq!(body, "a,b,makers\n299,299,\"{\"\"name\"\":\"\"m0\"\"}\"\n");
}

/// What cannot be ordered by is refused, and not left out or added to what the
/// rows are grouped by.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn an_order_that_cannot_be_is_refused() {
    let servers = serve("refused", &GOODS).await;
    for server in &servers {
        for (request, code) in [
            ("/goods?select=id&order=makers(name)", "PGRST108"),
            ("/goods?order=makers(name)&limit=2", "PGRST108"),
            ("/rpc/all_goods?select=id&order=makers(name)", "PGRST108"),
            (
                "PATCH /goods?id=eq.1&select=id&order=makers(name)",
                "PGRST108",
            ),
            (
                "/goods?select=grade,id.count(),makers!inner()&order=id",
                "42803",
            ),
            (
                "/rpc/all_goods?select=grade,id.count(),makers!inner()&order=id",
                "42803",
            ),
        ] {
            let (status, body) = send(server, request, "application/json", written(request)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{request}: {body}");
            assert!(!server.0 || body.contains(code), "{request}: {body}");
        }
    }
    let grouped = "/goods?select=maker_id,id.count(),makers!inner()&order=maker_id.desc&limit=1";
    let expected = json!([{"maker_id": 9, "count": 30}]);
    // By the count, which goes by its name alone.
    let counted = "/goods?select=maker_id,n:count(),makers!inner()&order=count,maker_id&limit=1";
    let fewest = json!([{"maker_id": 1, "n": 30}]);
    answers(&servers, &[(grouped, expected), (counted, fewest)]).await;
    // A name like that of a column to order by is a name like any other.
    let named = "/goods?select=pgrst_order_x:id.max()";
    answers(&servers, &[(named, json!([{"pgrst_order_x": 300}]))]).await;
}

/// Whether an embed matched is all that can be asked of it. What else names one
/// is about a column. It was left out, and every row came.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_filter_on_an_embed_is_applied_or_refused() {
    let mut statements = GOODS.to_vec();
    statements.extend([
        // A column by the name of an embed.
        "CREATE TABLE parts (id int PRIMARY KEY, makers text, maker_id int REFERENCES makers)",
        "INSERT INTO parts VALUES (1, 'x', NULL), (2, NULL, 1), (3, 'y', 2)",
    ]);
    let servers = serve("filters", &statements).await;
    for server in &servers {
        for filter in [
            "makers=eq.1",
            "makers=not.eq.1",
            "makers=in.(1)",
            "makers=is.true",
            "makers=is.not_null",
            "makers->a=is.null",
            "or=(makers.eq.1,id.eq.1)",
        ] {
            let request = format!("/goods?select=id,makers()&{filter}");
            let (status, body) = send(server, &request, "application/json", "").await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{request}: {body}");
        }
    }
    let of_embeds = [
        ("select=id,makers()&or=(makers.is.null,id.lt.3)&order=id&limit=3", json!([1, 2, 10])),
        ("select=id,makers()&and=(makers.not.is.null,id.gt.297)&order=id", json!([298, 299])),
        (
            "select=id,makers()&not.or=(makers.is.null,and(id.gt.2,grade.neq.poor))&order=id&limit=3",
            json!([1, 2, 4]),
        ),
        ("select=id,...makers()&makers=is.null&order=id&limit=2", json!([10, 20])),
        ("select=id,m:makers()&m=is.null&id=gt.15&order=id&limit=1", json!([20])),
        ("select=id,makers()&makers=is.null&id=in.(9,10,11)", json!([10])),
    ];
    ids(&servers, "/goods", &of_embeds).await;
    ids(&servers, "/rpc/all_goods", &of_embeds).await;
    ids(
        &servers,
        "/parts",
        &[
            ("select=id,makers(name)&makers=is.null", json!([1])),
            (
                "select=id,makers(name)&makers=is.not_null&order=id",
                json!([1, 3]),
            ),
            ("select=id,makers(name)&makers=eq.y", json!([3])),
        ],
    )
    .await;

    let nested = "/makers?select=id,goods(id,makers())&goods.or=(makers.is.null,id.eq.2)\
                  &id=lt.4&order=id";
    let mut cases = vec![(
        nested,
        json!([{"id": 1, "goods": []}, {"id": 2, "goods": [{"id": 2}]}, {"id": 3, "goods": []}]),
    )];
    // A filter on an embed that is not answered, after the same request without
    // it: one statement cannot be sent with two sets of values.
    for request in [
        "/goods?select=id,makers()&id=eq.1",
        "/goods?select=id,makers()&id=eq.1&makers.name=eq.x",
        "/goods?select=id,makers()&id=eq.1&makers.name=eq.x&makers.id=eq.1",
        "/goods?select=id,makers()&id=eq.1",
    ] {
        cases.push((request, json!([{"id": 1}])));
    }
    answers(&servers, &cases).await;

    let (_, csv) = send(
        &servers[0],
        "/goods?select=id,makers()&or=(makers.is.null,id.eq.1)&order=id&limit=2",
        "text/csv",
        "",
    )
    .await;
    assert_eq!(csv, "id\n1\n10\n");
}

/// A filter on an embed reads its value as the column's type, also where that is
/// of a schema the caller may not use.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn an_embed_is_filtered_by_a_type_of_another_schema() {
    let statements = [
        "DROP SCHEMA IF EXISTS embed_rows_lib CASCADE",
        "CREATE SCHEMA embed_rows_lib",
        "CREATE TYPE embed_rows_lib.kind AS ENUM ('low', 'high')",
        "CREATE TABLE shops (id int PRIMARY KEY)",
        "INSERT INTO shops VALUES (1), (2)",
        "CREATE TABLE wares (id int PRIMARY KEY, shop_id int REFERENCES shops, \
         kind embed_rows_lib.kind)",
        "CREATE TABLE marks (id int PRIMARY KEY, ware_id int REFERENCES wares)",
        "INSERT INTO wares VALUES (1, 1, 'low'), (2, 1, 'high'), (3, 2, 'low')",
        "INSERT INTO marks VALUES (1, 1)",
    ];
    let servers = serve("types", &statements).await;
    let expected = json!([{"id": 1, "wares": [{"id": 2}]}, {"id": 2, "wares": []}]);
    let mixed = json!([{"id": 1, "wares": [{"id": 1}, {"id": 2}]}, {"id": 2, "wares": []}]);
    answers(
        &servers,
        &[
            (
                "/shops?select=id,wares(id)&wares.kind=eq.high&order=id",
                expected,
            ),
            (
                "/shops?select=id,wares(id,marks())&wares.order=id&order=id\
                 &wares.or=(marks.not.is.null,kind.eq.high)",
                mixed,
            ),
        ],
    )
    .await;
}
