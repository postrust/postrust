//! Reads, as PostgREST answers them: a filter on an embed's own embed, data
//! representations inside embeds, `like` operands, array casts, a function's
//! own columns shaped by `select`/filters/`order`, and a JSON path in an
//! embed's `order`.
//!
//! `DATABASE_URL` must name a superuser on a database with
//! `scripts/init-db.sql` loaded (for `web_anon`). Run with:
//!
//! ```text
//! cargo test --package postrust-server --test reads_conformance -- --ignored
//! cargo test --package postrust-server --features pg-socket --test reads_conformance -- --ignored
//! ```

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use axum::Router;
use postrust_core::AppConfig;
use postrust_server::{Builder, Host};
use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use sqlx::AssertSqlSafe;
use tower::ServiceExt;

const SCHEMA: &str = "reads_conformance";

fn database_url() -> String {
    std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/postrust_test".to_string())
}

async fn schema() {
    let s = SCHEMA;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url())
        .await
        .unwrap();
    let statements = [
        format!("DROP SCHEMA IF EXISTS {s} CASCADE"),
        format!("CREATE SCHEMA {s}"),
        format!("GRANT USAGE ON SCHEMA {s} TO web_anon"),
        // Embeds, three deep.
        format!("CREATE TABLE {s}.entities (id int PRIMARY KEY, name text)"),
        format!(
            "CREATE TABLE {s}.child_entities (id int PRIMARY KEY, name text, \
             parent_id int REFERENCES {s}.entities(id))"
        ),
        format!(
            "CREATE TABLE {s}.grandchild_entities (id int PRIMARY KEY, name text, \
             parent_id int REFERENCES {s}.child_entities(id))"
        ),
        format!("INSERT INTO {s}.entities VALUES (1, 'entity 1'), (2, 'entity 2')"),
        format!(
            "INSERT INTO {s}.child_entities VALUES (1, 'child 1', 1), (2, 'child 2', 1), \
             (3, 'child 3', 2)"
        ),
        // Only child 1 has a grandchild.
        format!("INSERT INTO {s}.grandchild_entities VALUES (1, 'grandchild 1', 1)"),
        // A data representation, as PostgREST's fixtures declare one. It is
        // in `public`: a cast's type is named in the catalog as the search
        // path would spell it, which is how the schema cache finds it.
        "DROP DOMAIN IF EXISTS public.rc_color CASCADE".to_string(),
        "DROP FUNCTION IF EXISTS public.rc_color(text)".to_string(),
        "DROP FUNCTION IF EXISTS public.rc_color(json)".to_string(),
        "DROP FUNCTION IF EXISTS public.rc_color_json(public.rc_color)".to_string(),
        "CREATE DOMAIN public.rc_color AS integer CHECK (VALUE >= 0 AND VALUE <= 16777215)"
            .to_string(),
        "CREATE FUNCTION public.rc_color(text) RETURNS public.rc_color LANGUAGE sql IMMUTABLE AS $$ \
         SELECT (('x' || lpad((CASE WHEN substring($1, 1, 1) = '#' THEN substring($1, 2) \
         ELSE $1 END), 8, '0'))::bit(32)::int)::public.rc_color $$"
            .to_string(),
        "CREATE FUNCTION public.rc_color(json) RETURNS public.rc_color LANGUAGE sql IMMUTABLE AS $$ \
         SELECT public.rc_color($1 #>> '{}') $$"
            .to_string(),
        "CREATE FUNCTION public.rc_color_json(public.rc_color) RETURNS json LANGUAGE sql IMMUTABLE \
         AS $$ SELECT to_json('#' || lpad(upper(to_hex($1)), 6, '0')) $$"
            .to_string(),
        "CREATE CAST (public.rc_color AS json) WITH FUNCTION public.rc_color_json(public.rc_color) \
         AS IMPLICIT"
            .to_string(),
        "CREATE CAST (json AS public.rc_color) WITH FUNCTION public.rc_color(json) AS IMPLICIT"
            .to_string(),
        "CREATE CAST (text AS public.rc_color) WITH FUNCTION public.rc_color(text) AS IMPLICIT"
            .to_string(),
        "GRANT EXECUTE ON FUNCTION public.rc_color(text), public.rc_color(json), \
         public.rc_color_json(public.rc_color) TO PUBLIC"
            .to_string(),
        format!(
            "CREATE TABLE {s}.todos (id int PRIMARY KEY, name text, label_color public.rc_color)"
        ),
        format!(
            "INSERT INTO {s}.todos VALUES (1, 'a', 0), (2, 'b', 255), (3, 'c', 1193046)"
        ),
        format!(
            "CREATE TABLE {s}.lists (id int PRIMARY KEY, name text, \
             first_id int REFERENCES {s}.todos(id))"
        ),
        format!("INSERT INTO {s}.lists VALUES (1, 'one', 1), (2, 'two', 3)"),
        // An enum whose order is not that of its letters.
        format!("CREATE TYPE {s}.stage AS ENUM ('todo', 'done', 'archived')"),
        format!("CREATE TABLE {s}.tasks (id int PRIMARY KEY, stage {s}.stage)"),
        format!("INSERT INTO {s}.tasks VALUES (1, 'done'), (2, 'todo'), (3, 'archived')"),
        format!(
            "CREATE FUNCTION {s}.all_tasks() RETURNS SETOF {s}.tasks LANGUAGE sql AS \
             $$ SELECT * FROM {s}.tasks $$"
        ),
        // Types whose text only PostgreSQL writes as it should be.
        format!("CREATE TABLE {s}.clocks (id int PRIMARY KEY, tz timetz, r real)"),
        format!("INSERT INTO {s}.clocks VALUES (1, '03:04:05+02', 0.1), (2, NULL, 'NaN')"),
        format!("CREATE TABLE {s}.rates (r real PRIMARY KEY, name text)"),
        format!("CREATE TABLE {s}.rated (id int, r real REFERENCES {s}.rates)"),
        format!("INSERT INTO {s}.rates VALUES (0.1, 'tenth')"),
        format!("INSERT INTO {s}.rated VALUES (1, 0.1)"),
        // Arrays and JSON.
        format!("CREATE TABLE {s}.arrays (id int PRIMARY KEY, nums int[], data jsonb)"),
        format!(
            "INSERT INTO {s}.arrays VALUES (1, '{{1,2,3}}', '{{\"k\": 3}}'), \
             (2, '{{4,5}}', '{{\"k\": 1}}'), (3, '{{}}', '{{\"k\": 2}}')"
        ),
        format!(
            "CREATE TABLE {s}.owners (id int PRIMARY KEY, name text)"
        ),
        format!("INSERT INTO {s}.owners VALUES (1, 'o')"),
        format!(
            "CREATE TABLE {s}.pets (id int PRIMARY KEY, owner_id int REFERENCES {s}.owners(id), \
             data jsonb)"
        ),
        format!(
            "INSERT INTO {s}.pets VALUES (1, 1, '{{\"rank\": 3}}'), (2, 1, '{{\"rank\": 1}}'), \
             (3, 1, '{{\"rank\": 2}}')"
        ),
        // Functions with their own columns, and the kinds that have none.
        format!("CREATE TYPE {s}.complex AS (r double precision, i double precision)"),
        format!(
            "CREATE FUNCTION {s}.returns_complex() RETURNS TABLE(id int, val {s}.complex) \
             LANGUAGE sql AS $$ SELECT 1, row(0.1, 0.5)::{s}.complex UNION \
             SELECT 2, row(0.2, 0.6)::{s}.complex UNION SELECT 3, row(0.3, 0.7)::{s}.complex $$"
        ),
        format!(
            "CREATE FUNCTION {s}.out_params(OUT a int, OUT b text) RETURNS record \
             LANGUAGE sql AS $$ SELECT 7, 'seven' $$"
        ),
        format!(
            "CREATE FUNCTION {s}.three_rows() RETURNS TABLE(n int, label text) LANGUAGE sql AS \
             $$ SELECT g, 'n' || g FROM generate_series(1, 3) g $$"
        ),
        // And rows of a type that no table in the cache has.
        format!("CREATE TYPE {s}.tagged AS (n int, tags text[], at timestamptz)"),
        format!(
            "CREATE FUNCTION {s}.tagged_rows() RETURNS SETOF {s}.tagged LANGUAGE sql AS \
             $$ VALUES (1, '{{a,b}}'::text[], '2026-01-02Z'::timestamptz), \
             (2, '{{c}}', '2025-01-02Z') $$"
        ),
        format!("CREATE TABLE {s}.\"Odd\" (n int, tags text[])"),
        format!("INSERT INTO {s}.\"Odd\" VALUES (1, '{{a}}')"),
        format!(
            "CREATE FUNCTION {s}.odd_rows() RETURNS SETOF {s}.\"Odd\" LANGUAGE sql AS \
             $$ SELECT * FROM {s}.\"Odd\" $$"
        ),
        format!("CREATE TABLE {s}.parts (n int, tags text[]) PARTITION BY RANGE (n)"),
        format!("CREATE TABLE {s}.part PARTITION OF {s}.parts FOR VALUES FROM (0) TO (9)"),
        format!("INSERT INTO {s}.parts VALUES (1, '{{p}}')"),
        format!(
            "CREATE FUNCTION {s}.part_rows() RETURNS SETOF {s}.part LANGUAGE sql AS \
             $$ SELECT * FROM {s}.part $$"
        ),
        // One in a schema that is not exposed, one that no role of the API may
        // read, and a type with fields of other types.
        format!("DROP SCHEMA IF EXISTS {s}_hidden CASCADE"),
        format!("CREATE SCHEMA {s}_hidden"),
        format!("CREATE TABLE {s}_hidden.secrets (id int, tags text[])"),
        format!("INSERT INTO {s}_hidden.secrets VALUES (1, '{{h}}'), (2, '{{i}}')"),
        format!(
            "CREATE FUNCTION {s}.hidden_rows() RETURNS SETOF {s}_hidden.secrets LANGUAGE sql \
             SECURITY DEFINER AS $$ SELECT * FROM {s}_hidden.secrets $$"
        ),
        // Tables that could be taken for what a function returns: one with the
        // name of a type in another schema, and one named as no type at all.
        format!("CREATE TABLE {s}.secrets (other int)"),
        format!("CREATE TABLE {s}.record (other int)"),
        format!("CREATE TYPE {s}.shade AS ENUM ('light', 'dark')"),
        format!(
            "CREATE TYPE {s}.painted AS (id int, shade {s}.shade, color public.rc_color, \
             span interval)"
        ),
        format!(
            "CREATE FUNCTION {s}.painted_rows() RETURNS SETOF {s}.painted LANGUAGE sql AS \
             $$ VALUES (1, 'dark'::{s}.shade, 255::public.rc_color, '1 day'::interval), \
             (2, 'light', 1, '2 days') $$"
        ),
        format!("CREATE FUNCTION {s}.answer() RETURNS int LANGUAGE sql AS $$ SELECT 42 $$"),
        format!(
            "CREATE FUNCTION {s}.all_todos() RETURNS SETOF {s}.todos LANGUAGE sql AS \
             $$ SELECT * FROM {s}.todos $$"
        ),
        // Functions of plain values, of types this server decodes and does not.
        format!("CREATE FUNCTION {s}.numbers() RETURNS SETOF int LANGUAGE sql AS $$ SELECT generate_series(1, 5) $$"),
        format!(
            "CREATE FUNCTION {s}.stages(lowest {s}.stage) RETURNS SETOF {s}.stage LANGUAGE sql AS \
             $$ SELECT v FROM unnest(enum_range(NULL::{s}.stage)) v WHERE v >= lowest $$"
        ),
        format!(
            "CREATE FUNCTION {s}.pairs() RETURNS SETOF int[] LANGUAGE sql AS \
             $$ VALUES ('{{1,2}}'::int[]), ('{{3,4}}') $$"
        ),
        format!("CREATE FUNCTION {s}.nothing() RETURNS void LANGUAGE sql AS $$ SELECT $$"),
        // Of a table's name, and of rows only the call tells the columns of.
        format!("CREATE FUNCTION {s}.pets() RETURNS int LANGUAGE sql AS $$ SELECT 5 $$"),
        format!("CREATE FUNCTION {s}.same(x anyelement DEFAULT ROW(1, 2)) RETURNS anyelement LANGUAGE sql AS $$ SELECT x $$"),
        format!("CREATE FUNCTION {s}.loose() RETURNS SETOF record LANGUAGE sql AS $$ VALUES (1, 'a') $$"),
        // Names that begin as an embed's do inside the statement.
        format!(
            "CREATE TABLE {s}.lookalikes (id int PRIMARY KEY, pgrst_spread_note text, \
             data jsonb, todo_id int REFERENCES {s}.todos(id))"
        ),
        format!(
            "INSERT INTO {s}.lookalikes VALUES (1, 'n', '{{\"pgrst_spread_k\": {{\"a\": 1}}}}', 2)"
        ),
        format!("GRANT SELECT ON ALL TABLES IN SCHEMA {s} TO web_anon"),
        format!("CREATE TABLE {s}.locked (id int, tags text[])"),
        format!("INSERT INTO {s}.locked VALUES (1, '{{l}}'), (2, '{{m}}')"),
        format!(
            "CREATE FUNCTION {s}.unlocked() RETURNS SETOF {s}.locked LANGUAGE sql \
             SECURITY DEFINER AS $$ SELECT * FROM {s}.locked $$"
        ),
        format!("GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA {s} TO web_anon"),
    ];
    for statement in statements {
        sqlx::query(AssertSqlSafe(statement))
            .execute(&pool)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
    }
}

async fn router(compat_mode: bool) -> Router {
    router_with(compat_mode, None).await
}

async fn router_with(compat_mode: bool, max_rows: Option<i64>) -> Router {
    let mut config = AppConfig::default();
    config.db_uri = database_url();
    config.db_schemas = vec![SCHEMA.to_string()];
    config.db_anon_role = Some("web_anon".to_string());
    config.db_pool_size = 2;
    config.compat_mode = compat_mode;
    config.db_aggregates_enabled = true;
    config.db_max_rows = max_rows;
    Builder::new(config, Host::SERVER)
        .build()
        .await
        .unwrap()
        .router
}

/// GET `path`, which is relative to the API root in either mode.
async fn get(router: &Router, compat_mode: bool, path: &str) -> (StatusCode, Value) {
    let response = send(router, compat_mode, path, &[]).await;
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
    (status, body)
}

async fn send(
    router: &Router,
    compat_mode: bool,
    path: &str,
    headers: &[(&str, &str)],
) -> Response {
    let prefix = if compat_mode { "" } else { "/api" };
    // The paths are written as a client would type them; the wire wants the
    // characters a URI does not allow escaped.
    let escaped: String = path
        .chars()
        .map(|c| match c {
            ' ' | '{' | '}' | '>' | '<' | '"' | '|' | '\\' | '^' | '`' => {
                format!("%{:02X}", c as u8)
            }
            other => other.to_string(),
        })
        .collect();
    let mut request = Request::get(format!("{prefix}{escaped}"));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request.body(Body::empty()).unwrap();
    router.clone().oneshot(request).await.unwrap()
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn reads_match_postgrest() {
    schema().await;

    for compat in [true, false] {
        let router = router(compat).await;
        let ask = |path: &'static str| {
            let router = router.clone();
            async move { get(&router, compat, path).await }
        };

        // C2: whether an embed's own embed matched, filtered at depth.
        let (status, body) = ask(
            "/entities?select=name,child_entities(name,grandchild_entities())\
             &child_entities.grandchild_entities=not.is.null&child_entities=not.is.null&order=id",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "compat={compat} {body}");
        assert_eq!(
            body,
            json!([{"name": "entity 1", "child_entities": [{"name": "child 1"}]}]),
            "compat={compat}"
        );
        let (status, body) = ask(
            "/entities?select=name,child_entities(name,grandchild_entities())\
             &child_entities.grandchild_entities=is.null&order=id",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "compat={compat} {body}");
        assert_eq!(
            body,
            json!([
                {"name": "entity 1", "child_entities": [{"name": "child 2"}]},
                {"name": "entity 2", "child_entities": [{"name": "child 3"}]},
            ]),
            "compat={compat}"
        );
        // And as a logic tree at the nested path.
        let (status, body) = ask(
            "/entities?select=name,child_entities(name,grandchild_entities())\
             &child_entities.or=(grandchild_entities.not.is.null,grandchild_entities.is.null)&order=id",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "compat={compat} {body}");
        assert_eq!(
            body[0]["child_entities"],
            json!([{"name": "child 1"}, {"name": "child 2"}]),
            "compat={compat}"
        );
        let (_, body) = ask(
            "/entities?select=name,child_entities(name,grandchild_entities())\
             &child_entities.and=(grandchild_entities.not.is.null)&order=id",
        )
        .await;
        assert_eq!(
            body[0]["child_entities"],
            json!([{"name": "child 1"}]),
            "compat={compat}"
        );

        // C4: a filter in an embed reads its value in the column's spelling,
        // so `#000100` is 256 and no row has it.
        let (status, body) =
            ask("/lists?select=id,todos(label_color)&todos.label_color=neq.%23000000&order=id")
                .await;
        assert_eq!(status, StatusCode::OK, "compat={compat} {body}");
        assert_eq!(
            body,
            json!([
                {"id": 1, "todos": null},
                {"id": 2, "todos": {"label_color": "#123456"}},
            ]),
            "compat={compat}"
        );
        let (_, body) =
            ask("/lists?select=id,todos(label_color)&todos.or=(label_color.eq.%23123456)&order=id")
                .await;
        assert_eq!(body[0]["todos"], Value::Null, "compat={compat} {body}");
        assert_eq!(
            body[1]["todos"],
            json!({"label_color": "#123456"}),
            "compat={compat}"
        );

        // C5: `*` in an embed renders a represented column through its
        // function, as an explicit field does.
        let (_, body) = ask("/lists?select=id,todos(*)&order=id").await;
        assert_eq!(
            body[1]["todos"],
            json!({"id": 3, "name": "c", "label_color": "#123456"}),
            "compat={compat}"
        );

        // A `$1` in a like pattern inside an embed is text, not a placeholder.
        let (status, body) =
            ask("/lists?select=id,todos(name)&todos.name=like.*%241*&todos.id=eq.1&order=id").await;
        assert_eq!(status, StatusCode::OK, "compat={compat} {body}");
        assert_eq!(body[0]["todos"], Value::Null, "compat={compat} {body}");

        // C3: like and ilike take their operand untyped, in every spelling.
        let (status, body) = ask("/todos?select=name&name=like.*&order=id").await;
        assert_eq!(status, StatusCode::OK, "compat={compat} {body}");
        assert_eq!(body.as_array().unwrap().len(), 3);
        let (_, body) = ask("/todos?select=id&name=ilike.A&order=id").await;
        assert_eq!(body, json!([{"id": 1}]), "compat={compat}");
        let (_, body) = ask("/todos?select=id&name=like(any).{a,b}&order=id").await;
        assert_eq!(body, json!([{"id": 1}, {"id": 2}]), "compat={compat}");
        let (_, body) = ask("/todos?select=id&name=not.like(all).{*,a}&order=id").await;
        assert_eq!(body, json!([{"id": 2}, {"id": 3}]), "compat={compat}");
        let (status, _) = ask("/todos?select=id&name=like.it%27s").await;
        assert_eq!(status, StatusCode::OK, "compat={compat}");
        if compat {
            let (status, body) = ask("/todos?select=id,name&label_color=ilike.%23*100").await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
            assert_eq!(body["code"], "42883", "{body}");
            let message = body["message"].as_str().unwrap();
            assert!(
                message.starts_with("operator does not exist: ")
                    && message.ends_with("~~* unknown"),
                "{body}"
            );
        }

        // C6: a cast to an array type comes back as an array.
        let (_, body) = ask("/arrays?select=id,nums::_int4&order=id").await;
        assert_eq!(
            body,
            json!([
                {"id": 1, "nums": [1, 2, 3]},
                {"id": 2, "nums": [4, 5]},
                {"id": 3, "nums": []},
            ]),
            "compat={compat}"
        );
        let (_, body) = ask("/arrays?select=id::int,total:id::text&id=eq.1").await;
        assert_eq!(body, json!([{"id": 1, "total": "1"}]), "compat={compat}");

        // C8: an embed's order carries the JSON path.
        let (status, body) = ask("/owners?select=id,pets(id)&pets.order=data->>rank.desc").await;
        assert_eq!(status, StatusCode::OK, "compat={compat} {body}");
        assert_eq!(
            body[0]["pets"],
            json!([{"id": 1}, {"id": 3}, {"id": 2}]),
            "compat={compat}"
        );
        let (_, body) = ask("/owners?select=id,pets(id)&pets.order=data->>rank.asc").await;
        assert_eq!(
            body[0]["pets"],
            json!([{"id": 2}, {"id": 3}, {"id": 1}]),
            "compat={compat}"
        );

        // A quoted name in `order`, and a quoted JSON key anywhere.
        for (path, ids) in [
            ("/arrays?select=id&order=\"id\".desc", [3, 2, 1]),
            ("/arrays?select=id&order=\"data\"->\"k\"", [2, 3, 1]),
            ("/arrays?select=id&\"data\"->\"k\"=gt.0&order=id", [1, 2, 3]),
        ] {
            let (status, body) = ask(path).await;
            assert_eq!(status, StatusCode::OK, "compat={compat} {path} {body}");
            assert_eq!(
                body,
                json!(ids.map(|id| json!({"id": id}))),
                "compat={compat} {path}"
            );
        }
        let (_, body) = ask("/arrays?select=data->\"k\"&id=eq.1").await;
        assert_eq!(body, json!([{"k": 3}]), "compat={compat}");
        let (_, body) = ask("/owners?select=id,pets(id)&pets.order=\"data\"->\"rank\".desc").await;
        assert_eq!(
            body[0]["pets"],
            json!([{"id": 1}, {"id": 3}, {"id": 2}]),
            "compat={compat}"
        );
        // A column, or a key of a JSON value, named like a spread is no spread.
        let row = json!({"pgrst_spread_note": "n", "data": {"pgrst_spread_k": {"a": 1}}});
        let (_, body) = ask("/lookalikes?select=pgrst_spread_note,data").await;
        assert_eq!(body, json!([row]), "compat={compat}");
        let (_, body) = ask("/lookalikes?select=pgrst_spread_note,data,...todos(name)").await;
        let mut spread = row.clone();
        spread["name"] = json!("b");
        assert_eq!(body, json!([spread]), "compat={compat}");
        let (_, body) = ask("/todos?select=lookalikes(pgrst_spread_note,data)&id=eq.2").await;
        assert_eq!(body, json!([{"lookalikes": [row]}]), "compat={compat}");

        // C1: a malformed JSON operand says where and what.
        let (status, body) = ask("/arrays?select=data->>--34").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "compat={compat}");
        assert_eq!(
            body,
            json!({
                "code": "PGRST100",
                "message": "\"failed to parse select parameter (data->>--34)\" (line 1, column 9)",
                "details": "unexpected \"-\" expecting digit",
                "hint": null,
            }),
            "compat={compat}"
        );
        let (status, body) = ask("/arrays?select=data->(x").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "compat={compat}");
        assert_eq!(
            body["message"], "\"failed to parse select parameter (data->(x)\" (line 1, column 7)",
            "compat={compat}"
        );

        // C9: text left over after the last select item.
        let (status, body) = ask("/entities?select=name,child_entities(id))&order=id").await;
        match compat {
            true => {
                assert_eq!(status, StatusCode::OK, "{body}");
                assert_eq!(body.as_array().unwrap().len(), 2);
            }
            false => {
                assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
                assert_eq!(body["code"], "PGRST100", "{body}");
            }
        }
        let (status, _) = ask("/entities?select=name,").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "compat={compat}");

        // C10: a select column the table does not have.
        let (status, body) = ask("/todos?select=id,banana").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "compat={compat}");
        match compat {
            true => {
                assert_eq!(body["code"], "42703", "{body}");
                assert_eq!(
                    body["message"], "column todos.banana does not exist",
                    "{body}"
                );
                assert_eq!(body["details"], Value::Null);
                assert_eq!(body["hint"], Value::Null);
            }
            false => assert_eq!(body["code"], "PGRST204", "{body}"),
        }

        // C7: a function's own columns are shaped like a table's.
        let (status, body) =
            ask("/rpc/returns_complex?select=val->r&val->i=gt.0.5&order=val->>i.desc").await;
        assert_eq!(status, StatusCode::OK, "compat={compat} {body}");
        assert_eq!(body, json!([{"r": 0.3}, {"r": 0.2}]), "compat={compat}");

        let (_, body) = ask("/rpc/three_rows").await;
        assert_eq!(body.as_array().unwrap().len(), 3, "compat={compat} {body}");
        assert_eq!(body[0], json!({"n": 1, "label": "n1"}), "compat={compat}");
        let (_, body) = ask("/rpc/three_rows?select=label&n=gt.1&order=n.desc").await;
        assert_eq!(
            body,
            json!([{"label": "n3"}, {"label": "n2"}]),
            "compat={compat}"
        );
        let (_, body) = ask("/rpc/three_rows?limit=1&order=n.desc").await;
        assert_eq!(body, json!([{"n": 3, "label": "n3"}]), "compat={compat}");
        let (_, body) = ask("/rpc/three_rows?select=n::text&n=eq.2").await;
        assert_eq!(body, json!([{"n": "2"}]), "compat={compat}");

        // Ordered by the column, whatever the answer has under its name: the
        // enum rendered as JSON, or another column altogether.
        for rows in ["/tasks", "/rpc/all_tasks"] {
            for (query, expected) in [
                (
                    "select=stage&order=stage",
                    json!([{"stage": "todo"}, {"stage": "done"}, {"stage": "archived"}]),
                ),
                (
                    "order=stage.desc&limit=1",
                    json!([{"id": 3, "stage": "archived"}]),
                ),
                (
                    "select=id:stage&order=id",
                    json!([{"id": "done"}, {"id": "todo"}, {"id": "archived"}]),
                ),
                (
                    "select=stage,id.count()&order=stage&limit=1",
                    json!([{"stage": "todo", "count": 1}]),
                ),
            ] {
                let (status, body) = get(&router, compat, &format!("{rows}?{query}")).await;
                assert_eq!(status, StatusCode::OK, "compat={compat} {body}");
                assert_eq!(body, expected, "compat={compat} {rows}?{query}");
            }
        }

        // A name that only the select gives is none to order by.
        for query in [
            "select=x:stage&order=x",
            "select=total:id.count()&order=total",
        ] {
            let (status, body) = get(&router, compat, &format!("/tasks?{query}")).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "compat={compat} {query} {body}"
            );
        }
        // A `timetz` was null, and a `real` 0.10000000149011612.
        let (_, body) = ask("/clocks?order=id").await;
        assert_eq!(
            body,
            json!([{"id": 1, "tz": "03:04:05+02", "r": 0.1}, {"id": 2, "tz": null, "r": "NaN"}]),
            "compat={compat}"
        );
        // So were they as the result of an aggregate, and an array still was.
        let (status, body) =
            ask("/clocks?select=tz.max(),s:r.min(),n:r.min()::float4&id=eq.1").await;
        assert_eq!(status, StatusCode::OK, "compat={compat} {body}");
        assert_eq!(
            body,
            json!([{"max": "03:04:05+02", "s": 0.1, "n": 0.1}]),
            "compat={compat}"
        );
        for (query, expected) in [
            ("select=count()::real", json!([{"count": 2}])),
            (
                "select=tz::timetz.max(),r::real.min()",
                json!([{"max": "03:04:05+02", "min": 0.1}]),
            ),
            // In the order of the type, which for a `real` ends with NaN, and
            // for JSON begins with what is text.
            ("select=r&order=r", json!([{"r": 0.1}, {"r": "NaN"}])),
            ("select=r&order=r.desc&limit=1", json!([{"r": "NaN"}])),
        ] {
            let (status, body) = get(&router, compat, &format!("/clocks?{query}")).await;
            assert_eq!(status, StatusCode::OK, "compat={compat} {query} {body}");
            assert_eq!(body, expected, "compat={compat} {query}");
        }
        let (_, body) = ask("/arrays?select=nums.max(),c:nums.count()").await;
        assert_eq!(body, json!([{"max": [4, 5], "c": 3}]), "compat={compat}");
        // An embed is joined on the value, and not on how it is rendered.
        let (_, body) = ask("/rated?select=r,rates(*)").await;
        assert_eq!(
            body,
            json!([{"r": 0.1, "rates": {"r": 0.1, "name": "tenth"}}]),
            "compat={compat}"
        );
        let (_, body) = ask("/clocks?select=a:tz::timetz,b:r::float4&id=eq.1").await;
        assert_eq!(
            body,
            json!([{"a": "03:04:05+02", "b": 0.1}]),
            "compat={compat}"
        );

        // C8: a column of an embed is cast and reached into as one of the
        // table itself. Both were ignored, and the whole column came.
        for (path, expected) in [
            (
                "/lists?select=id,todos(id::text,n:label_color::text)&id=eq.2",
                json!([{"id": 2, "todos": {"id": "3", "n": "\"#123456\""}}]),
            ),
            (
                "/pets?select=id,owners(id,name::varchar)&id=eq.1",
                json!([{"id": 1, "owners": {"id": 1, "name": "o"}}]),
            ),
            (
                "/owners?select=pets(data->rank,r:data->>rank,s:data->>rank::int)&pets.id=eq.1",
                json!([{"pets": [{"rank": 3, "r": "3", "s": 3}]}]),
            ),
            (
                "/lists?select=id,...todos(n:id::text,name)&id=eq.2",
                json!([{"id": 2, "n": "3", "name": "c"}]),
            ),
            (
                "/owners?select=pets(count::text)",
                json!([{"pets": [{"count": "3"}]}]),
            ),
            (
                "/owners?select=id,...pets(data->>rank)&pets.order=id",
                json!([{"id": 1, "rank": ["3", "1", "2"]}]),
            ),
        ] {
            let (status, body) = ask(path).await;
            assert_eq!(status, StatusCode::OK, "compat={compat} {path} {body}");
            assert_eq!(body, expected, "compat={compat} {path}");
        }
        // The rows of any other row type are read as a table's. A field this server does not
        // decode itself was null, and what was asked of the rows was ignored.
        for (query, expected) in [
            (
                "select=n,tags&order=n",
                json!([{"n": 1, "tags": ["a", "b"]}, {"n": 2, "tags": ["c"]}]),
            ),
            ("select=n&tags=cs.{c}", json!([{"n": 2}])),
            ("select=n&tags=eq.{a,b}", json!([{"n": 1}])),
            ("select=n&at=lt.2025-06-01T00:00:00Z", json!([{"n": 2}])),
            (
                "select=at,n.sum()&order=at&limit=1",
                json!([{"at": "2025-01-02T00:00:00+00:00", "sum": 2}]),
            ),
        ] {
            let path = format!("/rpc/tagged_rows?{query}");
            let (status, body) = get(&router, compat, &path).await;
            assert_eq!(status, StatusCode::OK, "compat={compat} {path} {body}");
            assert_eq!(body, expected, "compat={compat} {path}");
        }
        let (status, _) = ask("/rpc/tagged_rows?select=nope").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "compat={compat}");
        let (_, body) = ask("/rpc/odd_rows").await;
        assert_eq!(body, json!([{"n": 1, "tags": ["a"]}]), "compat={compat}");
        let (_, body) = ask("/rpc/part_rows").await;
        assert_eq!(body, json!([{"n": 1, "tags": ["p"]}]), "compat={compat}");
        for (path, expected) in [
            (
                "/rpc/hidden_rows?select=tags&id=eq.1",
                json!([{"tags": ["h"]}]),
            ),
            (
                "/rpc/unlocked?select=tags&id=eq.2",
                json!([{"tags": ["m"]}]),
            ),
            (
                "/rpc/painted_rows?select=id&shade=eq.dark",
                json!([{"id": 1}]),
            ),
            (
                "/rpc/painted_rows?select=id&span=gt.1 day",
                json!([{"id": 2}]),
            ),
            (
                "/rpc/painted_rows?select=id&order=shade",
                json!([{"id": 2}, {"id": 1}]),
            ),
            // A field's domain is not written as a column's is.
            (
                "/rpc/painted_rows?select=color&color=eq.255",
                json!([{"color": 255}]),
            ),
        ] {
            let (status, body) = ask(path).await;
            assert_eq!(status, StatusCode::OK, "compat={compat} {path} {body}");
            assert_eq!(body, expected, "compat={compat} {path}");
        }

        // OUT parameters: one row.
        let (_, plain) = ask("/rpc/out_params").await;
        let (_, shaped) = ask("/rpc/out_params?select=b").await;
        match compat {
            true => {
                assert_eq!(plain, json!({"a": 7, "b": "seven"}));
                assert_eq!(shaped, json!({"b": "seven"}));
            }
            false => {
                assert_eq!(plain, json!([{"a": 7, "b": "seven"}]));
                assert_eq!(shaped, json!([{"b": "seven"}]));
            }
        }
        let (_, body) = ask("/rpc/out_params?select=a&b=eq.nope").await;
        assert!(
            body == json!([]) || body == Value::Null,
            "compat={compat} {body}"
        );

        // A scalar and a table function are unchanged.
        let (_, body) = ask("/rpc/answer").await;
        match compat {
            true => assert_eq!(body, json!(42)),
            false => assert_eq!(body, json!([{"answer": 42}])),
        }

        // Plain values are rows of one column, named after the function.
        for (path, function, expected) in [
            ("/rpc/numbers", "numbers", json!([1, 2, 3, 4, 5])),
            ("/rpc/numbers?limit=2&offset=1", "numbers", json!([2, 3])),
            ("/rpc/numbers?limit=0", "numbers", json!([])),
            (
                "/rpc/numbers?order=numbers.desc&limit=2",
                "numbers",
                json!([5, 4]),
            ),
            ("/rpc/numbers?numbers=gt.3", "numbers", json!([4, 5])),
            (
                "/rpc/numbers?or=(numbers.eq.1,numbers.eq.3)",
                "numbers",
                json!([1, 3]),
            ),
            ("/rpc/numbers?select=numbers&limit=1", "numbers", json!([1])),
            // Those of a type this server does not decode too. An argument is
            // no filter, whatever its value looks like.
            (
                "/rpc/stages?lowest=done&order=stages.desc",
                "stages",
                json!(["archived", "done"]),
            ),
            (
                "/rpc/stages?lowest=todo&stages=neq.done",
                "stages",
                json!(["todo", "archived"]),
            ),
            ("/rpc/pairs?offset=1", "pairs", json!([[3, 4]])),
        ] {
            let (status, body) = ask(path).await;
            assert_eq!(status, StatusCode::OK, "compat={compat} {path} {body}");
            let rows = match compat {
                true => expected,
                false => {
                    let named = |value: &Value| json!({ function: value });
                    expected.as_array().unwrap().iter().map(named).collect()
                }
            };
            assert_eq!(body, rows, "compat={compat} {path}");
        }
        // A name that is not that one is refused, as over a table.
        for path in [
            "/rpc/numbers?select=nope",
            "/rpc/numbers?nope=eq.1",
            "/rpc/numbers?order=nope",
            "/rpc/answer?nope=eq.1",
        ] {
            let (status, body) = ask(path).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "compat={compat} {path} {body}"
            );
        }
        // What has no such column is answered as it was.
        let (status, _) = ask("/rpc/nothing?limit=1").await;
        assert_eq!(status, StatusCode::NO_CONTENT, "compat={compat}");
        for (path, expected) in [
            ("/rpc/loose", json!({"column1": 1, "column2": "a"})),
            ("/rpc/same", json!({"f1": 1, "f2": 2})),
        ] {
            let (status, body) = ask(path).await;
            assert_eq!(status, StatusCode::OK, "compat={compat} {path} {body}");
            let found = body.to_string().contains(&expected.to_string());
            assert!(found, "compat={compat} {path} {body}");
        }
        // One with the name of a table is not that table.
        let geojson = [("Accept", "application/geo+json")];
        let response = send(&router, compat, "/rpc/pets", &geojson).await;
        assert_eq!(response.status(), StatusCode::OK, "compat={compat}");

        // A range is of its rows, and says so.
        let range = [("Range", "1-2"), ("Prefer", "count=exact")];
        let response = send(&router, compat, "/rpc/numbers", &range).await;
        assert_eq!(
            response.headers()["content-range"],
            "1-2/5",
            "compat={compat}"
        );

        // The server's ceiling holds for them.
        let few = router_with(compat, Some(2)).await;
        let (_, body) = get(&few, compat, "/rpc/numbers").await;
        assert_eq!(body.as_array().unwrap().len(), 2, "compat={compat} {body}");

        let (_, body) = ask("/rpc/all_todos?select=id,name&id=gt.1&order=id.desc").await;
        assert_eq!(
            body,
            json!([{"id": 3, "name": "c"}, {"id": 2, "name": "b"}]),
            "compat={compat}"
        );
        let (_, body) = ask("/rpc/all_todos?select=label_color&id=eq.3").await;
        assert_eq!(body, json!([{"label_color": "#123456"}]), "compat={compat}");
    }
}
