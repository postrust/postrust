//! Live reload, end to end: a proxy serving, a row changed in PostgreSQL, and
//! the next request answered differently.
//!
//! Requires DATABASE_URL, for a role that may create databases:
//!
//!     cargo test -p postrust-proxy --test reload -- --ignored
//!
//! Each test has a database to itself. A proxy loads the whole of its database,
//! so in a shared one each test's broken row would be every other test's too.

mod common;

use std::future::Future;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use common::{echoes, plain_backend, proxy, read_head, read_response, Proxy, WEBSOCKET};
use postrust_proxy::config::ProxyConfig;
use postrust_proxy::DatabaseReloader;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, Connection, Executor, PgConnection, PgPool};
use uuid::Uuid;

const MIGRATIONS: [&str; 5] = [
    include_str!("../migrations/20240115000001_saas_domains.sql"),
    include_str!("../migrations/20260901000001_proxy_config.sql"),
    include_str!("../migrations/20260901000002_proxy_acme.sql"),
    include_str!("../migrations/20261030000001_proxy_control_plane.sql"),
    include_str!("../migrations/20261227000001_proxy_live_reload.sql"),
];

/// Longer than any test runs, so that only a notification can explain a change
/// being applied.
const NEVER: u64 = 3600;

struct Db {
    name: String,
    pool: PgPool,
}

fn options() -> PgConnectOptions {
    std::env::var("DATABASE_URL")
        .expect("DATABASE_URL must be set for the database-backed tests")
        .parse()
        .unwrap()
}

async fn db() -> Db {
    let name = format!("postrust_reload_{}", Uuid::new_v4().simple());
    let mut admin = PgConnection::connect_with(&options()).await.unwrap();
    admin
        .execute(AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect_with(options().database(&name))
        .await
        .unwrap();
    // Twice: they have to be safe to run again.
    for migration in MIGRATIONS.iter().chain(&MIGRATIONS) {
        pool.execute(*migration).await.unwrap();
    }
    Db { name, pool }
}

impl Db {
    async fn run(&self, sql: &str) {
        self.pool
            .execute(AssertSqlSafe(sql.to_string()))
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    /// An operator's route for a path prefix, with an upstream of its own.
    async fn route(&self, name: &str, address: impl std::fmt::Display) {
        self.run(&format!(
            "BEGIN; \
             INSERT INTO proxy_upstreams (name, health_check_enabled) VALUES ('{name}', false); \
             INSERT INTO proxy_upstream_backends (upstream_id, address) \
                 SELECT id, '{address}' FROM proxy_upstreams WHERE name = '{name}'; \
             INSERT INTO proxy_routes (name, match_path, upstream) \
                 VALUES ('{name}', '/{name}', '{name}'); \
             COMMIT"
        ))
        .await;
    }

    /// An active tenant with one live domain, `{slug}.example`.
    async fn tenant(&self, slug: &str, address: impl std::fmt::Display) {
        self.run(&format!(
            "BEGIN; \
             INSERT INTO proxy_tenants (name, slug, email) VALUES ('{slug}', '{slug}', 'x@x'); \
             INSERT INTO proxy_domains \
                 (tenant_id, domain, verification_token, verification_status, enabled) \
                 SELECT id, '{slug}.example', 't', 'verified', true \
                 FROM proxy_tenants WHERE slug = '{slug}'; \
             INSERT INTO proxy_domain_upstreams (tenant_id, name, health_check_enabled) \
                 SELECT id, 'main', false FROM proxy_tenants WHERE slug = '{slug}'; \
             INSERT INTO proxy_domain_backends (upstream_id, address) \
                 SELECT u.id, '{address}' FROM proxy_domain_upstreams u \
                 JOIN proxy_tenants t ON t.id = u.tenant_id WHERE t.slug = '{slug}'; \
             INSERT INTO proxy_domain_routes (domain_id, tenant_id, name, upstream_id) \
                 SELECT d.id, d.tenant_id, 'all', u.id FROM proxy_domains d \
                 JOIN proxy_domain_upstreams u USING (tenant_id) WHERE d.domain = '{slug}.example'; \
             COMMIT"
        ))
        .await;
    }

    /// Point a tenant's backends somewhere else.
    async fn move_tenant(&self, slug: &str, address: impl std::fmt::Display) {
        self.run(&format!(
            "UPDATE proxy_domain_backends SET address = '{address}' WHERE upstream_id IN \
             (SELECT u.id FROM proxy_domain_upstreams u JOIN proxy_tenants t ON t.id = u.tenant_id \
              WHERE t.slug = '{slug}')"
        ))
        .await;
    }

    async fn drop(self) {
        self.pool.close().await;
        let mut admin = PgConnection::connect_with(&options()).await.unwrap();
        admin
            .execute(AssertSqlSafe(format!(
                "DROP DATABASE {} WITH (FORCE)",
                self.name
            )))
            .await
            .unwrap();
    }
}

fn file(poll: u64, rest: &str) -> ProxyConfig {
    toml::from_str(&format!(
        "[server]\nconfig_poll_interval_secs = {poll}\nallow_private_tenant_backends = true\n{rest}"
    ))
    .expect("test config should parse")
}

/// A proxy serving `config` and what is in `db`, and following it.
async fn serve(db: &Db, config: ProxyConfig) -> Proxy {
    let proxy = proxy(config.clone()).await;
    let reloader = Arc::new(DatabaseReloader::new(
        db.pool.clone(),
        proxy.service.clone(),
        config,
    ));
    reloader.load().await.expect("the first load failed");
    tokio::spawn(reloader.run(proxy.cancel.clone()));
    // Until it listens, a change is caught by the reload that follows rather
    // than by a notification, and it is the latter most tests are about.
    listening(db, 1).await;
    proxy
}

async fn listeners(db: &Db) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity \
         WHERE datname = current_database() AND query LIKE 'LISTEN%'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

async fn listening(db: &Db, at_least: i64) {
    eventually("nobody is listening", || async {
        listeners(db).await >= at_least
    })
    .await;
}

async fn eventually<F: Future<Output = bool>>(what: &str, check: impl Fn() -> F) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !check().await {
        assert!(tokio::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Wait for `host` and `path` to be answered with `status` and `body`.
async fn becomes(proxy: &Proxy, host: &str, path: &str, status: u16, body: &str) {
    eventually(
        &format!("{host}{path} never became {status} {body}"),
        || async {
            let (s, b) = proxy.get(host, path).await;
            s == status && (body.is_empty() || b == body)
        },
    )
    .await;
}

/// Longer than a change takes to be applied.
async fn long_enough() {
    tokio::time::sleep(Duration::from_secs(2)).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn rows_added_changed_and_deleted_are_served_without_a_restart() {
    let db = db().await;
    let (one, two) = (plain_backend("one").await, plain_backend("two").await);
    // Two instances on one database.
    let a = serve(&db, file(NEVER, "")).await;
    let b = serve(&db, file(NEVER, "")).await;
    listening(&db, 2).await;
    assert_eq!(a.get("h", "/r").await.0, 404);

    db.route("r", one.addr).await;
    for proxy in [&a, &b] {
        becomes(proxy, "h", "/r", 200, "one").await;
    }
    db.run(&format!(
        "UPDATE proxy_upstream_backends SET address = '{}'",
        two.addr
    ))
    .await;
    for proxy in [&a, &b] {
        becomes(proxy, "h", "/r", 200, "two").await;
    }
    db.run("UPDATE proxy_routes SET match_path = '/moved'")
        .await;
    for proxy in [&a, &b] {
        becomes(proxy, "h", "/moved", 200, "two").await;
        assert_eq!(proxy.get("h", "/r").await.0, 404);
    }
    db.run("DELETE FROM proxy_routes").await;
    for proxy in [&a, &b] {
        becomes(proxy, "h", "/moved", 404, "").await;
    }
    drop((a, b));
    db.drop().await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_tenant_is_served_only_while_it_is_entitled_to_be() {
    let db = db().await;
    let backend = plain_backend("tenant").await;
    let proxy = serve(&db, file(NEVER, "")).await;
    assert_eq!(proxy.get("t.example", "/").await.0, 404);

    db.tenant("t", backend.addr).await;
    becomes(&proxy, "t.example", "/", 200, "tenant").await;
    // Its domain, and no other.
    assert_eq!(proxy.get("other.example", "/").await.0, 404);

    for (off, on) in [
        (
            "UPDATE proxy_tenants SET status = 'suspended'",
            "UPDATE proxy_tenants SET status = 'active'",
        ),
        (
            "UPDATE proxy_domains SET enabled = false",
            "UPDATE proxy_domains SET enabled = true",
        ),
        (
            "UPDATE proxy_domains SET verification_status = 'expired'",
            "UPDATE proxy_domains SET verification_status = 'verified'",
        ),
    ] {
        db.run(off).await;
        becomes(&proxy, "t.example", "/", 404, "").await;
        db.run(on).await;
        becomes(&proxy, "t.example", "/", 200, "tenant").await;
    }

    // Its upstream deleted: the route still claims the request, and fails it.
    db.run("DELETE FROM proxy_domain_upstreams").await;
    becomes(&proxy, "t.example", "/", 503, "").await;
    db.run("DELETE FROM proxy_tenants").await;
    becomes(&proxy, "t.example", "/", 404, "").await;
    drop(proxy);
    db.drop().await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn one_tenants_bad_row_holds_back_only_that_tenant() {
    let db = db().await;
    let (one, two) = (plain_backend("one").await, plain_backend("two").await);
    db.tenant("bad", one.addr).await;
    db.tenant("good", one.addr).await;
    let proxy = serve(&db, file(NEVER, "")).await;
    assert_eq!(proxy.get("bad.example", "/").await.1, "one");

    // Nothing in the schema stops this; the API would have.
    db.run(
        "UPDATE proxy_domain_routes SET path_pattern = '(', path_type = 'regex' \
         WHERE domain_id = (SELECT id FROM proxy_domains WHERE domain = 'bad.example')",
    )
    .await;
    db.move_tenant("bad", two.addr).await;
    db.move_tenant("good", two.addr).await;
    db.tenant("new", two.addr).await;
    db.route("operator", two.addr).await;

    becomes(&proxy, "good.example", "/", 200, "two").await;
    becomes(&proxy, "new.example", "/", 200, "two").await;
    becomes(&proxy, "h", "/operator", 200, "two").await;
    // All of what it had, rather than some of each.
    assert_eq!(proxy.get("bad.example", "/").await, (200, "one".into()));

    // A bad row is not a way to go on being served.
    db.run("UPDATE proxy_domains SET enabled = false WHERE domain = 'bad.example'")
        .await;
    becomes(&proxy, "bad.example", "/", 404, "").await;
    db.run("UPDATE proxy_domains SET enabled = true WHERE domain = 'bad.example'")
        .await;
    db.run("UPDATE proxy_domain_routes SET path_pattern = '/', path_type = 'prefix'")
        .await;
    becomes(&proxy, "bad.example", "/", 200, "two").await;
    drop(proxy);
    db.drop().await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_name_the_file_has_already_is_not_taken_over() {
    let db = db().await;
    let backends = [
        plain_backend("file").await,
        plain_backend("database").await,
        plain_backend("tenant").await,
    ];
    let config = file(
        NEVER,
        &format!(
            "[[routes]]\nname = \"mine\"\nupstream = \"mine\"\nmatch = {{ path = \"/mine\" }}\n\
             [[routes]]\nname = \"host\"\nupstream = \"mine\"\nmatch = {{ host = \"claimed.example\" }}\n\
             [[upstreams]]\nname = \"mine\"\nbackends = [{{ address = \"{}\" }}]\n",
            backends[0].addr
        ),
    );
    db.route("other", backends[1].addr).await;
    let proxy = serve(&db, config.clone()).await;
    assert_eq!(proxy.get("h", "/other").await.1, "database");

    db.route("mine", backends[1].addr).await;
    db.run("DELETE FROM proxy_routes WHERE name = 'other'")
        .await;
    db.tenant("t", backends[2].addr).await;
    db.tenant("claimed", backends[2].addr).await;

    // The tenants' part is applied, so the reload has happened.
    becomes(&proxy, "t.example", "/", 200, "tenant").await;
    assert_eq!(proxy.get("h", "/mine").await.1, "file");
    // The operator's rows are refused together, the deletion among them.
    assert_eq!(proxy.get("h", "/other").await.1, "database");
    // A host the operator routes is not a tenant's to answer for.
    assert_eq!(proxy.get("claimed.example", "/").await.1, "file");

    // Starting on such a database is refused.
    let second = common::proxy(config.clone()).await;
    let reloader = DatabaseReloader::new(db.pool.clone(), second.service.clone(), config);
    let error = reloader.load().await.unwrap_err().to_string();
    assert!(
        error.contains("both the config file and the database"),
        "{error}"
    );

    db.run("DELETE FROM proxy_upstreams WHERE name = 'mine'")
        .await;
    db.run("DELETE FROM proxy_routes WHERE name = 'mine'").await;
    becomes(&proxy, "h", "/other", 404, "").await;
    assert_eq!(proxy.get("h", "/mine").await.1, "file");
    drop((proxy, second));
    db.drop().await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn requests_and_tunnels_in_flight_survive_losing_their_route() {
    let db = db().await;
    let backend = plain_backend("slow").await;
    db.route("slow", backend.addr).await;
    let proxy = serve(&db, file(NEVER, "")).await;

    let mut waiting = proxy.send("h", "/slow/wait", "").await;
    let mut tunnel = proxy.send("h", "/slow", WEBSOCKET).await;
    assert!(read_head(&mut tunnel).await.unwrap().contains(" 101 "));
    echoes(&mut tunnel, "before").await;

    db.run("DELETE FROM proxy_routes; DELETE FROM proxy_upstreams")
        .await;
    becomes(&proxy, "h", "/slow", 404, "").await;

    echoes(&mut tunnel, "after").await;
    backend.release.notify_one();
    assert_eq!(read_response(&mut waiting).await, (200, "slow".into()));
    drop(proxy);
    db.drop().await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_lost_listening_connection_is_replaced() {
    let db = db().await;
    let (one, two) = (plain_backend("one").await, plain_backend("two").await);
    let proxy = serve(&db, file(NEVER, "")).await;

    // Kill it and change something in one transaction, so that the change is
    // announced to nobody.
    db.run(&format!(
        "BEGIN; \
         INSERT INTO proxy_upstreams (name) VALUES ('u'); \
         INSERT INTO proxy_upstream_backends (upstream_id, address) \
             SELECT id, '{}' FROM proxy_upstreams; \
         INSERT INTO proxy_routes (name, upstream) VALUES ('r', 'u'); \
         SELECT pg_terminate_backend(pid, 5000) FROM pg_stat_activity \
             WHERE datname = current_database() AND query LIKE 'LISTEN%'; \
         COMMIT",
        one.addr
    ))
    .await;
    becomes(&proxy, "h", "/", 200, "one").await;

    // And the replacement hears the next one.
    listening(&db, 1).await;
    long_enough().await;
    db.run(&format!(
        "UPDATE proxy_upstream_backends SET address = '{}'",
        two.addr
    ))
    .await;
    becomes(&proxy, "h", "/", 200, "two").await;
    drop(proxy);
    db.drop().await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_change_nobody_announces_is_found_by_polling() {
    let db = db().await;
    let backend = plain_backend("polled").await;
    db.run(
        "ALTER TABLE proxy_routes DISABLE TRIGGER USER; \
         ALTER TABLE proxy_upstreams DISABLE TRIGGER USER; \
         ALTER TABLE proxy_upstream_backends DISABLE TRIGGER USER",
    )
    .await;
    let never = serve(&db, file(NEVER, "")).await;
    let polling = serve(&db, file(1, "")).await;
    listening(&db, 2).await;
    long_enough().await;

    db.route("r", backend.addr).await;
    becomes(&polling, "h", "/r", 200, "polled").await;
    // The control: it really was the poll.
    assert_eq!(never.get("h", "/r").await.0, 404);
    drop((never, polling));
    db.drop().await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn what_is_known_of_an_unchanged_upstream_is_kept() {
    let db = db().await;
    let (up, spare) = (plain_backend("up").await, plain_backend("spare").await);
    // Bound and dropped, so that nothing is listening there.
    let down = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap()
    };
    db.route("checked", up.addr).await;
    db.run(&format!(
        "INSERT INTO proxy_upstream_backends (upstream_id, address) \
             SELECT id, '{down}' FROM proxy_upstreams; \
         UPDATE proxy_upstreams SET health_check_enabled = true, \
             health_check_interval_secs = 1, health_check_timeout_secs = 1, \
             unhealthy_threshold = 1"
    ))
    .await;
    db.run(
        "UPDATE proxy_routes SET rate_limit_key = 'client_ip', rate_limit_requests = 20, \
            rate_limit_window_secs = 100000",
    )
    .await;
    let down_id: Uuid =
        sqlx::query_scalar("SELECT id FROM proxy_upstream_backends WHERE address = $1")
            .bind(down.to_string())
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let proxy = serve(&db, file(NEVER, "")).await;
    eventually("the dead backend was never found out", || async {
        !proxy.health.is_healthy(down_id)
    })
    .await;
    for _ in 0..20 {
        assert_eq!(proxy.get("h", "/checked").await.0, 200);
    }
    assert_eq!(proxy.get("h", "/checked").await.0, 429);

    // Something else entirely, then the upstream itself but not that backend.
    for change in [
        "INSERT INTO proxy_routes (name, match_path, upstream) VALUES ('new', '/new', 'checked')",
        "UPDATE proxy_upstreams SET lb_strategy = 'random'; \
         UPDATE proxy_routes SET match_path = '/newer' WHERE name = 'new'",
    ] {
        db.run(change).await;
        let path = if change.contains("newer") {
            "/newer"
        } else {
            "/new"
        };
        // Every answer from the first one on, not just once it settles: a
        // forgotten health check would send some of these to the dead backend.
        eventually("the change was never applied", || async {
            let status = proxy.get("h", path).await.0;
            assert!(status == 404 || status == 200, "{status}");
            status == 200
        })
        .await;
        for _ in 0..10 {
            assert_eq!(proxy.get("h", path).await.0, 200);
        }
        assert!(!proxy.health.is_healthy(down_id));
        assert_eq!(proxy.get("h", "/checked").await.0, 429);
    }

    // A backend added is checked, and one removed no longer is.
    db.run(&format!(
        "INSERT INTO proxy_upstream_backends (upstream_id, address) \
         SELECT id, '{}' FROM proxy_upstreams",
        spare.addr
    ))
    .await;
    eventually("the new backend was never checked", || async {
        spare.checks.load(Ordering::SeqCst) > 0
    })
    .await;
    db.run(&format!(
        "DELETE FROM proxy_upstream_backends WHERE address IN ('{}', '{down}')",
        up.addr
    ))
    .await;
    becomes(&proxy, "h", "/newer", 200, "spare").await;
    long_enough().await;
    assert!(proxy.health.get_health(down_id).is_none());
    let before = up.checks.load(Ordering::SeqCst);
    long_enough().await;
    assert_eq!(up.checks.load(Ordering::SeqCst), before);
    drop(proxy);
    db.drop().await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_tenant_may_not_have_a_backend_inside_the_network() {
    let db = db().await;
    let backend = plain_backend("inside").await;
    db.tenant("t", backend.addr).await;
    db.tenant("named", format!("localhost:{}", backend.addr.port()))
        .await;
    // An operator's may be anywhere.
    db.route("operator", backend.addr).await;
    let mut config = file(NEVER, "");
    config.server.allow_private_tenant_backends = false;
    let proxy = serve(&db, config).await;
    assert_eq!(proxy.get("t.example", "/").await.0, 404);
    assert_eq!(proxy.get("named.example", "/").await.0, 404);
    assert_eq!(proxy.get("h", "/operator").await.0, 200);
    drop(proxy);
    db.drop().await;
}

/// The tenant tables have nowhere to put a CA file, and neither table takes
/// TLS settings for a backend that will be spoken to in the clear.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn the_schema_keeps_tls_settings_where_they_mean_something() {
    let db = db().await;
    db.route("r", "backend.example:443").await;
    db.tenant("t", "backend.example:443").await;
    for refused in [
        "UPDATE proxy_domain_backends SET scheme = 'https', tls_ca_file = '/etc/passwd'",
        "UPDATE proxy_domain_backends SET tls_server_name = 'x.example'",
        "UPDATE proxy_upstream_backends SET tls_ca_file = '/ca.pem'",
        "UPDATE proxy_upstream_backends SET tls_server_name = 'x.example'",
    ] {
        assert!(
            db.pool.execute(refused).await.is_err(),
            "accepted: {refused}"
        );
    }

    // A CA file that is not there is a configuration that is not applied.
    let config = file(NEVER, "");
    let proxy = serve(&db, config).await;
    db.run(
        "UPDATE proxy_upstream_backends SET scheme = 'https', tls_ca_file = '/no/such/ca.pem'; \
         UPDATE proxy_routes SET match_path = '/moved'",
    )
    .await;
    long_enough().await;
    assert_eq!(proxy.get("h", "/moved").await.0, 404);
    drop(proxy);
    db.drop().await;
}
