//! `validate_input` where the check cannot be made, or the write comes over a
//! WebSocket. What the webhook is told, and how its answers are read, is
//! tested in `hasura_metadata.rs`.
//!
//! `DATABASE_URL` must name a superuser on a database this may create tables
//! in:
//!
//! ```text
//! cargo test --package postrust-server --features graphql --test input_checks -- --ignored
//! ```

#![cfg(feature = "graphql")]

mod socket;

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, Request, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Router;
use futures::StreamExt;
use postrust_core::AppConfig;
use postrust_server::{build, Host};
use serde_json::{json, Map, Value};
use socket::{listen, Socket};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tower::ServiceExt;

const ADMIN: &str = "s3cret";

/// Every status a redirect is made with. `307` and `308` are the ones that
/// would send the rows on, and the others would turn the call into a `GET`.
const REDIRECTS: [u16; 5] = [301, 302, 303, 307, 308];

/// The document reaches `build` through the environment, which the tests of
/// this process share.
///
/// Tables are made and dropped under it too: a table dropped while another
/// test's application reads the catalog leaves that application with no
/// GraphQL schema.
static ENVIRONMENT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// What the webhook was sent: the path, the headers, the body.
type Asked = Arc<Mutex<Vec<(String, HeaderMap, Value)>>>;

/// A webhook whose answer is named by the path it is asked at.
async fn webhook() -> (String, Asked) {
    let asked = Asked::default();
    let seen = asked.clone();
    let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap, body: String| {
        let seen = seen.clone();
        async move {
            let path = uri.path().trim_start_matches('/').to_string();
            let said = serde_json::from_str(&body).unwrap_or(Value::Null);
            seen.lock().unwrap().push((path.clone(), headers, said));
            answer(&path).await
        }
    });
    let address = listen(&app).await;
    (format!("http://{address}"), asked)
}

async fn answer(path: &str) -> Response {
    match path {
        "no" => (StatusCode::BAD_REQUEST, r#"{"message": "not that"}"#).into_response(),
        // A yes, long after the second it is given.
        "slow" => {
            tokio::time::sleep(Duration::from_secs(4)).await;
            StatusCode::OK.into_response()
        }
        // A refusal that begins and never ends.
        "stalled" => {
            let begun = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(
                br#"{"message": "#,
            ))]);
            let body = Body::from_stream(begun.chain(futures::stream::pending()));
            (StatusCode::BAD_REQUEST, body).into_response()
        }
        // `yes` is where a redirect leads, and it says yes.
        _ => match path.strip_prefix("moved-") {
            Some(status) => (
                StatusCode::from_bytes(status.as_bytes()).unwrap(),
                [(header::LOCATION, "/yes")],
            )
                .into_response(),
            None => StatusCode::OK.into_response(),
        },
    }
}

struct Checked {
    app: Router,
    pool: sqlx::PgPool,
    asked: Asked,
    table: &'static str,
}

impl Checked {
    /// An application with `table`, holding row 1, and `{table}_too`, empty.
    ///
    /// Each role's writes to `table` are put to the webhook's path of the
    /// role's name, except that `late` is accepted there and kept waiting at
    /// `{table}_too`.
    async fn new(table: &'static str) -> Self {
        Self::start(table, false).await
    }

    /// The same, where the webhook may be refused for being on this machine.
    async fn start(table: &'static str, deny_private: bool) -> Self {
        let mut config = AppConfig::default();
        config.outbound_deny_private = deny_private;
        config.db_uri = std::env::var("DATABASE_URL").expect("DATABASE_URL");
        config.db_schemas = vec!["public".to_string()];
        config.db_anon_role = Some("postgres".to_string());
        config.db_pool_size = 4;
        config.hasura_admin_secret = Some(ADMIN.to_string());

        let _held = ENVIRONMENT.lock().await;
        let pool = sqlx::PgPool::connect(&config.db_uri).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP TABLE IF EXISTS public.{table}, public.{table}_too;
             CREATE TABLE public.{table} (id int PRIMARY KEY, note text);
             CREATE TABLE public.{table}_too (id int PRIMARY KEY, note text);
             INSERT INTO public.{table} VALUES (1, 'as it was');"
        )))
        .execute(&pool)
        .await
        .unwrap();

        let (address, asked) = webhook().await;
        // By name, since an address would be refused at once.
        let address = address.replace("127.0.0.1", "localhost");
        let checked = |path: &str| {
            let check = json!({"type": "http", "definition": {
                "url": format!("{address}/{path}"),
                "forward_client_headers": true,
                "timeout": 1,
            }});
            json!({
                "select": {"columns": "*", "filter": {}},
                "insert": {"columns": "*", "check": {}, "validate_input": check},
                "update": {"columns": "*", "filter": {}, "validate_input": check},
                "delete": {"filter": {}, "validate_input": check},
            })
        };
        let mut roles = Map::new();
        for role in ["yes", "no", "slow", "stalled"] {
            roles.insert(role.to_string(), checked(role));
        }
        for status in REDIRECTS {
            let role = format!("moved-{status}");
            roles.insert(role.clone(), checked(&role));
        }
        roles.insert("late".to_string(), checked("yes"));
        let document = json!({"tables": {
            format!("public.{table}"): {"permissions": roles},
            format!("public.{table}_too"): {"permissions": {"late": checked("slow")}},
        }});

        std::env::set_var("PGRST_GRAPHQL_METADATA", document.to_string());
        let app = build(config, Host::SERVER).await.expect("build").router;
        std::env::remove_var("PGRST_GRAPHQL_METADATA");
        Checked {
            app,
            pool,
            asked,
            table,
        }
    }

    async fn over_http(&self, role: &str, query: &str) -> Value {
        let request = Request::post("/v1/graphql")
            .header("content-type", "application/json")
            .header("x-hasura-admin-secret", ADMIN)
            .header("x-hasura-role", role)
            .body(Body::from(json!({"query": query}).to_string()))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    /// An insert, an update and a delete, each of which would show.
    fn writes(&self) -> [String; 3] {
        let table = self.table;
        [
            format!("mutation {{ insert_{table}_one(object: {{id: 2}}) {{ id }} }}"),
            format!(
                "mutation {{ update_{table}(where: {{}}, _set: {{note: \"changed\"}}) \
                 {{ affected_rows }} }}"
            ),
            format!("mutation {{ delete_{table}(where: {{}}) {{ affected_rows }} }}"),
        ]
    }

    /// The paths asked at since the last look.
    fn paths(&self) -> Vec<String> {
        let asked = std::mem::take(&mut *self.asked.lock().unwrap());
        asked.into_iter().map(|(path, _, _)| path).collect()
    }

    async fn assert_nothing_written(&self, after: &str) {
        let rows: Vec<(i32, Option<String>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT id, note FROM public.{0} UNION ALL SELECT id, note FROM public.{0}_too",
            self.table
        )))
        .fetch_all(&self.pool)
        .await
        .unwrap();
        assert_eq!(rows, [(1, Some("as it was".to_string()))], "after {after}");
    }

    async fn drop(self) {
        let _held = ENVIRONMENT.lock().await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP TABLE public.{0}, public.{0}_too",
            self.table
        )))
        .execute(&self.pool)
        .await
        .unwrap();
    }
}

/// The write was refused because the check could not be made, and the client
/// is told that and not why.
fn assert_unchecked(answer: &Value, what: &str) {
    assert!(answer["data"].is_null(), "{what}: {answer}");
    let errors = answer["errors"].as_array().expect("errors");
    assert_eq!(errors.len(), 1, "{what}: {answer}");
    assert_eq!(
        errors[0]["message"], "internal error when validating input data",
        "{what}: {answer}"
    );
    assert_eq!(
        errors[0]["extensions"]["code"], "unexpected",
        "{what}: {answer}"
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_webhook_that_times_out_refuses_the_write() {
    let api = Checked::new("input_checks_slow").await;
    for write in api.writes() {
        // `slow` says yes in the end, so a server that waited past the second
        // the check is given would have made the write.
        assert_unchecked(&api.over_http("slow", &write).await, &write);
        assert_eq!(api.paths(), ["slow"], "{write}");
        api.assert_nothing_written(&write).await;
    }

    // The answer began in time and did not end in it.
    let [insert, ..] = api.writes();
    assert_unchecked(&api.over_http("stalled", &insert).await, "stalled");
    assert_eq!(api.paths(), ["stalled"]);

    // Nor does the yes, once it comes, make the write after all.
    tokio::time::sleep(Duration::from_secs(4)).await;
    api.assert_nothing_written("the late answers").await;
    api.drop().await;
}

/// The first field is checked, accepted and written before the second is
/// asked about, so its row has to be taken back.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_webhook_that_times_out_takes_back_an_earlier_fields_write() {
    let api = Checked::new("input_checks_late").await;
    let table = api.table;
    let both = format!(
        "mutation {{ first: insert_{table}_one(object: {{id: 2}}) {{ id }} \
         second: insert_{table}_too_one(object: {{id: 3}}) {{ id }} }}"
    );
    assert_unchecked(&api.over_http("late", &both).await, &both);
    assert_eq!(api.paths(), ["yes", "slow"]);
    api.assert_nothing_written(&both).await;
    api.drop().await;
}

/// A redirect is not followed: that would send the rows, and the caller's
/// headers, to an address nobody configured. And it is not a yes.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_webhook_that_redirects_refuses_the_write_and_is_not_followed() {
    let api = Checked::new("input_checks_moved").await;
    for status in REDIRECTS {
        let role = format!("moved-{status}");
        for write in api.writes() {
            let what = format!("{status}: {write}");
            assert_unchecked(&api.over_http(&role, &write).await, &what);
            // Where it pointed was never asked.
            assert_eq!(api.paths(), [role.as_str()], "{what}");
            api.assert_nothing_written(&what).await;
        }
    }
    api.drop().await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_mutation_over_a_websocket_is_checked() {
    let api = Checked::new("input_checks_socket").await;
    let address = listen(&api.app).await;
    let connect = |role: &str| {
        Socket::ready(
            address,
            json!({"x-hasura-admin-secret": ADMIN, "x-hasura-role": role,
                   "x-hasura-user-id": "7", "x-request-source": "the-socket"}),
        )
    };

    // Refused with the webhook's words, for each kind of write, on a
    // connection that stays open for the next.
    let mut no = connect("no").await;
    for write in api.writes() {
        let answer = no.run("1", json!({"query": write})).await;
        assert!(answer["data"].is_null(), "{write}: {answer}");
        assert_eq!(answer["errors"][0]["message"], "not that", "{answer}");
        assert_eq!(
            answer["errors"][0]["extensions"]["code"], "validation-failed",
            "{answer}"
        );
        assert_eq!(api.paths(), ["no"], "{write}");
        api.assert_nothing_written(&write).await;
    }

    // A check that could not be made is no more a yes here than over HTTP.
    let [insert, ..] = api.writes();
    for role in ["slow", "stalled", "moved-307"] {
        let mut socket = connect(role).await;
        let answer = socket.run("1", json!({"query": insert})).await;
        assert_unchecked(&answer, role);
        assert_eq!(api.paths(), [role]);
        api.assert_nothing_written(role).await;
    }

    // Accepted, and told who is asking: the connection's role, session and
    // headers, without the secret.
    let mut yes = connect("yes").await;
    let answer = yes.run("1", json!({"query": insert})).await;
    assert_eq!(
        answer,
        json!({"data": {format!("insert_{}_one", api.table): {"id": 2}}})
    );
    {
        let asked = api.asked.lock().unwrap();
        let [(path, headers, body)] = &asked[..] else {
            panic!("{asked:?}");
        };
        assert_eq!(path, "yes");
        assert_eq!(body["role"], "yes");
        assert_eq!(body["session_variables"]["x-hasura-user-id"], "7");
        assert_eq!(body["data"]["input"], json!([{"id": 2}]));
        assert_eq!(headers["x-request-source"], "the-socket");
        assert!(!headers.contains_key("x-hasura-admin-secret"));
        assert!(!headers
            .keys()
            .any(|name| name.as_str().starts_with("sec-websocket-")));
    }
    let written: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM public.{} WHERE id = 2",
        api.table
    )))
    .fetch_one(&api.pool)
    .await
    .unwrap();
    assert_eq!(written, 1);
    api.drop().await;
}

/// A name that leads to this machine is refused when the check is made, which
/// stops the write, and the client is told nothing about where it led.
#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_check_that_may_not_be_asked_stops_the_write() {
    let checked = Checked::start("input_checks_private", true).await;
    for write in checked.writes() {
        let answer = checked.over_http("yes", &write).await;
        let said = answer["errors"][0].to_string();
        assert!(answer["data"].is_null(), "{answer}");
        for hidden in ["127.0.0.1", "localhost", "public one"] {
            assert!(!said.contains(hidden), "{said}");
        }
        checked.assert_nothing_written(&write).await;
    }
    assert_eq!(checked.paths(), [""; 0]);
}
