//! `PGRST_JWT_ROLE_MAP`: two projects on one PostgreSQL server, whose tokens
//! name the same roles.
//!
//! Roles belong to the whole server, so each project has its own, and a login
//! that can become only those. Each has a database of its own too, made here
//! and made again on the next run.
//!
//! `DATABASE_URL` must name a superuser:
//!
//! ```text
//! cargo test --package postrust-server --features graphql --test role_map -- --ignored
//! ```

#![cfg(feature = "graphql")]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use jsonwebtoken::{encode, EncodingKey, Header};
use postrust_core::AppConfig;
use postrust_server::{Builder, Host};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use sqlx::{AssertSqlSafe, PgPool};
use tower::ServiceExt;

/// Shared by both projects, so that a token for one verifies at the other and
/// only its role can keep it out.
const SECRET: &str = "a-secret-of-at-least-thirty-two-bytes!";

fn database_url() -> String {
    std::env::var("DATABASE_URL").expect("DATABASE_URL")
}

/// `DATABASE_URL` with another user and database.
fn url_as(user: &str, database: &str) -> String {
    let url = database_url();
    let (_, address) = url.rsplit_once('@').expect("a user in DATABASE_URL");
    let host = address.split('/').next().unwrap();
    format!("postgres://{user}:{user}@{host}/{database}")
}

async fn run(pool: &PgPool, sql: String) {
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

/// A database called `name`, and the roles `{name}_anon` and `{name}_user`,
/// which `{name}_login` can become and nobody else can.
async fn project(name: &str) {
    let admin = PgPool::connect(&database_url()).await.unwrap();
    run(
        &admin,
        format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
    )
    .await;
    run(&admin, format!("CREATE DATABASE {name}")).await;
    run(
        &admin,
        format!(
            "DROP ROLE IF EXISTS {name}_login, {name}_anon, {name}_user;
             CREATE ROLE {name}_anon;
             CREATE ROLE {name}_user;
             CREATE ROLE {name}_login LOGIN NOINHERIT PASSWORD '{name}_login';
             GRANT {name}_anon, {name}_user TO {name}_login;
             REVOKE CONNECT ON DATABASE {name} FROM PUBLIC;
             GRANT CONNECT ON DATABASE {name} TO {name}_login;"
        ),
    )
    .await;

    let mut url = database_url();
    let end = url.find('?').unwrap_or(url.len());
    let start = url[..end].rfind('/').unwrap() + 1;
    url.replace_range(start..end, name);
    let inside = PgPool::connect(&url).await.unwrap();
    run(
        &inside,
        format!(
            "CREATE VIEW whoami AS
               SELECT current_user::text AS runs_as,
                      current_setting('request.jwt.claims', true)::json->>'role' AS claim;
             GRANT SELECT ON whoami TO {name}_anon, {name}_user;"
        ),
    )
    .await;
}

async fn serve(name: &str, map: Option<Value>) -> Router {
    let mut vars = vec![
        ("PGRST_DB_URI", url_as(&format!("{name}_login"), name)),
        ("PGRST_DB_SCHEMAS", "public".to_string()),
        ("PGRST_DB_POOL_SIZE", "2".to_string()),
        ("PGRST_DB_ANON_ROLE", format!("{name}_anon")),
        ("PGRST_JWT_SECRET", SECRET.to_string()),
        // So that a refusal says whether it was PostgreSQL's.
        ("PGRST_DB_ERRORS_VERBATIM", "42501".to_string()),
    ];
    if let Some(map) = map {
        vars.push(("PGRST_JWT_ROLE_MAP", map.to_string()));
    }
    let config = AppConfig::try_from_vars(vars).unwrap();
    Builder::new(config, Host::SERVER)
        .build()
        .await
        .unwrap_or_else(|e| panic!("the application builds: {e}"))
        .router
}

/// `{name}` with the map a hosted project would be given.
async fn mapped(name: &str) -> Router {
    let map = json!({"authenticated": format!("{name}_user"), "anon": format!("{name}_anon")});
    serve(name, Some(map)).await
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

fn asking(
    request: axum::http::request::Builder,
    role: Option<&str>,
) -> axum::http::request::Builder {
    let Some(role) = role else { return request };
    let claims = json!({"role": role, "exp": 4_000_000_000_u64});
    let key = EncodingKey::from_secret(SECRET.as_bytes());
    let token = encode(&Header::default(), &claims, &key).unwrap();
    request.header("authorization", format!("Bearer {token}"))
}

/// REST's answer to a token naming `role`, or to no token.
async fn rest(app: &Router, role: Option<&str>) -> (StatusCode, Value) {
    let request = asking(Request::get("/api/whoami"), role);
    send(app, request.body(Body::empty()).unwrap()).await
}

async fn graphql(app: &Router, role: Option<&str>) -> Value {
    let request = asking(
        Request::post("/v1/graphql").header("content-type", "application/json"),
        role,
    );
    let query = json!({"query": "{ whoami { runs_as claim } }"}).to_string();
    send(app, request.body(Body::from(query)).unwrap()).await.1
}

#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn one_name_is_each_projects_own_role() {
    for name in ["role_map_one_a", "role_map_one_b"] {
        project(name).await;
        let app = mapped(name).await;
        for (role, runs_as) in [
            (Some("authenticated"), format!("{name}_user")),
            (Some("anon"), format!("{name}_anon")),
            (None, format!("{name}_anon")),
        ] {
            let expected = json!([{"runs_as": runs_as, "claim": runs_as}]);
            let answer = rest(&app, role).await;
            assert_eq!(answer, (StatusCode::OK, expected.clone()), "{role:?}");
            let body = graphql(&app, role).await;
            assert_eq!(body["data"]["whoami"], expected, "{role:?}: {body}");
        }
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn a_role_outside_the_map_is_refused() {
    let name = "role_map_outside";
    project(name).await;
    let app = mapped(name).await;
    // Names of database roles are not in the map, the project's own included.
    for role in ["editor", "role_map_outside_user", "role_map_outside_login"] {
        // Twice: the second would be answered from the token cache.
        for _ in 0..2 {
            let (status, body) = rest(&app, Some(role)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{role}: {body}");
            assert_eq!(body["code"], "PGRST303", "{role}: {body}");
            assert_eq!(body["message"], "JWT role is not accepted", "{body}");

            let body = graphql(&app, Some(role)).await;
            assert_eq!(
                body["errors"][0]["extensions"]["code"], "invalid-jwt",
                "{role}: {body}"
            );
            assert!(body.get("data").is_none_or(Value::is_null), "{body}");
        }
    }
}

/// What keeps projects apart is PostgreSQL: a login that is not a member of a
/// role cannot become it, with no map, or with a map that is wrong.
#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn postgres_refuses_another_projects_role_whatever_the_map_says() {
    let (ours, theirs) = ("role_map_apart_a", "role_map_apart_b");
    project(ours).await;
    project(theirs).await;
    let their_role = format!("{theirs}_user");

    let unmapped = serve(ours, None).await;
    let own = rest(&unmapped, Some(&format!("{ours}_user"))).await;
    assert_eq!(own.0, StatusCode::OK, "{own:?}");

    let wrong = serve(ours, Some(json!({"authenticated": their_role}))).await;
    for (app, role) in [(&unmapped, their_role.as_str()), (&wrong, "authenticated")] {
        let (status, body) = rest(app, Some(role)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "42501", "{body}");
        assert_eq!(
            body["message"],
            format!("permission denied to set role \"{their_role}\""),
            "{body}"
        );
        let body = graphql(app, Some(role)).await;
        assert!(body.get("data").is_none_or(Value::is_null), "{body}");
        assert!(body["errors"][0].is_object(), "{body}");
    }

    // And their login cannot be used to reach this database at all.
    let refused = PgPool::connect(&url_as(&format!("{theirs}_login"), ours)).await;
    assert!(refused.is_err());
}
