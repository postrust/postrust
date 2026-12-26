//! Response headers and content negotiation, as PostgREST answers them.
//!
//! What a write counts, what a 416 carries, where an offset may start, whose
//! `Content-Type` wins when a function sets one, which of a list of accepted
//! types is served, and which preference is claimed as applied. The last
//! tests are compatibility-mode only: a 405 and a preflight without `Allow`,
//! a plain `vnd.pgrst.array+json` reported as JSON, and a root that refuses
//! what it cannot produce.
//!
//! `DATABASE_URL` must name a superuser on a database with
//! `scripts/init-db.sql` loaded (for `web_anon`). Run with:
//!
//! ```text
//! cargo test --package postrust-server --test response_headers -- --ignored
//! ```

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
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

async fn schema(name: &str) {
    let schema = format!("response_headers_{name}");
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url())
        .await
        .unwrap();
    for statement in [
        format!("DROP SCHEMA IF EXISTS {schema} CASCADE"),
        format!("CREATE SCHEMA {schema}"),
        format!("GRANT USAGE ON SCHEMA {schema} TO web_anon"),
        format!("SET search_path = {schema}"),
        "CREATE TABLE items (id int PRIMARY KEY, name text)".into(),
        "INSERT INTO items VALUES (1, 'a'), (2, 'b'), (3, 'c')".into(),
        "CREATE TABLE no_pk (a int, b text)".into(),
        "CREATE TABLE empty (id int)".into(),
        "CREATE TABLE odd (id int PRIMARY KEY, \"a,b\" text)".into(),
        "CREATE FUNCTION no_rows() RETURNS SETOF items LANGUAGE sql AS $$ SELECT * FROM items WHERE false $$"
            .into(),
        "CREATE TABLE organizations (id int PRIMARY KEY, referee int)".into(),
        "INSERT INTO organizations VALUES (1, NULL), (2, 1)".into(),
        // A media handler for any type, whose final function chooses the
        // `Content-Type` of its own for two of them.
        "CREATE DOMAIN \"*/*\" AS bytea".into(),
        "CREATE TABLE nums (val int)".into(),
        "INSERT INTO nums VALUES (1), (2)".into(),
        "CREATE FUNCTION some_trans (state \"*/*\", next nums) RETURNS \"*/*\" AS \
         $$ SELECT (state || E'\\n' || next.val::text::bytea)::\"*/*\" $$ LANGUAGE sql"
            .into(),
        "CREATE FUNCTION some_final (data \"*/*\") RETURNS \"*/*\" AS $$ \
         DECLARE accepted text := current_setting('request.headers', true)::json->>'accept'; \
         BEGIN \
           IF accepted = 'magic/number' THEN \
             PERFORM set_config('response.headers', \
               json_build_array(json_build_object('Content-Type', accepted))::text, true); \
           END IF; \
           RETURN ('x' || data)::\"*/*\"; \
         END $$ LANGUAGE plpgsql"
            .into(),
        "CREATE AGGREGATE some_agg (nums) (initcond = '', stype = \"*/*\", \
         sfunc = some_trans, finalfunc = some_final)"
            .into(),
        "CREATE FUNCTION answer() RETURNS int LANGUAGE sql AS $$ SELECT 42 $$".into(),
        format!("GRANT ALL ON ALL TABLES IN SCHEMA {schema} TO web_anon"),
        format!("GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA {schema} TO web_anon"),
    ] {
        sqlx::query(AssertSqlSafe(statement))
            .execute(&pool)
            .await
            .unwrap();
    }
}

async fn router(name: &str, compat_mode: bool) -> Router {
    let mut config = AppConfig::default();
    config.db_uri = database_url();
    config.db_schemas = vec![format!("response_headers_{name}")];
    config.db_anon_role = Some("web_anon".to_string());
    config.db_pool_size = 2;
    config.compat_mode = compat_mode;
    Builder::new(config, Host::SERVER)
        .build()
        .await
        .unwrap()
        .router
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Answer {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

async fn send(
    router: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Answer {
    let mut request = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    if !body.is_empty() {
        request = request.header("content-type", "application/json");
    }
    let response = router
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    Answer {
        status,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

const COUNT: (&str, &str) = ("Prefer", "count=exact");

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_write_reports_what_it_affected_as_its_total() {
    for compat in [false, true] {
        let name = if compat { "writes_c" } else { "writes_d" };
        schema(name).await;
        let router = router(name, compat).await;

        let created = send(
            &router,
            "POST",
            "/api/items",
            &[COUNT],
            r#"{"id": 10, "name": "x"}"#,
        )
        .await;
        assert_eq!(created.header("content-range"), Some("*/1"));

        let updated = send(
            &router,
            "PATCH",
            "/api/items?id=lt.10",
            &[COUNT, ("Prefer", "return=representation")],
            r#"{"name": "y"}"#,
        )
        .await;
        assert_eq!(updated.header("content-range"), Some("0-2/3"));

        let deleted = send(&router, "DELETE", "/api/items?id=eq.10", &[COUNT], "").await;
        assert_eq!(deleted.header("content-range"), Some("*/1"));

        // Without the preference the total stays unknown.
        let plain = send(&router, "DELETE", "/api/items?id=eq.1", &[], "").await;
        assert_eq!(plain.header("content-range"), Some("*/*"));
    }
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn an_unsatisfiable_range_carries_its_headers() {
    schema("range").await;
    let router = router("range", false).await;

    let answer = send(&router, "GET", "/api/items?offset=100", &[COUNT], "").await;
    assert_eq!(answer.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(answer.header("content-range"), Some("*/3"));
    assert_eq!(answer.header("preference-applied"), Some("count=exact"));
    assert_one_json_content_type(&answer);
    assert_eq!(
        body_json(&answer),
        serde_json::json!({
            "code": "PGRST103",
            "message": "Requested range not satisfiable",
            "details": "An offset of 100 was requested, but there are only 3 rows.",
            "hint": null
        })
    );

    // The same refusal from a function and from an empty table, as PostgREST's
    // own suite has them (RangeSpec.hs:37 and :281): `*/0`, one Content-Type.
    let rpc = send(&router, "GET", "/api/rpc/no_rows?offset=1", &[COUNT], "").await;
    assert_eq!(
        rpc.status,
        StatusCode::RANGE_NOT_SATISFIABLE,
        "{}",
        rpc.body
    );
    assert_eq!(rpc.header("content-range"), Some("*/0"));
    assert_eq!(rpc.header("preference-applied"), Some("count=exact"));
    assert_one_json_content_type(&rpc);
    let empty = send(&router, "GET", "/api/empty?offset=1", &[COUNT], "").await;
    assert_eq!(empty.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(empty.header("content-range"), Some("*/0"));
    assert_one_json_content_type(&empty);
    for refused in [&rpc, &empty] {
        assert_eq!(
            body_json(refused),
            serde_json::json!({
                "code": "PGRST103",
                "message": "Requested range not satisfiable",
                "details": "An offset of 1 was requested, but there are only 0 rows.",
                "hint": null
            })
        );
    }
}

fn body_json(answer: &Answer) -> serde_json::Value {
    serde_json::from_str(&answer.body).unwrap()
}

fn assert_one_json_content_type(answer: &Answer) {
    assert_eq!(
        answer.headers.get_all("content-type").iter().count(),
        1,
        "{:?}",
        answer.headers
    );
    assert_eq!(
        answer.header("content-type"),
        Some("application/json; charset=utf-8")
    );
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_negative_offset_starts_at_the_first_row() {
    schema("offset").await;
    let router = router("offset", false).await;

    let answer = send(&router, "GET", "/api/items?offset=-4", &[], "").await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.header("content-range"), Some("0-2/*"));
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_media_handler_answers_with_the_type_its_function_set() {
    schema("handler").await;
    let router = router("handler", false).await;

    let set = send(
        &router,
        "GET",
        "/api/nums",
        &[("Accept", "magic/number")],
        "",
    )
    .await;
    assert_eq!(set.status, StatusCode::OK, "{}", set.body);
    assert_eq!(
        set.headers.get_all("content-type").iter().count(),
        1,
        "{:?}",
        set.headers
    );
    assert_eq!(set.header("content-type"), Some("magic/number"));

    // A wildcard is reported as the bytes it renders, not as `*/*`.
    let any = send(&router, "GET", "/api/nums", &[("Accept", "*/*")], "").await;
    assert_eq!(any.status, StatusCode::OK, "{}", any.body);
    assert_eq!(any.header("content-type"), Some("application/octet-stream"));
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn the_first_type_that_can_be_rendered_is_the_one_served() {
    schema("accept").await;
    let router = router("accept", false).await;

    let answer = send(
        &router,
        "GET",
        "/api/items?select=id",
        &[("Accept", "text/unknowntype, text/csv")],
        "",
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert!(answer
        .header("content-type")
        .is_some_and(|t| t.starts_with("text/csv")));
    assert!(answer.body.starts_with("id\n1"), "{}", answer.body);
}

/// A CSV response is quoted so that sending it back restores the same text.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_csv_response_reads_back_as_the_text_it_came_from() {
    schema("csv").await;
    let router = router("csv", false).await;
    let json = [("Content-Type", "application/json")];
    let csv = [("Content-Type", "text/csv"), ("Accept", "text/csv")];

    let rows = r#"[{"id":1,"a,b":"x, \"y\"\r\nz"},{"id":2,"a,b":""},
                   {"id":3,"a,b":null},{"id":4,"a,b":"NULL"}]"#;
    let created = send(&router, "POST", "/api/odd", &json, rows).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);

    let before = send(&router, "GET", "/api/odd?order=id", &[], "").await;
    let exported = send(&router, "GET", "/api/odd?order=id", &csv, "").await;
    let deleted = send(&router, "DELETE", "/api/odd?id=gt.0", &[], "").await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.body);
    let imported = send(&router, "POST", "/api/odd", &csv, &exported.body).await;
    assert_eq!(imported.status, StatusCode::CREATED, "{}", imported.body);
    let after = send(&router, "GET", "/api/odd?order=id", &[], "").await;
    assert_eq!(before.body, after.body, "{}", exported.body);
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_resolution_with_nothing_to_conflict_on_is_not_claimed() {
    schema("resolution").await;
    let router = router("resolution", false).await;
    let prefer = (
        "Prefer",
        "return=representation, resolution=merge-duplicates",
    );

    // No primary key and no `on_conflict`: the resolution was ignored.
    let none = send(&router, "POST", "/api/no_pk", &[prefer], r#"{"a": 1}"#).await;
    assert_eq!(
        none.header("preference-applied"),
        Some("return=representation")
    );

    let keyed = send(&router, "POST", "/api/items", &[prefer], r#"{"id": 9}"#).await;
    assert_eq!(
        keyed.header("preference-applied"),
        Some("resolution=merge-duplicates, return=representation")
    );

    let named = send(
        &router,
        "POST",
        "/api/no_pk?on_conflict=a",
        &[prefer],
        r#"{"a": 1}"#,
    )
    .await;
    // Reported, whatever the database makes of an `ON CONFLICT` it has no
    // index for.
    assert!(
        named.status.is_client_error()
            || named
                .header("preference-applied")
                .is_some_and(|p| p.contains("resolution=merge-duplicates")),
        "{:?} {}",
        named.status,
        named.body
    );
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn openapi_is_only_produced_at_the_root() {
    schema("openapi").await;
    for compat in [false, true] {
        let router = router("openapi", compat).await;
        let answer = send(
            &router,
            "GET",
            "/api/items",
            &[("Accept", "application/openapi+json")],
            "",
        )
        .await;
        assert_eq!(answer.status, StatusCode::NOT_ACCEPTABLE, "{}", answer.body);
        assert!(answer.body.contains("PGRST107"));
        assert!(answer
            .body
            .contains("None of these media types are available: application/openapi+json"));
    }
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_405_carries_allow_only_outside_compatibility_mode() {
    schema("allow").await;
    for (compat, expected) in [(false, true), (true, false)] {
        let router = router("allow", compat).await;
        let answer = send(&router, "DELETE", "/api/rpc/answer", &[], "").await;
        assert_eq!(
            answer.status,
            StatusCode::METHOD_NOT_ALLOWED,
            "{}",
            answer.body
        );
        assert_eq!(answer.headers.contains_key("allow"), expected);
    }
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_preflight_carries_allow_only_outside_compatibility_mode() {
    schema("preflight").await;
    for (compat, preflight_allow) in [(false, true), (true, false)] {
        let router = router("preflight", compat).await;
        let preflight = send(
            &router,
            "OPTIONS",
            "/api/items",
            &[
                ("Origin", "http://example.com"),
                ("Access-Control-Request-Method", "POST"),
            ],
            "",
        )
        .await;
        assert!(preflight.status.is_success(), "{:?}", preflight.status);
        assert!(preflight
            .headers
            .contains_key("access-control-allow-origin"));
        assert_eq!(preflight.headers.contains_key("allow"), preflight_allow);

        // A plain OPTIONS is the application's, and says what the resource takes.
        let plain = send(&router, "OPTIONS", "/api/items", &[], "").await;
        assert!(plain.headers.contains_key("allow"));
    }
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_plain_array_media_type_is_json_in_compatibility_mode() {
    schema("array").await;
    let accept = |value: &'static str| [("Accept", value)];
    for compat in [false, true] {
        let router = router("array", compat).await;
        let plain = send(
            &router,
            "GET",
            "/api/organizations",
            &accept("application/vnd.pgrst.array+json"),
            "",
        )
        .await;
        let stripped = send(
            &router,
            "GET",
            "/api/organizations",
            &accept("application/vnd.pgrst.array+json;nulls=stripped"),
            "",
        )
        .await;
        if compat {
            assert_eq!(
                plain.header("content-type"),
                Some("application/json; charset=utf-8")
            );
            assert_eq!(
                stripped.header("content-type"),
                Some("application/vnd.pgrst.array+json;nulls=stripped; charset=utf-8")
            );
        } else {
            assert_eq!(
                plain.header("content-type"),
                Some("application/vnd.pgrst.array+json; charset=utf-8")
            );
        }
    }
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn the_root_refuses_what_it_cannot_produce_in_compatibility_mode() {
    schema("root").await;
    let router = router("root", true).await;

    let refused = send(&router, "GET", "/", &[("Accept", "text/csv")], "").await;
    assert_eq!(
        refused.status,
        StatusCode::NOT_ACCEPTABLE,
        "{}",
        refused.body
    );
    assert!(refused.body.contains("PGRST107"));
    assert!(refused
        .body
        .contains("None of these media types are available: text/csv"));

    for accept in ["application/openapi+json", "application/json", "*/*"] {
        let ok = send(&router, "GET", "/", &[("Accept", accept)], "").await;
        assert_eq!(ok.status, StatusCode::OK, "{accept}: {}", ok.body);
    }
}
