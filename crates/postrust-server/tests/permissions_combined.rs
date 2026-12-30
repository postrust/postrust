//! What 5.0.0 added, held to a role's permissions in combination: streams,
//! null conditions, presets, `backend_only`, `validate_input`, functions of
//! one row and exact numbers, each on every road a request can take to it.
//! What each does alone is tested where it lives.
//!
//! `DATABASE_URL` must name a superuser of a database with
//! `scripts/init-db.sql` loaded:
//!
//! ```text
//! cargo test -p postrust-server --features graphql --test permissions_combined -- --ignored
//! ```

#![cfg(feature = "graphql")]

#[allow(dead_code)]
mod socket;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use jsonwebtoken::{encode, EncodingKey, Header};
use postrust_core::AppConfig;
use postrust_server::{build, Host};
use serde_json::{json, Value};
use socket::{listen, Socket};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tower::ServiceExt;

const SECRET: &str = "reallyreallyreallyreallyverysafe";
const ADMIN: &str = "s3cret";

/// The permission document reaches `build` through the environment, which the
/// tests of this process share.
static BUILDING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A server over a schema of the test's own. `$S` stands for its name.
struct Server {
    app: Router,
    pool: sqlx::PgPool,
    schema: &'static str,
}

/// User 2 owns notes 1, 3 and 5 and user 3 notes 2 and 4.
const TABLES: &str = r#"
    CREATE TABLE "$S".authors (id int PRIMARY KEY, tenant int NOT NULL, name text NOT NULL);
    CREATE TABLE "$S".notes (
        id int PRIMARY KEY, author_id int REFERENCES "$S".authors, owner int NOT NULL,
        slug text NOT NULL CONSTRAINT notes_slug_key UNIQUE, body text, secret text,
        amount numeric, tags text[]);
    INSERT INTO "$S".authors VALUES (1, 2, 'one'), (2, 3, 'two');
    INSERT INTO "$S".notes VALUES
        (1, 1, 2, 'a', 'a', 'hidden', 1, '{red}'), (2, 2, 3, 'b', 'b', 'hidden', 2, '{blue}'),
        (3, 1, 2, 'c', 'c', 'hidden', 3, '{red,blue}'), (4, 2, 3, 'd', 'd', 'hidden', 4, '{}'),
        (5, 1, 2, 'e', 'e', 'hidden', 5, NULL);"#;

impl Server {
    async fn new(schema: &'static str, more: &str, document: Value) -> Self {
        Self::set(schema, more, &document.to_string(), &[]).await
    }

    /// `document` is one, or the path of a file with one in.
    async fn set(
        schema: &'static str,
        more: &str,
        document: &str,
        settings: &[(&str, &str)],
    ) -> Self {
        let mut config = AppConfig::default();
        config.db_uri = std::env::var("DATABASE_URL").expect("DATABASE_URL");
        config.db_schemas = vec![schema.to_string()];
        config.db_anon_role = Some("web_anon".to_string());
        config.jwt_secret = Some(SECRET.to_string());
        config.hasura_admin_secret = Some(ADMIN.to_string());
        config.db_pool_size = 4;
        // So that one test's reload is not another's.
        config.db_channel = schema.to_string();
        config.db_channel_enabled = true;

        let pool = sqlx::PgPool::connect(&config.db_uri).await.unwrap();
        let ddl = format!(
            r#"DROP SCHEMA IF EXISTS "$S" CASCADE; CREATE SCHEMA "$S"; {TABLES} {more};
               GRANT USAGE ON SCHEMA "$S" TO web_user, web_anon;
               GRANT ALL ON ALL TABLES IN SCHEMA "$S" TO web_user, web_anon;"#
        )
        .replace("$S", schema);
        sqlx::raw_sql(sqlx::AssertSqlSafe(ddl))
            .execute(&pool)
            .await
            .unwrap();

        let _building = BUILDING.lock().await;
        std::env::set_var("PGRST_GRAPHQL_METADATA", document.replace("$S", schema));
        for (name, value) in settings {
            std::env::set_var(name, value);
        }
        // So that nothing here is answered because time went by.
        std::env::set_var("PGRST_SUBSCRIPTION_REFRESH", "3600");
        let app = build(config, Host::SERVER).await.expect("build").router;
        std::env::remove_var("PGRST_GRAPHQL_METADATA");
        std::env::remove_var("PGRST_SUBSCRIPTION_REFRESH");
        for (name, _) in settings {
            std::env::remove_var(name);
        }
        Self { app, pool, schema }
    }

    /// Ask as user 2, in role `user`.
    async fn ask(&self, query: &str) -> Value {
        self.post(query, &[("authorization", &bearer("user"))])
            .await
    }

    async fn post(&self, query: &str, headers: &[(&str, &str)]) -> Value {
        let mut request = Request::post("/v1/graphql").header("content-type", "application/json");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let body = Body::from(json!({ "query": query }).to_string());
        let (_, body) = send(&self.app, request.body(body).unwrap()).await;
        serde_json::from_str(&body).unwrap()
    }

    /// What one value of the database is, as text.
    async fn sql(&self, query: &str) -> Option<String> {
        let query = query.replace("$S", self.schema);
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT ({query})::text")))
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn fields(&self, type_name: &str) -> Vec<String> {
        let answer = self
            .ask(&format!(
                r#"{{ __type(name: "{type_name}") {{ fields {{ name }} inputFields {{ name }} }} }}"#
            ))
            .await;
        ["fields", "inputFields"]
            .iter()
            .filter_map(|kind| answer["data"]["__type"][kind].as_array())
            .flatten()
            .map(|field| field["name"].as_str().unwrap().to_string())
            .collect()
    }

    async fn socket(&self) -> Socket {
        let address = listen(&self.app).await;
        Socket::ready(address, json!({"Authorization": bearer("user")})).await
    }

    /// Everything a stream sends of its root field, until it is quiet.
    async fn stream(&self, query: &str) -> Vec<Vec<Value>> {
        let mut socket = self.socket().await;
        socket.subscribe("s", json!({ "query": query })).await;
        let mut batches = Vec::new();
        while let Ok(message) =
            tokio::time::timeout(Duration::from_millis(1500), socket.message()).await
        {
            assert_eq!(message["type"], "next", "{query}: {message}");
            let data = message["payload"]["data"]
                .as_object()
                .unwrap_or_else(|| panic!("{query}: {message}"));
            batches.push(data.values().next().unwrap().as_array().unwrap().clone());
        }
        batches
    }
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, String) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

fn bearer(role: &str) -> String {
    let claims = json!({
        "role": "web_user", "x-hasura-default-role": role, "x-hasura-allowed-roles": [role],
        "x-hasura-user-id": "2", "exp": 4_102_444_800_u64,
    });
    let key = EncodingKey::from_secret(SECRET.as_bytes());
    format!(
        "Bearer {}",
        encode(&Header::default(), &claims, &key).unwrap()
    )
}

fn own() -> Value {
    json!({"owner": {"_eq": "X-Hasura-User-Id"}})
}

/// A document giving role `user` these permissions on the two tables.
fn document(authors: Value, notes: Value) -> Value {
    json!({"tables": {
        "$S.authors": {"name": "authors", "permissions": {"user": authors}},
        "$S.notes": {"name": "notes", "permissions": {"user": notes}},
    }})
}

fn ids(batches: &[Vec<Value>]) -> Vec<i64> {
    let rows = batches.iter().flatten();
    rows.map(|row| row["id"].as_i64().unwrap()).collect()
}

fn refused(answer: &Value) -> bool {
    answer["data"].is_null() && answer["errors"][0]["message"].is_string()
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_stream_shows_a_role_its_own_rows_and_columns() {
    let server = Server::new(
        "combined_stream",
        "",
        document(
            json!({}),
            json!({"select": {"columns": ["id", "slug", "owner"], "filter": own()}}),
        ),
    )
    .await;
    let sent = server
        .stream(
            "subscription { notes_stream(batch_size: 2, cursor: {initial_value: {id: 0}}) { id } }",
        )
        .await;
    assert_eq!(ids(&sent), [1, 3, 5]);
    // A `where` narrows what the role may read, and does not replace it.
    let sent = server
        .stream(
            "subscription { notes_stream(batch_size: 9, where: {_or: [{owner: {_eq: 3}}, {id: {_eq: 3}}]},
                 cursor: {initial_value: {id: 0}}) { id } }",
        )
        .await;
    assert_eq!(ids(&sent), [3]);

    // A column it cannot read is one it cannot find the value of either.
    let cursor = server.fields("notes_stream_cursor_value_input").await;
    assert_eq!(cursor, ["id", "owner", "slug"]);
    let mut socket = server.socket().await;
    for (n, query) in [
        r#"subscription { notes_stream(batch_size: 1, cursor: {initial_value: {secret: "a"}}) { id } }"#,
        "subscription { notes_stream(batch_size: 1, cursor: {initial_value: {id: 0}}) { secret } }",
        r#"subscription { notes_stream(batch_size: 1, where: {secret: {_gt: "a"}}, cursor: {initial_value: {id: 0}}) { id } }"#,
        "subscription { notes_stream(batch_size: 1, where: {id: {_eq: null}}, cursor: {initial_value: {id: 0}}) { id } }",
    ]
    .iter()
    .enumerate()
    {
        socket.subscribe(&n.to_string(), json!({ "query": query })).await;
        let answer = socket.message().await;
        assert!(answer.to_string().contains("validation-failed"), "{query}: {answer}");
        // The `complete` after an error sent as an answer.
        if answer["type"] == "next" {
            socket.message().await;
        }
    }
}

/// A role's row limit makes a batch smaller, and is not the end of the rows.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_stream_reads_on_when_the_roles_limit_is_below_its_batch() {
    let server = Server::new(
        "combined_stream_limit",
        "",
        document(
            json!({}),
            json!({"select": {"columns": "*", "filter": {}, "limit": 2}}),
        ),
    )
    .await;
    let sent = server
        .stream("subscription { notes_stream(batch_size: 10, cursor: {initial_value: {id: 0}}) { id } }")
        .await;
    assert!(sent.iter().all(|batch| batch.len() <= 2), "{sent:?}");
    assert_eq!(ids(&sent), [1, 2, 3, 4, 5]);
}

/// The cursor is the last row's value and has to come back as it was, to the
/// last digit: a rounded one repeats a row or leaves one out.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_streams_cursor_keeps_every_digit() {
    let types = [
        (
            "big",
            "bigint",
            ["9007199254740992", "9007199254740993", "9007199254740994"],
        ),
        (
            "num",
            "numeric",
            [
                "1.00000000000000000001",
                "1.00000000000000000002",
                "1.00000000000000000003",
            ],
        ),
        (
            "dbl",
            "float8",
            ["0.1", "0.30000000000000004", "0.3000000000000001"],
        ),
        (
            "at",
            "timestamptz",
            [
                "2026-01-01 00:00:00.000001+00",
                "2026-01-01 00:00:00.000002+00",
                "2026-01-01 00:00:00.000003+00",
            ],
        ),
        (
            "ts",
            "timestamp",
            [
                "2026-01-01 00:00:00.000001",
                "2026-01-01 00:00:00.000002",
                "2026-01-01 00:00:00.000003",
            ],
        ),
        ("dy", "date", ["2026-01-01", "2026-01-02", "2026-01-03"]),
        (
            "uid",
            "uuid",
            [
                "00000000-0000-0000-0000-000000000001",
                "00000000-0000-0000-0000-000000000002",
                "00000000-0000-0000-0000-000000000003",
            ],
        ),
        ("txt", "text", ["1", "2", "it's"]),
    ];
    let columns: Vec<String> = types.iter().map(|(n, t, _)| format!("{n} {t}")).collect();
    let rows: Vec<String> = (0..3)
        .map(|row| {
            let values = types
                .iter()
                .map(|(_, _, v)| format!("'{}'", v[row].replace('\'', "''")));
            format!("({}, {})", row + 1, values.collect::<Vec<_>>().join(", "))
        })
        .collect();
    let server = Server::new(
        "combined_stream_types",
        &format!(
            r#"CREATE TABLE "$S".ticks (id int, {}); INSERT INTO "$S".ticks VALUES {}"#,
            columns.join(", "),
            rows.join(", ")
        ),
        json!({"tables": {"$S.ticks": {"name": "ticks", "permissions": {"user": {
            "select": {"columns": "*", "filter": {}}}}}}}),
    )
    .await;
    let mut wrong = Vec::new();
    for (column, _, values) in &types {
        let first = match *column {
            "big" | "num" | "dbl" => values[0].to_string(),
            _ => format!("\"{}\"", values[0]),
        };
        // From the first value, one row at a time, by a column not asked for.
        let sent = server
            .stream(&format!(
                "subscription {{ ticks_stream(batch_size: 1, cursor: {{initial_value: {{{column}: {first}}}}}) {{ id }} }}"
            ))
            .await;
        if ids(&sent) != [2, 3] {
            wrong.push(format!("{column}: {sent:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    // Nor does another column answered under the cursor's name move it.
    let sent = server
        .stream("subscription { ticks_stream(batch_size: 1, cursor: {initial_value: {id: 0}}) { id: big other: id } }")
        .await;
    assert_eq!(sent.len(), 3, "{sent:?}");
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn root_field_lists_decide_on_streams_and_live_queries_apart() {
    for (n, (listed, roots)) in [
        (
            json!(null),
            vec!["notes", "notes_aggregate", "notes_by_pk", "notes_stream"],
        ),
        (json!(["select_stream"]), vec!["notes_stream"]),
        (json!(["select"]), vec!["notes"]),
        (json!([]), vec![]),
    ]
    .into_iter()
    .enumerate()
    {
        let schema = [
            "combined_roots_0",
            "combined_roots_1",
            "combined_roots_2",
            "combined_roots_3",
        ][n];
        let server = Server::new(
            schema,
            "",
            document(
                json!({"select": {"columns": "*", "filter": {}}}),
                json!({"select": {"columns": "*", "filter": {}, "allow_aggregations": true,
                                  "subscription_root_fields": listed}}),
            ),
        )
        .await;
        let mut live = server.fields("subscription_root").await;
        live.retain(|name| name.starts_with("notes"));
        live.sort();
        assert_eq!(live, roots, "{listed}");
        // The other root is as it was.
        assert!(server
            .fields("query_root")
            .await
            .contains(&"notes".to_string()));
    }
}

/// On every write that takes a condition. `a_delete_whose_condition_is_null_
/// deletes_nothing` has the shapes of one on `delete`.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn no_write_reads_a_null_as_no_condition() {
    let all = json!({"select": {"columns": "*", "filter": {}}, "insert": {"columns": "*", "check": {}},
                     "update": {"columns": "*", "filter": {}}, "delete": {"filter": {}}});
    let server = Server::new("combined_null", "", document(all.clone(), all)).await;
    let before = server
        .sql(r#"SELECT string_agg(n::text, ';' ORDER BY id) FROM "$S".notes n"#)
        .await;
    for condition in [
        "{author: null}",
        "{_not: null}",
        "{_and: [null]}",
        "{_or: null}",
        "{owner: {_eq: null}}",
        "{author: {id: null}}",
    ] {
        for write in [
            "update_notes(where: $W, _set: {body: \"x\"}) { affected_rows }",
            "update_notes_many(updates: [{where: {id: {_eq: 99}}, _set: {body: \"x\"}}, {where: $W, _set: {body: \"x\"}}]) { affected_rows }",
            "delete_notes(where: $W) { affected_rows }",
            "insert_notes(objects: [{id: 9, owner: 2, slug: \"a\", body: \"x\"}],
                 on_conflict: {constraint: notes_slug_key, update_columns: [body], where: $W}) { affected_rows }",
            "insert_notes_one(object: {id: 9, owner: 2, slug: \"a\", body: \"x\"},
                 on_conflict: {constraint: notes_slug_key, update_columns: [body], where: $W}) { id }",
            "insert_authors(objects: [{id: 9, tenant: 2, name: \"n\", notes: {data: [{id: 9, owner: 2, slug: \"a\", body: \"x\"}],
                 on_conflict: {constraint: notes_slug_key, update_columns: [body], where: $W}}}]) { affected_rows }",
        ] {
            let write = format!("mutation {{ {} }}", write.replace("$W", condition));
            let answer = server.ask(&write).await;
            assert!(refused(&answer), "{write}: {answer}");
        }
    }
    let after = server
        .sql(r#"SELECT string_agg(n::text, ';' ORDER BY id) FROM "$S".notes n"#)
        .await;
    assert_eq!(after, before);
    assert_eq!(
        server
            .sql(r#"SELECT count(*) FROM "$S".authors"#)
            .await
            .as_deref(),
        Some("2")
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_preset_is_written_by_every_write_and_chosen_by_none() {
    let server = Server::new(
        "combined_preset",
        "",
        document(
            json!({"select": {"columns": "*", "filter": {}}, "insert": {"columns": "*", "check": {}}}),
            json!({
                "select": {"columns": "*", "filter": {}},
                "insert": {"columns": "*", "check": {}, "set": {"owner": "X-Hasura-User-Id"}},
                "update": {"columns": "*", "filter": {}, "set": {"secret": "X-Hasura-User-Id"}},
            }),
        ),
    )
    .await;
    for (write, column) in [
        (
            r#"insert_notes_one(object: {id: 10, slug: "x", owner: 3}) { id }"#,
            "owner",
        ),
        (
            r#"insert_authors_one(object: {id: 9, tenant: 1, name: "n", notes: {data: [{id: 10, slug: "x", owner: 3}]}}) { id }"#,
            "owner",
        ),
        (
            r#"update_notes(where: {}, _set: {secret: "s"}) { affected_rows }"#,
            "secret",
        ),
        (
            r#"update_notes_many(updates: [{where: {}, _set: {secret: "s"}}]) { affected_rows }"#,
            "secret",
        ),
        (
            r#"update_notes_by_pk(pk_columns: {id: 1}, _set: {secret: "s"}) { id }"#,
            "secret",
        ),
    ] {
        let answer = server.ask(&format!("mutation {{ {write} }}")).await;
        assert!(
            refused(&answer) && answer.to_string().contains(column),
            "{write}: {answer}"
        );
    }

    let author = r#"mutation { insert_authors_one(object: {id: 9, tenant: 1, name: "n", notes: {data: [{id: 10, slug: "x"}]}}) { notes { owner } } }"#;
    let answer = server.ask(author).await;
    assert_eq!(
        answer["data"]["insert_authors_one"]["notes"],
        json!([{"owner": 2}]),
        "{answer}"
    );
    let many = r#"mutation { update_notes_many(updates: [{where: {id: {_eq: 2}}, _set: {body: "z"}}]) { returning { secret owner } } }"#;
    let answer = server.ask(many).await;
    assert_eq!(
        answer["data"]["update_notes_many"][0]["returning"],
        json!([{"secret": "2", "owner": 3}]),
        "{answer}"
    );
    // Over a row that is there an upsert is an update, and has its presets:
    // the insert's do not take the row over unless the update may write it.
    let upsert = r#"mutation { insert_notes_one(object: {id: 11, slug: "d", body: "z"},
        on_conflict: {constraint: notes_slug_key, update_columns: [body]}) { id owner secret body } }"#;
    let answer = server.ask(upsert).await;
    assert_eq!(
        answer["data"]["insert_notes_one"],
        json!({"id": 4, "owner": 3, "secret": "2", "body": "z"}),
        "{answer}"
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_backend_only_write_is_not_reached_through_another() {
    let server = Server::new(
        "combined_backend",
        "",
        document(
            json!({"select": {"columns": "*", "filter": {}}, "insert": {"columns": "*", "check": {}}}),
            json!({
                "select": {"columns": "*", "filter": {}},
                "insert": {"columns": "*", "check": {}, "backend_only": true},
                "update": {"columns": "*", "filter": {}, "backend_only": true},
                "delete": {"filter": {}, "backend_only": true},
            }),
        ),
    )
    .await;
    let writes = [
        r#"insert_authors_one(object: {id: 9, tenant: 1, name: "n", notes: {data: [{id: 10, slug: "x", owner: 3}]}}) { id }"#,
        r#"insert_notes_one(object: {id: 11, slug: "a", owner: 2, body: "z"}, on_conflict: {constraint: notes_slug_key, update_columns: [body]}) { id }"#,
        r#"update_notes_many(updates: [{where: {id: {_gt: 0}}, _set: {body: "s"}}]) { affected_rows }"#,
        r#"update_notes_by_pk(pk_columns: {id: 1}, _set: {body: "s"}) { id }"#,
        "delete_notes_by_pk(id: 1) { id }",
        "delete_notes(where: {id: {_gt: 0}}) { affected_rows }",
    ];
    // Asking for the permissions is not the secret that gives them.
    let flag = ("x-hasura-use-backend-only-permissions", "true");
    let token = bearer("user");
    for write in writes {
        let query = format!("mutation {{ {write} }}");
        let answer = server
            .post(&query, &[("authorization", &token), flag])
            .await;
        assert!(refused(&answer), "{write}: {answer}");
        let wrong = [
            ("x-hasura-admin-secret", "wrong"),
            ("x-hasura-role", "user"),
            flag,
        ];
        let answer = server.post(&query, &wrong).await;
        assert!(refused(&answer), "{write}: {answer}");
    }
    assert_eq!(
        server
            .sql(r#"SELECT count(*) FROM "$S".notes WHERE body = slug"#)
            .await
            .as_deref(),
        Some("5")
    );
    // Each is one that works with it.
    let backend = [
        ("x-hasura-admin-secret", ADMIN),
        ("x-hasura-role", "user"),
        ("x-hasura-user-id", "2"),
        flag,
    ];
    for write in writes {
        let answer = server
            .post(&format!("mutation {{ {write} }}"), &backend)
            .await;
        assert!(answer["errors"].is_null(), "{write}: {answer}");
    }
}

/// An insert that overwrites on conflict is an update, and a role that may
/// insert does not reach an update that is a backend's alone that way.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_backend_only_update_is_not_reached_by_an_upsert() {
    let server = Server::new(
        "combined_backend_upsert",
        "",
        document(
            json!({"select": {"columns": "*", "filter": {}}}),
            json!({
                "select": {"columns": "*", "filter": {}},
                "insert": {"columns": "*", "check": {}},
                "update": {"columns": "*", "filter": {}, "backend_only": true},
            }),
        ),
    )
    .await;
    let upsert = |columns: &str| {
        format!(
            r#"mutation {{ insert_notes(objects: [{{id: 11, slug: "a", owner: 2, body: "z"}}],
                 on_conflict: {{constraint: notes_slug_key, update_columns: [{columns}]}}) {{ affected_rows }} }}"#
        )
    };
    let answer = server.ask(&upsert("body")).await;
    assert!(refused(&answer), "{answer}");
    // Leaving a row that is there alone is not an update.
    let answer = server.ask(&upsert("")).await;
    assert_eq!(
        answer["data"]["insert_notes"]["affected_rows"], 0,
        "{answer}"
    );
    let backend = [
        ("x-hasura-admin-secret", ADMIN),
        ("x-hasura-role", "user"),
        ("x-hasura-user-id", "2"),
        ("x-hasura-use-backend-only-permissions", "true"),
    ];
    let answer = server.post(&upsert("body"), &backend).await;
    assert_eq!(
        answer["data"]["insert_notes"]["affected_rows"], 1,
        "{answer}"
    );
}

/// The webhook is asked whatever the write is called, and with all of it.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn no_write_goes_round_its_webhook() {
    let asked: Arc<Mutex<Vec<Value>>> = Arc::default();
    let seen = asked.clone();
    let hook = Router::new().fallback(move |body: String| {
        seen.lock()
            .unwrap()
            .push(serde_json::from_str(&body).unwrap());
        async { (StatusCode::BAD_REQUEST, r#"{"message": "not that"}"#) }
    });
    let check =
        json!({"type": "http", "definition": {"url": format!("http://{}/", listen(&hook).await)}});
    let server = Server::new(
        "combined_webhook",
        "",
        document(
            json!({"select": {"columns": "*", "filter": {}}, "insert": {"columns": "*", "check": {}}}),
            json!({
                "select": {"columns": "*", "filter": {}},
                "insert": {"columns": "*", "check": {}, "validate_input": check},
                "update": {"columns": "*", "filter": {}, "validate_input": check},
                "delete": {"filter": {}, "validate_input": check},
            }),
        ),
    )
    .await;
    for write in [
        r#"insert_notes(objects: [{id: 10, slug: "x", owner: 3, body: "MARK"}]) { affected_rows }"#,
        r#"insert_notes_one(object: {id: 11, slug: "a", owner: 2, body: "MARK"}, on_conflict: {constraint: notes_slug_key, update_columns: [body]}) { id }"#,
        r#"insert_authors_one(object: {id: 9, tenant: 1, name: "n", notes: {data: [{id: 10, slug: "x", owner: 3, body: "MARK"}]}}) { id }"#,
        r#"insert_authors(objects: [{id: 8, tenant: 1, name: "n"}, {id: 9, tenant: 1, name: "n", notes: {data: [{id: 10, slug: "x", owner: 3, body: "MARK"}]}}]) { affected_rows }"#,
        r#"update_notes(where: {}, _set: {body: "MARK"}) { affected_rows }"#,
        r#"update_notes_by_pk(pk_columns: {id: 1}, _set: {body: "MARK"}) { id }"#,
        r#"update_notes_many(updates: [{where: {id: {_eq: 1}}, _set: {slug: "ok"}}, {where: {}, _set: {body: "MARK"}}]) { affected_rows }"#,
        r#"delete_notes(where: {body: {_neq: "MARK"}}) { affected_rows }"#,
        "delete_notes_by_pk(id: 1) { id }",
    ] {
        asked.lock().unwrap().clear();
        let answer = server.ask(&format!("mutation {{ {write} }}")).await;
        assert_eq!(
            answer["errors"][0]["message"], "not that",
            "{write}: {answer}"
        );
        let told = json!(*asked.lock().unwrap()).to_string();
        assert!(
            !write.contains("MARK") || told.contains("MARK"),
            "{write}: {told}"
        );
    }
    assert_eq!(
        server
            .sql(r#"SELECT count(*) FROM "$S".notes WHERE body = slug"#)
            .await
            .as_deref(),
        Some("5")
    );
    assert_eq!(
        server
            .sql(r#"SELECT count(*) FROM "$S".authors"#)
            .await
            .as_deref(),
        Some("2")
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_function_of_one_row_answers_what_the_role_may_read() {
    let server = Server::new(
        "combined_function",
        r#"CREATE FUNCTION "$S".pick(n int) RETURNS "$S".notes LANGUAGE sql STABLE AS
               $$ SELECT * FROM "$S".notes WHERE id = n $$;
           CREATE FUNCTION "$S".touch(n int) RETURNS "$S".notes LANGUAGE sql VOLATILE AS
               $$ UPDATE "$S".notes SET body = 'touched' WHERE id = n RETURNING * $$"#,
        document(
            json!({}),
            json!({"select": {"columns": ["id", "slug"], "filter": own()}}),
        ),
    )
    .await;
    let answer = server
        .ask("{ mine: pick(args: {n: 1}) { id slug } theirs: pick(args: {n: 2}) { id } }")
        .await;
    assert_eq!(
        answer["data"],
        json!({"mine": {"id": 1, "slug": "a"}, "theirs": null}),
        "{answer}"
    );
    for query in [
        "{ pick(args: {n: 1}) { secret } }",
        r#"{ pick(args: {n: 1}, where: {secret: {_eq: "hidden"}}) { id } }"#,
        "{ pick_aggregate(args: {n: 2}) { aggregate { count } } }",
        // One that writes is not a role's until the document says so.
        "mutation { touch(args: {n: 1}) { id } }",
        "{ touch(args: {n: 1}) { id } }",
    ] {
        let answer = server.ask(query).await;
        assert!(refused(&answer), "{query}: {answer}");
    }
    assert_eq!(
        server
            .sql(r#"SELECT count(*) FROM "$S".notes WHERE body = 'touched'"#)
            .await
            .as_deref(),
        Some("0")
    );

    let mut socket = server.socket().await;
    socket
        .subscribe(
            "1",
            json!({"query": "subscription { pick(args: {n: 2}) { id } }"}),
        )
        .await;
    let answer = socket.message().await;
    assert_eq!(
        answer["payload"],
        json!({"data": {"pick": null}}),
        "{answer}"
    );
}

/// An array comparison in a permission holds for reads and writes alike.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_permission_may_be_a_condition_on_an_array() {
    let red = json!({"tags": {"_contains": ["red"]}});
    let server = Server::new(
        "combined_array",
        "",
        document(
            json!({}),
            json!({
                "select": {"columns": "*", "filter": red, "allow_aggregations": true},
                "insert": {"columns": "*", "check": red},
                "update": {"columns": ["body", "tags"], "filter": red, "check": red},
                "delete": {"filter": {"_not": red}},
            }),
        ),
    )
    .await;
    let answer = server
        .ask("{ notes(order_by: {id: asc}) { id } notes_aggregate { aggregate { count } } }")
        .await;
    assert_eq!(
        answer["data"],
        json!({"notes": [{"id": 1}, {"id": 3}], "notes_aggregate": {"aggregate": {"count": 2}}}),
        "{answer}"
    );
    let answer = server
        .ask(r#"mutation { update_notes(where: {}, _set: {body: "z"}) { affected_rows } }"#)
        .await;
    assert_eq!(
        answer["data"]["update_notes"]["affected_rows"], 2,
        "{answer}"
    );
    for write in [
        r#"update_notes(where: {id: {_eq: 1}}, _set: {tags: ["blue"]}) { affected_rows }"#,
        r#"insert_notes_one(object: {id: 10, slug: "x", owner: 2, tags: ["blue"]}) { id }"#,
        r#"insert_notes_one(object: {id: 10, slug: "x", owner: 2}) { id }"#,
    ] {
        let answer = server.ask(&format!("mutation {{ {write} }}")).await;
        assert_eq!(
            answer["errors"][0]["extensions"]["code"], "permission-error",
            "{write}: {answer}"
        );
    }
    // Note 5 has no tags at all, and `NOT NULL` is not true.
    let answer = server
        .ask("mutation { delete_notes(where: {}) { affected_rows } }")
        .await;
    assert_eq!(
        answer["data"]["delete_notes"]["affected_rows"], 2,
        "{answer}"
    );
}

/// A `numeric` keeps its digits in, out and between, by GraphQL and by REST.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_numeric_keeps_its_digits_on_every_road() {
    const N: &str = "12345678901234567890.123456789";
    let all = json!({"select": {"columns": "*", "filter": {}, "allow_aggregations": true},
                     "insert": {"columns": "*", "check": {}}, "update": {"columns": "*", "filter": {}}});
    let server = Server::new("combined_numeric", "", document(all.clone(), all)).await;
    let stored = || server.sql(r#"SELECT amount FROM "$S".notes WHERE id = 1"#);
    let token = bearer("user");

    for write in [
        format!("update_notes_by_pk(pk_columns: {{id: 1}}, _set: {{amount: {N}}}) {{ amount }}"),
        format!("update_notes_many(updates: [{{where: {{id: {{_eq: 1}}}}, _set: {{amount: {N}}}}}]) {{ returning {{ amount }} }}"),
        format!(r#"insert_notes_one(object: {{id: 1, slug: "a", owner: 2, amount: {N}}}, on_conflict: {{constraint: notes_slug_key, update_columns: [amount]}}) {{ amount }}"#),
    ] {
        server.pool_run(r#"UPDATE "$S".notes SET amount = 0 WHERE id = 1"#).await;
        let answer = server.raw(&format!("mutation {{ {write} }}")).await;
        assert!(answer.contains(N), "{write}: {answer}");
        assert_eq!(stored().await.as_deref(), Some(N), "{write}");
    }
    let answer = server.raw("mutation { update_notes_by_pk(pk_columns: {id: 1}, _inc: {amount: 0.000000001}) { amount } }").await;
    assert!(
        answer.contains("12345678901234567890.123456790"),
        "{answer}"
    );
    server
        .pool_run(&format!(
            r#"UPDATE "$S".notes SET amount = {N} WHERE id = 1"#
        ))
        .await;

    for query in [
        format!("{{ notes(where: {{amount: {{_eq: {N}}}}}) {{ amount }} }}"),
        format!("{{ notes(where: {{amount: {{_in: [{N}]}}}}) {{ amount }} }}"),
        "{ notes_aggregate { aggregate { max { amount } } } }".to_string(),
        "{ notes_aggregate(where: {id: {_eq: 1}}) { aggregate { sum { amount } } } }".to_string(),
        "{ authors_by_pk(id: 1) { notes { amount } } }".to_string(),
    ] {
        let answer = server.raw(&query).await;
        assert!(answer.contains(N), "{query}: {answer}");
    }

    let rest = |method: &str, path: &str, accept: &str, body: String| {
        Request::builder()
            .method(method)
            .uri(format!("/api/notes?{path}"))
            .header("authorization", &token)
            .header("content-type", "application/json")
            .header("prefer", "return=representation")
            .header("accept", accept)
            .body(Body::from(body))
            .unwrap()
    };
    server
        .pool_run(r#"UPDATE "$S".notes SET amount = 0 WHERE id = 1"#)
        .await;
    let (status, body) = send(
        &server.app,
        rest(
            "PATCH",
            "id=eq.1",
            "application/json",
            format!("{{\"amount\": {N}}}"),
        ),
    )
    .await;
    assert!(status.is_success() && body.contains(N), "{status} {body}");
    assert_eq!(stored().await.as_deref(), Some(N));
    for accept in ["application/json", "text/csv"] {
        let path = format!("select=amount&amount=eq.{N}");
        let (status, body) = send(&server.app, rest("GET", &path, accept, String::new())).await;
        assert!(
            status.is_success() && body.contains(N),
            "{accept}: {status} {body}"
        );
    }
}

impl Server {
    async fn pool_run(&self, sql: &str) {
        let sql = sql.replace("$S", self.schema);
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&self.pool)
            .await
            .unwrap();
    }

    /// The answer as it was sent: parsing one would round its numbers.
    async fn raw(&self, query: &str) -> String {
        let request = Request::post("/v1/graphql")
            .header("content-type", "application/json")
            .header("authorization", bearer("user"))
            .body(Body::from(json!({ "query": query }).to_string()))
            .unwrap();
        send(&self.app, request).await.1
    }
}

/// A condition on a `numeric` picks the rows it names and no neighbour of
/// theirs. Compared as a double, `20000000000000000001` is each of the five
/// amounts below, and a write meant for one row is made to them all.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_condition_on_a_numeric_is_exact() {
    let all = json!({"select": {"columns": "*", "filter": {}, "allow_aggregations": true},
                     "update": {"columns": "*", "filter": {}}, "delete": {"filter": {}}});
    for (schema, base) in [
        ("combined_exact_int", "2000000000000000000"),
        ("combined_exact_frac", "1.0000000000000000000"),
    ] {
        let server = Server::new(
            schema,
            &format!(
                r#"UPDATE "$S".notes SET amount = ('{base}' || id)::numeric;
                   CREATE TABLE "$S".sums (amount numeric PRIMARY KEY, id int NOT NULL);
                   INSERT INTO "$S".sums SELECT amount, id FROM "$S".notes;
                   CREATE FUNCTION "$S".worth(n numeric) RETURNS SETOF "$S".notes LANGUAGE sql STABLE AS
                       $$ SELECT * FROM "$S".notes WHERE amount = n $$"#
            ),
            json!({"tables": {
                "$S.notes": {"name": "notes", "permissions": {
                    "user": all,
                    // Its own rows are those of a filter with the same number.
                    "one": {"select": {"columns": "*", "filter": {"amount": {"_eq":
                        serde_json::from_str::<Value>(&format!("{base}2")).unwrap()}}}},
                }},
                "$S.sums": {"name": "sums", "permissions": {"user": all}},
            }}),
        )
        .await;
        let two = format!("{base}2");
        let mut wrong = Vec::new();
        for (query, expected) in [
            ("{ notes(where: {amount: {_eq: $N}}) { id } }", json!({"notes": [{"id": 2}]})),
            ("{ notes(where: {amount: {_in: [$N]}}) { id } }", json!({"notes": [{"id": 2}]})),
            ("{ notes(where: {amount: {_lt: $N}}) { id } }", json!({"notes": [{"id": 1}]})),
            ("{ notes(where: {amount: {_lte: $N}}, order_by: {id: asc}) { id } }", json!({"notes": [{"id": 1}, {"id": 2}]})),
            ("{ notes(where: {_not: {amount: {_neq: $N}}}) { id } }", json!({"notes": [{"id": 2}]})),
            ("{ notes(where: {amount: {_eq: \"$N\"}}) { id } }", json!({"notes": [{"id": 2}]})),
            ("{ sums_by_pk(amount: $N) { id } }", json!({"sums_by_pk": {"id": 2}})),
            ("{ worth(args: {n: $N}) { id } }", json!({"worth": [{"id": 2}]})),
            ("{ notes_aggregate(where: {amount: {_eq: $N}}) { aggregate { count } } }", json!({"notes_aggregate": {"aggregate": {"count": 1}}})),
            ("mutation { update_notes(where: {amount: {_eq: $N}}, _set: {body: \"x\"}) { affected_rows } }", json!({"update_notes": {"affected_rows": 1}})),
            ("mutation { update_sums_by_pk(pk_columns: {amount: $N}, _set: {id: 7}) { id } }", json!({"update_sums_by_pk": {"id": 7}})),
            ("mutation { delete_sums_by_pk(amount: $N) { id } }", json!({"delete_sums_by_pk": {"id": 7}})),
            ("mutation { delete_notes(where: {amount: {_eq: $N}}) { affected_rows } }", json!({"delete_notes": {"affected_rows": 1}})),
        ] {
            // In a transaction's worth of its own: each finds the rows whole.
            if query.contains("notes") {
                server
                    .pool_run(&format!(
                        r#"DELETE FROM "$S".notes; INSERT INTO "$S".notes (id, owner, slug, amount)
                           SELECT i, 2, i::text, ('{base}' || i)::numeric FROM generate_series(1, 5) i"#
                    ))
                    .await;
            }
            let answer = server.ask(&query.replace("$N", &two)).await;
            if answer["data"] != expected {
                wrong.push(format!("{query}\n    {answer}"));
            }
        }
        server
            .pool_run(&format!(
                r#"DELETE FROM "$S".notes; INSERT INTO "$S".notes (id, owner, slug, amount)
                   SELECT i, 2, i::text, ('{base}' || i)::numeric FROM generate_series(1, 5) i"#
            ))
            .await;
        let answer = server
            .post("{ notes { id } }", &[("authorization", &bearer("one"))])
            .await;
        if answer["data"] != json!({"notes": [{"id": 2}]}) {
            wrong.push(format!("a permission's filter\n    {answer}"));
        }
        assert!(wrong.is_empty(), "{base}2:\n{}", wrong.join("\n"));
    }
}

/// What is not a `numeric` column is compared with a fraction as it was, and
/// one statement serves a whole number and then a fraction.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_fraction_is_compared_with_every_kind_of_number() {
    let server = Server::new(
        "combined_fractions",
        r#"CREATE TABLE "$S".kinds (id int PRIMARY KEY, big bigint, single real, dbl float8, num numeric);
           INSERT INTO "$S".kinds VALUES (1, 1, 0.5, 0.1, 0), (2, 2, 1.5, 0.30000000000000004, 1.50),
               (3, 3, 2.5, 1e300, 1e300)"#,
        json!({"tables": {"$S.kinds": {"name": "kinds", "permissions": {"user": {
            "select": {"columns": "*", "filter": {}}, "update": {"columns": "*", "filter": {}}}}}}}),
    )
    .await;
    let nines = "9".repeat(1200);
    let mut wrong = Vec::new();
    for (filter, expected) in [
        ("num: {_eq: 1}", vec![]),
        ("num: {_eq: 1.5}", vec![2]),
        ("num: {_eq: 0.0}", vec![1]),
        ("num: {_eq: 1e300}", vec![3]),
        ("num: {_in: [0.0, 1.5]}", vec![1, 2]),
        ("num: {_gt: -1e5000}", vec![1, 2, 3]),
        ("num: {_lt: $NINES}", vec![1, 2, 3]),
        ("num: {_in: [$NINES, 1.5]}", vec![2]),
        ("dbl: {_eq: 0.1}", vec![1]),
        ("dbl: {_eq: 0.30000000000000004}", vec![2]),
        ("dbl: {_eq: 0.3}", vec![]),
        ("dbl: {_gte: 1e300}", vec![3]),
        ("dbl: {_gt: 0.0}", vec![1, 2, 3]),
        ("single: {_eq: 1.5}", vec![2]),
        ("single: {_lt: 2.4}", vec![1, 2]),
    ] {
        let query = format!(
            "{{ kinds(where: {{{}}}, order_by: {{id: asc}}) {{ id }} }}",
            filter.replace("$NINES", &nines)
        );
        let answer = server.ask(&query).await;
        let found: Vec<i64> = answer["data"]["kinds"]
            .as_array()
            .map(|rows| rows.iter().filter_map(|row| row["id"].as_i64()).collect())
            .unwrap_or_else(|| vec![-1]);
        if found != expected {
            wrong.push(format!("{filter}: {expected:?}, not {found:?} {answer}"));
        }
    }
    let answer = server
        .ask("mutation { update_kinds(where: {id: {_eq: 1}}, _set: {dbl: 0.7, single: 0.25}, _inc: {num: 0.1}) { returning { dbl single num } } }")
        .await;
    if answer["data"]["update_kinds"]["returning"]
        != json!([{"dbl": 0.7, "single": 0.25, "num": 0.1}])
    {
        wrong.push(answer.to_string());
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A permission taken away while a stream is open ends it, and what is listed
/// is what the document lists now.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_changed_document_ends_streams_and_changes_the_allowlist() {
    const SCHEMA: &str = "combined_reload";
    const STREAM: &str = "subscription Mine { notes_stream(batch_size: 9, cursor: {initial_value: {id: 0}}) { id } }";
    let path = std::env::temp_dir().join(format!("{SCHEMA}-{}.json", std::process::id()));
    let write = |filter: Value, listed: &[&str]| {
        let mut document = document(
            json!({}),
            json!({"select": {"columns": "*", "filter": filter}}),
        );
        document["allowlist"] = listed
            .iter()
            .map(|query| json!({ "query": query }))
            .collect();
        std::fs::write(&path, document.to_string().replace("$S", SCHEMA)).unwrap();
    };
    write(json!({}), &[STREAM]);
    let server = Server::set(
        SCHEMA,
        "",
        path.to_str().unwrap(),
        &[("PGRST_GRAPHQL_ENABLE_ALLOWLIST", "true")],
    )
    .await;
    // A reload reads the environment again.
    let _held = BUILDING.lock().await;
    std::env::set_var("PGRST_GRAPHQL_METADATA", &path);
    let rows = "{ notes(order_by: {id: asc}) { id } }";
    assert_eq!(
        server.ask(rows).await["errors"][0]["message"],
        "query is not allowed"
    );

    let mut socket = server.socket().await;
    socket.subscribe("open", json!({ "query": STREAM })).await;
    let first = socket.message().await;
    let sent = first["payload"]["data"]["notes_stream"]
        .as_array()
        .map(Vec::len);
    assert_eq!(sent, Some(5), "{first}");

    write(own(), &[rows]);
    let mut answer = Value::Null;
    for _ in 0..50 {
        // On each turn, since one sent before the server listens is not heard.
        server
            .pool_run(&format!("NOTIFY {SCHEMA}, 'reload schema'"))
            .await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        answer = server.ask(rows).await;
        if !answer["data"].is_null() {
            break;
        }
    }
    assert_eq!(
        answer["data"]["notes"],
        json!([{"id": 1}, {"id": 3}, {"id": 5}]),
        "{answer}"
    );
    let last = socket.message().await;
    assert_eq!(last["id"], "open", "{last}");
    assert!(last.to_string().contains("access-denied"), "{last}");
    let end = socket.message().await;
    assert_eq!(end, json!({"type": "complete", "id": "open"}));

    // Asked again on the same connection, it is no longer on the list.
    socket.subscribe("again", json!({ "query": STREAM })).await;
    let answer = socket.message().await;
    assert!(
        answer.to_string().contains("query is not allowed"),
        "{answer}"
    );
    std::env::remove_var("PGRST_GRAPHQL_METADATA");
    std::fs::remove_file(&path).unwrap();
}
