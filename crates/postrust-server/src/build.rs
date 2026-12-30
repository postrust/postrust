//! Building the application a host serves.
//!
//! Everything between a loaded configuration and a router answering requests:
//! the pool, the schema cache, the REST surface, GraphQL and the layers around
//! them. The `postrust` binary serves the result on a socket; the Lambda
//! adapter hands the same router to the Lambda runtime. One path, so a request
//! is answered the same way wherever it arrives -- the Lambda adapter used to
//! be a second copy of the request path, and that copy bound no parameters and
//! switched to no role.

use crate::app::{self, handle_request};
use crate::custom;
use crate::state::AppState;
use anyhow::Result;
#[cfg(feature = "graphql")]
use axum::routing::{get, post};
use axum::{
    extract::{DefaultBodyLimit, Request},
    http::{HeaderValue, Method},
    response::{IntoResponse, Json},
    routing::{any, Route},
    Router,
};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use std::convert::Infallible;
use std::sync::Arc;
use tower::{Layer, Service};
use tower_http::cors::{AllowOrigin, Any as CorsAny, CorsLayer};
use tracing::{error, info};

/// What the host running the application can do beyond answering requests.
///
/// A server process lives as long as it likes and owns its sockets. A Lambda
/// sandbox is frozen between invocations, so a task listening for `NOTIFY` is
/// asleep exactly when the notification arrives, and API Gateway does not
/// upgrade a connection to a WebSocket at all.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Host {
    /// Long-lived background work: the `NOTIFY` schema reloader
    /// (`db_channel_enabled`) and the subscription broker's listener.
    pub background_tasks: bool,
    /// Upgrading a connection to a WebSocket, which GraphQL subscriptions are
    /// served over.
    pub websockets: bool,
}

impl Host {
    /// A long-running server process.
    pub const SERVER: Host = Host {
        background_tasks: true,
        websockets: true,
    };

    /// An AWS Lambda function: no background work, no WebSockets.
    pub const LAMBDA: Host = Host {
        background_tasks: false,
        websockets: false,
    };
}

/// The application, ready to serve.
#[non_exhaustive]
pub struct App {
    /// Every route the configuration enables, with its layers and state.
    pub router: Router,
    /// The state the routes share, for anything served beside them -- the
    /// binary's admin port answers health checks from it.
    pub state: Arc<AppState>,
}

/// Connect, load the schema cache and build the router.
///
/// Fails rather than serving something partial when the database cannot be
/// reached or a setting cannot be honoured. GraphQL is the exception: a schema
/// that cannot be built is logged and the rest is served without it.
///
/// The application with nothing of the caller's added. [`Builder`] builds the
/// same with routes of the caller's own beside it.
pub async fn build(config: postrust_core::AppConfig, host: Host) -> Result<App> {
    Builder::new(config, host).build().await
}

/// Builds the application with routes of the caller's own beside the API.
///
/// For a binary of your own that depends on this crate rather than a fork of
/// it: webhooks, an endpoint that does several things in one transaction,
/// anything that is not a table or a function.
///
/// ```no_run
/// # async fn run() -> anyhow::Result<()> {
/// use axum::{routing::post, Router};
/// use postrust_server::{AppState, Builder, Host};
/// use std::sync::Arc;
///
/// let hooks: Router<Arc<AppState>> = Router::new().route("/stripe", post(|| async { "ok" }));
/// let config = postrust_core::AppConfig::try_from_env()?;
/// let app = Builder::new(config, Host::SERVER)
///     .nest("/hooks", hooks)
///     .build()
///     .await?;
/// # let _ = app;
/// # Ok(())
/// # }
/// ```
///
/// A nested router is served with everything the API is served with: the
/// CORS policy, the body limit, the `OPTIONS` handling and the shared
/// [`AppState`]. Its routes are explicit routes, so in compatibility mode they
/// are matched before the REST surface served at the root -- a table that
/// shares a prefix's name is shadowed there, and stays reachable under `/api`.
///
/// [`Builder::layer`] is for what has to see every request rather than only
/// the caller's own: an authentication gate, a rate limit, a header every
/// response carries.
#[must_use = "a Builder does nothing until `build` is called"]
pub struct Builder {
    config: postrust_core::AppConfig,
    host: Host,
    nests: Vec<(String, Router<Arc<AppState>>)>,
    layers: Vec<Wrap>,
    plugins: crate::plugin::Plugins,
}

/// A layer given to [`Builder::layer`], held until there is a router for it.
///
/// Boxed as the step that applies it rather than as the layer, since each
/// layer is its own type and only `Router::layer` knows what it needs of one.
type Wrap = Box<dyn FnOnce(Router) -> Router + Send>;

impl Builder {
    /// The application `config` asks for, on `host`, with nothing added yet.
    pub fn new(config: postrust_core::AppConfig, host: Host) -> Self {
        Builder {
            config,
            host,
            nests: Vec::new(),
            layers: Vec::new(),
            plugins: Vec::new(),
        }
    }

    /// Add a [`Plugin`](crate::plugin::Plugin). May be called more than once.
    ///
    /// Its routes are nested after the ones given to [`Builder::nest`], under
    /// the same checks, and its background work starts once the database is
    /// connected and the schema cache loaded. [`Builder::build`] refuses two
    /// plugins of one name, and one that needs background work on a host that
    /// runs none.
    pub fn plugin(mut self, plugin: impl crate::plugin::Plugin) -> Self {
        self.plugins.push(Arc::new(plugin));
        self
    }

    /// Serve `router` under `prefix`. May be called more than once.
    ///
    /// The prefix is taken as a path: the leading slash is added if missing
    /// and a trailing one dropped, so `"hooks"`, `"/hooks"` and `"/hooks/"`
    /// are one prefix. Nothing is checked until [`Builder::build`], which
    /// refuses a prefix that is the root, that overlaps a path the server
    /// serves itself ([`RESERVED_PREFIXES`], and `/_` itself), or that
    /// overlaps another prefix given here. In compatibility mode, where REST
    /// is served at `/` as well, a prefix whose first segment is `rpc` or the
    /// name of a table or view in an exposed schema takes those paths from
    /// REST, and a warning says so at start-up. A prefix beneath `/_`, such as
    /// `/_/hooks`, is served beside the built-in `/_/health` and `/_/ready`.
    pub fn nest(mut self, prefix: impl Into<String>, router: Router<Arc<AppState>>) -> Self {
        self.nests.push((prefix.into(), router));
        self
    }

    /// Wrap the whole application in `layer`. May be called more than once.
    ///
    /// Outermost, around every route the server serves and around its own
    /// layers too, so it sees each request first and each response last --
    /// including a preflight the CORS policy answers itself, and a refusal
    /// that never reaches a handler. Of several, the one given last is the
    /// outermost, as with `Router::layer`.
    ///
    /// For something only the caller's own routes need, put the layer on the
    /// router given to [`Builder::nest`] instead.
    pub fn layer<L>(mut self, layer: L) -> Self
    where
        L: Layer<Route> + Clone + Send + Sync + 'static,
        L::Service: Service<Request> + Clone + Send + Sync + 'static,
        <L::Service as Service<Request>>::Response: IntoResponse + 'static,
        <L::Service as Service<Request>>::Error: Into<Infallible> + 'static,
        <L::Service as Service<Request>>::Future: Send + 'static,
    {
        self.layers
            .push(Box::new(move |router: Router| router.layer(layer)));
        self
    }

    /// Connect, load the schema cache and build the router.
    ///
    /// The prefixes given to [`Builder::nest`] are checked first, before
    /// anything is connected to, so a clash is reported as an error rather
    /// than as a panic from the router -- and without a database to find it.
    /// Otherwise as [`build`].
    pub async fn build(self) -> Result<App> {
        // The plugins first, and their routes with the caller's own, so a
        // plugin that cannot run or a prefix it shares is reported the same
        // way and as early.
        crate::plugin::check(&self.plugins, self.host)?;
        let mut nests = self.nests;
        for plugin in &self.plugins {
            if let Some((prefix, router)) = plugin.routes() {
                nests.push((prefix, router));
            }
        }
        let nests = mount_points(nests)?;
        // The JWT keys too, for the same reason: a key set that does not
        // parse, or a JWKS URL that would not be fetched, is a configuration
        // error, and is better reported before the database is connected to
        // than after. Made once, here, and handed to the state.
        let jwt = jwt_config(&self.config)?;
        let direct = direct_options(&self.config)?;
        let mut app = assemble(
            self.config,
            self.host,
            nests,
            jwt,
            direct,
            self.plugins.clone(),
        )
        .await?;
        // The plugins' layers inside the caller's: a layer given to
        // `Builder::layer` is the outermost, as it says it is.
        for plugin in &self.plugins {
            app.router = plugin.layer(app.router);
        }
        for wrap in self.layers {
            app.router = wrap(app.router);
        }
        Ok(app)
    }
}

/// The paths the server serves itself, which a prefix given to
/// [`Builder::nest`] may neither equal nor sit above or beneath.
///
/// Reserved whether or not the feature that serves them is compiled in, so
/// that a binary which builds today does not start failing when GraphQL or the
/// admin UI is turned on. `/_` is not in the list: the built-in routes under
/// it are, and the rest of it is the caller's.
pub const RESERVED_PREFIXES: &[&str] = &[
    "/api",
    "/healthz",
    "/v1/version",
    "/v1/graphql",
    "/v1alpha1/graphql",
    "/admin",
    "/_/health",
    "/_/ready",
];

/// Where the built-in custom router is mounted.
const CUSTOM_PREFIX: &str = "/_";

/// How many connections to `PGRST_DB_DIRECT_URI` there may be. The server holds
/// one for schema reloads and one for subscriptions, each only where it is
/// turned on, and event triggers hold a third. The rest is for plugins.
const DIRECT_POOL_SIZE: u32 = 5;

/// How long one of them that nobody uses is kept.
const DIRECT_IDLE: std::time::Duration = std::time::Duration::from_secs(30);

/// The caller's routers, each under its prefix once the prefix is checked.
type Nests = Vec<(String, Router<Arc<AppState>>)>;

/// Check the prefixes given to [`Builder::nest`], normalizing each.
fn mount_points(nests: Nests) -> Result<Nests> {
    let mut checked: Nests = Vec::with_capacity(nests.len());
    for (given, router) in nests {
        let taken: Vec<&str> = checked.iter().map(|(prefix, _)| prefix.as_str()).collect();
        let prefix = check_prefix(&given, &taken)?;
        checked.push((prefix, router));
    }
    Ok(checked)
}

/// `given` as a prefix to nest at -- one leading slash, no trailing one -- or
/// why it cannot be nested at beside the server's own paths and the prefixes
/// already `taken`.
fn check_prefix(given: &str, taken: &[&str]) -> Result<String> {
    let trimmed = given.trim().trim_matches('/');
    if trimmed.is_empty() {
        // The root is the API's in compatibility mode and the server's own
        // directory otherwise; a router merged there would take one or the
        // other.
        anyhow::bail!("cannot nest routes at {given:?}: a prefix must name a path below /");
    }
    // An empty segment matches nothing a client sends, and a parameter or a
    // wildcard in a nest path is something the router refuses by panicking.
    // Both are refused here instead, where it can be said why.
    if trimmed
        .split('/')
        .any(|segment| segment.is_empty() || segment.contains(['{', '}', '*']))
    {
        anyhow::bail!(
            "cannot nest routes at {given:?}: a prefix is literal path segments, \
             without parameters, wildcards or empty segments"
        );
    }
    let prefix = format!("/{trimmed}");

    // Overlap rather than equality. `/v1` is not `/v1/version`, but nesting
    // at `/v1` claims everything beneath it, and which of the two then
    // answers `/v1/version` would be settled by the router's matching
    // priority rather than by anything the caller wrote. A nest at exactly
    // the same path as another is one the router refuses by panicking.
    if prefix == CUSTOM_PREFIX {
        anyhow::bail!(
            "cannot nest routes at {given:?}: the server serves /_ itself; nest beneath it, \
             at /_/<name>, instead"
        );
    }
    if let Some(reserved) = RESERVED_PREFIXES
        .iter()
        .find(|reserved| overlaps(&prefix, reserved))
    {
        anyhow::bail!(
            "cannot nest routes at {given:?}: it overlaps {reserved}, which the server serves itself"
        );
    }
    if let Some(other) = taken.iter().find(|other| overlaps(&prefix, other)) {
        anyhow::bail!("cannot nest routes at {given:?}: it overlaps {other}, nested earlier");
    }
    Ok(prefix)
}

/// Whether `path` is `base` or beneath it, segment by segment: `/apis` is not
/// beneath `/api`.
/// In compatibility mode REST is served at `/` too, beneath every path no
/// route claims, so a prefix naming a table, a view or `/rpc` takes those
/// requests from REST. That is allowed -- the route was asked for, and the
/// table is still served under `/api` -- but said, so it is not found out
/// from a response. Checked against the schema cache at start-up.
fn warn_of_shadowing(nests: &Nests, schema_cache: &postrust_core::SchemaCache, schemas: &[String]) {
    for (prefix, _) in nests {
        let first = prefix
            .trim_start_matches('/')
            .split('/')
            .next()
            .unwrap_or_default();
        if first == "rpc" {
            tracing::warn!(
                "compatibility mode: routes nested at {prefix} answer in place of the \
                 database functions REST serves at /rpc; they are still served at /api/rpc"
            );
        }
        if let Some(table) = schema_cache
            .tables
            .keys()
            .find(|qi| qi.name == first && schemas.contains(&qi.schema))
        {
            tracing::warn!(
                "compatibility mode: routes nested at {prefix} answer in place of {}.{first}, \
                 which REST would serve at /{first}; it is still served at /api/{first}",
                table.schema
            );
        }
    }
}

fn beneath(path: &str, base: &str) -> bool {
    path.strip_prefix(base)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether nesting at both `a` and `b` would claim a path twice.
fn overlaps(a: &str, b: &str) -> bool {
    beneath(a, b) || beneath(b, a)
}

/// The keys and claims tokens are verified with: `PGRST_JWT_SECRET`, and the
/// key set at `PGRST_JWT_JWKS_URL` when there is one (not yet fetched); or
/// what `HASURA_GRAPHQL_JWT_SECRET` says.
fn jwt_config(config: &postrust_core::AppConfig) -> Result<postrust_auth::JwtConfig> {
    let jwt = postrust_engine::jwt_config(config).map_err(|e| match e.names_its_setting() {
        true => anyhow::anyhow!("{e}"),
        false => anyhow::anyhow!("PGRST_JWT_SECRET: {e}"),
    })?;
    // Its errors name `PGRST_JWT_JWKS_URL` themselves.
    crate::jwks::attach(jwt, config).map_err(|e| anyhow::anyhow!("{e}"))
}

/// How to connect to `PGRST_DB_DIRECT_URI`, if it is set.
///
/// The error repeats nothing of it, and not what the parser says either: that
/// can quote a part, and a password with a `/` or a `?` in it is one of the
/// ways to get here.
fn direct_options(config: &postrust_core::AppConfig) -> Result<Option<PgConnectOptions>> {
    let Some(uri) = &config.db_direct_uri else {
        return Ok(None);
    };
    // sqlx takes any scheme.
    let named = ["postgres://", "postgresql://"];
    match uri.parse() {
        Ok(options) if named.iter().any(|scheme| uri.starts_with(scheme)) => Ok(Some(options)),
        _ => anyhow::bail!(
            "PGRST_DB_DIRECT_URI is not a PostgreSQL connection URI \
             (postgres://user:password@host:port/database, with special characters in the \
             password percent-encoded). It is not repeated here, since it may hold a password"
        ),
    }
}

/// The pool for what needs a connection to itself.
///
/// Nothing is kept open in it: a connection is made when something listens,
/// and closed soon after it stops. On a host with background work one is made
/// first all the same, and closed, to find out now that the address is wrong
/// rather than from notifications that never came.
async fn connect_direct(
    uri: &str,
    options: PgConnectOptions,
    config: &postrust_core::AppConfig,
    host: Host,
) -> Result<sqlx::PgPool> {
    info!("Direct database connection: {}", mask_db_uri(uri));
    let timeout = std::time::Duration::from_secs(config.db_pool_timeout);
    if host.background_tasks {
        use sqlx::Connection as _;
        // Not through the pool, which tries a refused connection again until
        // its timeout and then says only that it timed out.
        let connecting = sqlx::PgConnection::connect_with(&options);
        let why = match tokio::time::timeout(timeout, connecting).await {
            Ok(Ok(connection)) => {
                let _ = connection.close().await;
                None
            }
            Ok(Err(e)) => Some(e.to_string()),
            Err(_) => Some(format!("no answer within {timeout:?}")),
        };
        if let Some(why) = why {
            anyhow::bail!(
                "could not connect to PGRST_DB_DIRECT_URI ({}): {why}",
                mask_db_uri(uri)
            );
        }
    } else {
        info!("PGRST_DB_DIRECT_URI is not used by the server itself: this host does not listen");
    }
    Ok(PgPoolOptions::new()
        .max_connections(DIRECT_POOL_SIZE)
        .min_connections(0)
        .idle_timeout(DIRECT_IDLE)
        .acquire_timeout(timeout)
        .connect_lazy_with(options))
}

/// Everything [`Builder::build`] does once the caller's prefixes and the JWT
/// configuration are checked.
async fn assemble(
    config: postrust_core::AppConfig,
    host: Host,
    nests: Nests,
    jwt: postrust_auth::JwtConfig,
    direct: Option<PgConnectOptions>,
    plugins: crate::plugin::Plugins,
) -> Result<App> {
    info!("Database: {}", mask_db_uri(&config.db_uri));

    // Create database pool
    let connect_options: PgConnectOptions = config
        .db_uri
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid database URI: {e}"))?;

    // Prepared statements are sqlx's default and stay on unless asked. Turning
    // them off is for a connection pooler in transaction mode -- PgBouncer and
    // the like -- where the server connection a statement was prepared on is
    // not the one the next query lands on, and every reuse fails with
    // "prepared statement does not exist".
    let connect_options = if config.db_prepared_statements {
        connect_options
    } else {
        info!("Prepared statements disabled");
        connect_options.statement_cache_capacity(0)
    };

    let pool = PgPoolOptions::new()
        .max_connections(config.db_pool_size)
        .acquire_timeout(std::time::Duration::from_secs(config.db_pool_timeout))
        .connect_with(connect_options)
        .await?;

    info!("Connected to database");

    let direct_pool = match (&config.db_direct_uri, direct) {
        (Some(uri), Some(options)) => Some(connect_direct(uri, options, &config, host).await?),
        _ => None,
    };
    if config.outbound_deny_private {
        info!("Outbound requests are made to public addresses only");
        crate::outbound::warn_of_proxies();
    }

    // Load schema cache
    let schema_cache = postrust_core::SchemaCache::load_with_search_path(
        &pool,
        &config.db_schemas,
        &config.db_extra_search_path,
    )
    .await?;
    info!("{}", schema_cache.summary());
    if config.compat_mode {
        warn_of_shadowing(&nests, &schema_cache, &config.db_schemas);
    }

    // Create app state
    let mut state = AppState::with_jwt(pool, schema_cache, config.clone(), jwt);
    state.direct_pool = direct_pool;
    let state = Arc::new(state);

    // The pool and the token cache, for the metrics read when collected.
    #[cfg(feature = "otel")]
    crate::otel::observe(&state);

    // `db_channel_enabled`: reload the schema cache when PostgreSQL says the
    // schema changed, instead of on a restart. A migration ends with
    // `NOTIFY pgrst, 'reload schema'` and the API picks the new shape up.
    //
    // The REST cache is swapped here; each reload then bumps `reloaded`, and
    // the GraphQL schema, built from its own snapshot of the cache, is
    // rebuilt from the new one when it sees the bump.
    // Keys from `PGRST_JWT_JWKS_URL`: fetched once before serving, then kept
    // fresh in the background where the host runs background work. A fetch
    // that fails does not stop the start; see `crate::jwks`.
    crate::jwks::start(&state, host).await;

    let (reloaded, schema_reloads) = tokio::sync::watch::channel(0u64);
    if config.db_channel_enabled && host.background_tasks {
        spawn_schema_reloader(state.clone(), config.db_channel.clone(), reloaded);
    }
    // The plugins hear of a reload from a receiver of their own, so neither
    // they nor the GraphQL rebuilder can miss one the other consumed.
    #[cfg(feature = "graphql")]
    let graphql_plugins = plugins.clone();
    crate::plugin::start(plugins, state.clone(), host, schema_reloads.clone()).await?;
    #[cfg(not(feature = "graphql"))]
    drop(schema_reloads);

    // Build REST API router (under /api prefix)
    let api_router: Router<Arc<AppState>> = Router::new()
        .route("/", any(handle_request))
        .route("/{*path}", any(handle_request));

    // Build main router
    let mut app: Router<Arc<AppState>> = Router::new().nest("/api", api_router);

    // Two endpoints every Hasura deployment has, and that the things around a
    // deployment reach for without being asked to: `/healthz` is what a load
    // balancer, a Kubernetes probe and `docker-compose` healthchecks are
    // already configured to poll, and `/v1/version` is what a client library
    // calls to decide which features to use. Serving them costs nothing and
    // not serving them makes a drop-in replacement fail its first health
    // check.
    app = app
        .route("/healthz", axum::routing::get(|| async { "OK" }))
        .route(
            "/v1/version",
            axum::routing::get(|| async {
                Json(serde_json::json!({ "version": env!("CARGO_PKG_VERSION") }))
            }),
        );

    // Add custom routes (health checks, webhooks, etc.)
    //
    // The caller's own routes go in here too, before any layer is applied, so
    // they are wrapped in the same CORS policy, body limit and `OPTIONS`
    // handling as the API. One beneath `/_`, such as `/_/hooks`, sits beside
    // the nest at `/_`: the more specific path is matched first.
    app = app.nest(CUSTOM_PREFIX, custom::custom_router());
    info!("Custom routes enabled at /_");
    for (prefix, router) in nests {
        info!("Custom routes enabled at {}", prefix);
        // In compatibility mode, or for a SQLSTATE `PGRST_DB_ERRORS_VERBATIM`
        // lists, a database error is answered in the database's own words,
        // and one `PGRST_DB_ERROR_STATUS` maps has the status it gives, by
        // REST and so by a route's `postrust_server::Error` too. The
        // error cannot see the configuration when `?` makes it, so this
        // renders it again on the way out; see `crate::error`.
        let router = match config.any_verbatim_db_errors() || !config.db_error_status.is_empty() {
            true => router.layer(axum::middleware::map_response_with_state(
                state.clone(),
                crate::error::render_verbatim,
            )),
            false => router,
        };
        app = app.nest(&prefix, router);
    }

    // Add admin routes and GraphQL endpoint if feature is enabled
    #[cfg(feature = "graphql")]
    {
        use crate::observe::{Identity, Observers, Transport, Watch};
        use async_graphql_axum::GraphQLBatchRequest as GqlRequest;
        use axum::extract::State as AxumState;
        use axum::http::HeaderMap;
        use postrust_graphql::handler::GraphQLState;
        use postrust_graphql::schema::SchemaConfig;

        #[cfg(feature = "admin-ui")]
        {
            info!("Admin UI enabled at /admin");
            app = app.nest("/admin", crate::admin::admin_router());
        }

        // Create GraphQL state with subscriptions enabled
        let schema_cache_snapshot = state.schema_cache.read().await.clone();
        let schema_cache_arc = Arc::new(schema_cache_snapshot);
        // Makes the input checks the metadata asks for, and so has a say in
        // whether it can.
        let validator = Arc::new(
            crate::validate::HttpValidator::new(config.outbound_deny_private)
                .map_err(|e| anyhow::anyhow!(e))?,
        );
        // What Hasura keeps in metadata and a schema cannot carry: the names,
        // and what each role may do. Absent, every name is derived exactly as
        // before and there is no permission layer at all. Read again on every
        // reload; see `spawn_graphql_rebuilder`.
        let graphql_names = load_graphql_names(&state.pool, &validator, true).await?;

        // An enum table's members are rows, not schema, so they are read here
        // rather than reflected, and again each time the schema is rebuilt:
        // a migration that adds a value notifies like one that adds a column.
        let graphql_enum_values = read_enum_values(
            &state.pool,
            &*state.schema_cache.read().await,
            &graphql_names,
        )
        .await;

        // How often a live query re-reads itself with nothing having
        // notified it. The notifications do the work; this is the floor
        // under what a trigger cannot see -- a view, an embedded row on a
        // table with no trigger, a predicate written against the clock.
        let subscription_refresh_seconds = std::env::var("PGRST_SUBSCRIPTION_REFRESH")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(30);

        let mut graphql_config = SchemaConfig::default();
        // A subscription is a WebSocket, so a host that cannot hold one
        // does not advertise a `Subscription` root it cannot serve.
        graphql_config.enable_subscriptions = host.websockets;
        graphql_config.subscription_refresh_seconds = subscription_refresh_seconds;
        graphql_config.max_rows = config.db_max_rows;
        graphql_config.enable_federation = config.graphql_federation;
        graphql_config.type_prefix = config.graphql_type_prefix.clone();
        // The GraphQL schema was built for `public` whatever the server
        // was told to expose, so a table in any other schema of
        // `PGRST_DB_SCHEMAS` was reachable over REST and invisible over
        // GraphQL.
        graphql_config.exposed_schemas = config.db_schemas.clone();
        graphql_config.enum_values = graphql_enum_values;
        graphql_config.names = graphql_names;
        graphql_config.tracked_only = graphql_tracked_only();
        if graphql_config.tracked_only {
            info!("GraphQL serves only the tables the metadata names ({TRACKED_ONLY_VAR})");
        }
        // After `init`, which `start` above ran: an extension is asked for
        // what it read there.
        for plugin in &graphql_plugins {
            if let Some(extension) = plugin.graphql() {
                info!("GraphQL schema extended by plugin \"{}\"", plugin.name());
                graphql_config.extensions.push(extension);
            }
        }
        // A schema that cannot be built is a reason to serve without GraphQL,
        // not a reason to exit. The REST surface, the admin UI and the health
        // endpoint do not depend on it, and taking the process down with it
        // turns one unrepresentable table into a server that will not start.
        // The endpoint is mounted all the same, answering that there is no
        // schema, so the reload after a migration that fixes the table brings
        // GraphQL up without a restart.
        let graphql_state = match GraphQLState::new(
            state.pool.clone(),
            schema_cache_arc.clone(),
            graphql_config.clone(),
        ) {
            Ok(graphql_state) => {
                let graphql_state = listening(graphql_state, &state);
                // Initialize subscription broker
                if !host.websockets {
                    info!("GraphQL subscriptions disabled: this host cannot hold a WebSocket");
                } else if let Err(e) = graphql_state.init_subscriptions().await {
                    tracing::warn!("Failed to initialize subscription broker: {}. Subscriptions may not work until triggers are created.", e);
                } else {
                    info!("GraphQL subscriptions enabled");
                }
                info!("GraphQL endpoint enabled at /api/graphql");
                Some(Arc::new(graphql_state))
            }
            Err(e) => {
                // Unless it is a plugin's field that cannot be added. That is
                // not a table a migration will fix: it is how the server was
                // put together, it will fail the same way on every reload,
                // and serving without GraphQL would hide it until someone
                // asked why the endpoint has no schema. Told apart by building
                // once more without the plugins' fields.
                if !graphql_config.extensions.is_empty() {
                    let mut plain = graphql_config.clone();
                    plain.extensions = Default::default();
                    if GraphQLState::new(state.pool.clone(), schema_cache_arc.clone(), plain)
                        .is_ok()
                    {
                        anyhow::bail!(
                            "the GraphQL schema cannot be built with the fields plugins add \
                             to it: {e}"
                        );
                    }
                }
                tracing::error!(
                    "GraphQL schema could not be built, serving without it: {}",
                    e
                );
                None
            }
        };
        {
            // The schema in use, replaced whole when the database's changes.
            // A request takes the current one once and keeps it, so an
            // operation is never answered half from one schema and half from
            // the next.
            let current = Arc::new(std::sync::RwLock::new(graphql_state));
            // Bumped when a reload brings a metadata document that differs
            // from the one in use, once the schema built from it is serving.
            // A subscription is a query read again and again from the schema
            // it started on, so without this one opened before a permission
            // was taken away would go on being answered under it.
            let (metadata_changed, metadata_changes) = tokio::sync::watch::channel(0u64);
            spawn_graphql_rebuilder(
                state.clone(),
                current.clone(),
                graphql_config,
                validator.clone(),
                schema_reloads,
                metadata_changed,
            );

            // Combined state for GraphQL routes (includes JWT config for auth)
            #[derive(Clone)]
            struct GraphQLAppState {
                gql_state: Arc<std::sync::RwLock<Option<Arc<GraphQLState>>>>,
                /// REST's state, for the JWT configuration and the cache of
                /// verified tokens: one token is verified once, whichever
                /// surface it is presented to.
                rest: Arc<AppState>,
                hasura_auth: postrust_auth::HasuraAuthConfig,
                /// REST's configuration, shared by every operation's context:
                /// a GraphQL transaction is set up from it as a REST one is.
                /// One copy for the server's life, since the configuration is
                /// read once at start-up and never changes under it.
                config: Arc<postrust_core::AppConfig>,
                /// Changes when the metadata document does; see where it is
                /// made. A stream started before a change ends at it.
                metadata_changes: tokio::sync::watch::Receiver<u64>,
                /// Makes the calls a permission's `validate_input` asks for.
                validator: Arc<crate::validate::HttpValidator>,
                /// Asked who a caller is, where one is configured. Tokens are
                /// then not read here at all.
                auth_hook: Option<Arc<crate::auth_hook::AuthHook>>,
                /// Whether a role other than an administrator may run only
                /// what the metadata's allowlist names.
                allowlist_enforced: bool,
            }

            impl GraphQLAppState {
                /// The GraphQL state to answer this operation from, if there
                /// is one yet.
                fn gql(&self) -> Option<Arc<GraphQLState>> {
                    self.gql_state
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                }
            }

            // Two settings that do not do what they look like they do.
            if let Some(role) = &config.hasura_unauthorized_role {
                if config.hasura_admin_secret.is_none() {
                    tracing::warn!(
                        "PGRST_HASURA_UNAUTHORIZED_ROLE is \"{}\" and has no effect, because \
                         no admin secret is set (PGRST_HASURA_ADMIN_SECRET)",
                        role
                    );
                } else if role == postrust_auth::hasura::ADMIN_ROLE {
                    tracing::warn!(
                        "PGRST_HASURA_UNAUTHORIZED_ROLE is \"admin\", so GraphQL answers a \
                         request with no credentials as an administrator"
                    );
                }
            }

            let graphql_app_state = GraphQLAppState {
                gql_state: current,
                rest: state.clone(),
                hasura_auth: postrust_auth::HasuraAuthConfig {
                    admin_secret: config.hasura_admin_secret.clone(),
                    unauthorized_role: config.hasura_unauthorized_role.clone(),
                },
                config: Arc::new(state.config.clone()),
                metadata_changes,
                validator: validator.clone(),
                auth_hook: crate::auth_hook::AuthHook::from_config(&config)
                    .map_err(|e| anyhow::anyhow!(e))?
                    .map(Arc::new),
                allowlist_enforced: graphql_allowlist_enforced(),
            };
            if graphql_app_state.allowlist_enforced {
                let listed = graphql_app_state
                    .gql()
                    .map_or(0, |gql| gql.config.names.allowlist().len());
                tracing::info!(
                    "GraphQL runs only allowlisted operations for every role but admin \
                     ({listed} listed)"
                );
                if listed == 0 {
                    tracing::warn!(
                        "{ALLOWLIST_VAR} is set and the metadata lists no query, so only an \
                         administrator can run anything"
                    );
                }
            }
            if graphql_app_state.auth_hook.is_some() {
                tracing::info!(
                    "GraphQL callers are identified by the auth hook; tokens are not read \
                     on /v1/graphql"
                );
            }

            // Wrapper handler that creates context from request with proper auth
            /// A body that is a JSON *array* is a batch: several operations
            /// in one request, answered with an array of responses in the
            /// order they were sent. Each is its own operation with its own
            /// transaction -- batching is a way to save round trips, not a
            /// way to make several mutations atomic, which is what naming
            /// several root fields in one mutation is for.
            async fn handle_graphql(
                AxumState(app_state): AxumState<GraphQLAppState>,
                // Which of the three addresses this arrived at. The routes are
                // nested, so the request's own path is `/` by the time it gets
                // here and the original is the only thing that still says.
                axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
                observers: Option<axum::Extension<Observers>>,
                headers: HeaderMap,
                req: GqlRequest,
            ) -> (axum::http::StatusCode, HeaderMap, Json<serde_json::Value>) {
                // The status a refused write is answered with belongs to the
                // endpoint rather than to the refusal: `/v1alpha1/graphql`
                // reports it in the transport and `/v1/graphql` does not.
                let endpoint = match uri.path().starts_with("/v1alpha1/") {
                    true => postrust_graphql::hasura::Endpoint::Legacy,
                    false => postrust_graphql::hasura::Endpoint::Current,
                };
                let watch = || Watch::start(observers.as_deref(), Transport::GraphQl);
                match req.0 {
                    async_graphql::BatchRequest::Single(request) => {
                        let mut watch = watch();
                        let (body, set) =
                            one_graphql(app_state, headers, request, watch.as_mut()).await;
                        let status = axum::http::StatusCode::from_u16(
                            postrust_graphql::hasura::status_for(&body, endpoint),
                        )
                        .unwrap_or(axum::http::StatusCode::OK);
                        if let Some(watch) = watch {
                            watch.finish(Some(status.as_u16()), body.get("errors").is_some());
                        }
                        (status, set, Json(body))
                    }
                    async_graphql::BatchRequest::Batch(requests) => {
                        let mut answers = Vec::with_capacity(requests.len());
                        let mut set = HeaderMap::new();
                        for request in requests {
                            let mut watch = watch();
                            let (body, headers) = one_graphql(
                                app_state.clone(),
                                headers.clone(),
                                request,
                                watch.as_mut(),
                            )
                            .await;
                            if let Some(watch) = watch {
                                watch.finish(Some(200), body.get("errors").is_some());
                            }
                            answers.push(body);
                            for (name, value) in &headers {
                                set.append(name, value.clone());
                            }
                        }
                        // A batch is answered 200 whatever its parts say: the
                        // transport carried every one of them, and which of
                        // them failed is in the array.
                        (
                            axum::http::StatusCode::OK,
                            set,
                            Json(serde_json::Value::Array(answers)),
                        )
                    }
                }
            }

            /// Who is asking, settled once: per request over HTTP, and per
            /// connection over a WebSocket, where the token arrives in the
            /// `connection_init` payload rather than on every operation.
            #[derive(Clone)]
            struct GraphQLIdentity {
                auth_result: postrust_auth::AuthResult,
                hasura_role: Option<String>,
                session: std::collections::HashMap<String, String>,
                elevated: bool,
                headers: HeaderMap,
                /// The verified token's `exp`, in seconds since the epoch.
                ///
                /// Over HTTP the token is checked on every request, so this is
                /// already in the future. A WebSocket settles its identity
                /// once, at `connection_init`, and without this it kept the
                /// identity of a token long after it expired: new operations
                /// and open subscriptions alike.
                expires_at: Option<i64>,
            }

            /// What an observer is told of an identity.
            fn observed(identity: &GraphQLIdentity) -> Identity {
                Identity::from_graphql(
                    &identity.auth_result,
                    identity.hasura_role.as_deref(),
                    &identity.session,
                    identity.elevated,
                )
            }

            /// Whether an identity's token has expired. Checked to the second,
            /// as `postrust_auth` checks `exp`: valid up to and including it.
            fn expired(identity: &GraphQLIdentity) -> bool {
                identity.expires_at.is_some_and(|exp| unix_now() > exp)
            }

            /// What a client is told once its token has expired, worded as
            /// the refusal of a new connection is.
            const JWT_EXPIRED: &str = "JWT expired";

            /// What a stream is told when the metadata changed under it.
            /// Said whether or not the change touched this role: working that
            /// out would mean comparing two schemas per stream, and
            /// subscribing again costs a client one message.
            const PERMISSIONS_CHANGED: &str =
                "the permissions this operation started under have changed; subscribe again";

            /// An operation ready to run against the schema its role answers
            /// from, and the transaction its writes will share.
            struct PreparedOperation {
                schema: async_graphql::dynamic::Schema,
                request: async_graphql::Request,
                write: postrust_graphql::context::SharedWrite,
            }

            /// What [`postrust_auth::ensure_keys`] is to REST: keys from a
            /// JWKS URL fetched, if the token needs them, before the
            /// synchronous [`graphql_identity`] verifies it.
            async fn ensure_keys(app_state: &GraphQLAppState, headers: &HeaderMap) {
                postrust_auth::ensure_keys_for(
                    &postrust_engine::header_pairs(headers),
                    &app_state.rest.jwt_config,
                )
                .await;
            }

            /// What the auth hook says about the caller, where there is a
            /// hook and the admin secret has not already settled who it is.
            /// Asked before the synchronous [`graphql_identity`], which is
            /// handed the answer.
            async fn ask_hook(
                app_state: &GraphQLAppState,
                headers: &HeaderMap,
            ) -> Option<crate::auth_hook::Answer> {
                let hook = app_state.auth_hook.as_ref()?;
                let pairs: Vec<(&str, &str)> = headers
                    .iter()
                    .filter_map(|(name, value)| {
                        value.to_str().ok().map(|value| (name.as_str(), value))
                    })
                    .collect();
                // A caller offering the secret is this server's to answer,
                // right or wrong, and the hook is not told about it.
                match postrust_auth::hasura::from_admin_secret(&app_state.hasura_auth, &pairs) {
                    postrust_auth::SecretOutcome::Accepted(_)
                    | postrust_auth::SecretOutcome::Rejected => None,
                    _ => Some(hook.ask(headers).await),
                }
            }

            /// A refusal in Hasura's shape, with this code.
            fn refusal(message: &str, code: &str) -> serde_json::Value {
                let mut refusal = postrust_graphql::hasura::denied(message);
                if let Some(said) = refusal.pointer_mut("/errors/0/extensions/code") {
                    *said = code.into();
                }
                refusal
            }

            /// The caller's identity, or the Hasura-shaped body refusing it.
            fn graphql_identity(
                app_state: &GraphQLAppState,
                headers: HeaderMap,
                hooked: Option<crate::auth_hook::Answer>,
            ) -> Result<GraphQLIdentity, serde_json::Value> {
                let sent = postrust_engine::header_pairs(&headers);
                // Through the token cache where one is configured, as REST
                // authenticates.
                let jwt_config = &app_state.rest.jwt_config;
                let offered = postrust_auth::token_offered(&sent, jwt_config);
                let hook_in_force = app_state.auth_hook.is_some();
                let token = match &app_state.rest.jwt_cache {
                    // With a hook, the credentials are the hook's to read. A
                    // token this server could verify is not read beside it:
                    // two authorities, and the caller picks which to satisfy.
                    // Treated as a server with no secret treats one.
                    _ if hook_in_force => Err(postrust_auth::JwtError::SecretMissing.into()),
                    Some(cache) => cache.authenticate_request_with_outcome(&sent, jwt_config).0,
                    None => postrust_auth::authenticate_request(&sent, jwt_config),
                };
                // A token that was offered and verified. Not the same as
                // `token.is_ok()`, which is also true of the anonymous
                // fallback -- and an anonymous request is precisely the one
                // that has not been authenticated.
                let token_verified = offered && token.is_ok();
                // A token that was offered and is refused: REST answers each of
                // these 401. Without a secret there is nothing to verify
                // against, and the token is ignored as Hasura ignores it when
                // JWT mode is off -- a router forwarding `Authorization` to
                // every subgraph relies on that. With no token at all, and no
                // anonymous role, the request goes on as it always has.
                use postrust_auth::{AuthFailure, JwtError};
                let token_refusal = match &token {
                    Ok(_) | Err(AuthFailure::Jwt(JwtError::SecretMissing)) => None,
                    Err(_) if !offered => None,
                    // Verified, and naming no role, with no anonymous role to
                    // fall back to. Served as anyone, it would be served as a
                    // role nobody chose.
                    Err(AuthFailure::Jwt(JwtError::NoIdentity)) => Some(
                        postrust_graphql::hasura::missing_role_claim(&jwt_config.role_claim_key),
                    ),
                    // Verified, and its claims not what the Hasura JWT secret
                    // says they are: Hasura's words, and its code for each.
                    Err(AuthFailure::HasuraClaims(e)) => Some(refusal(&e.message, e.code)),
                    Err(e) => Some(postrust_graphql::hasura::invalid_jwt(&e.to_string())),
                };

                // The database role the transaction runs as. With no token
                // that verified, that is the configured anonymous role and
                // nothing else: there used to be a fallback to a role
                // literally named `anon`, which served a server that never
                // configured anonymous access as whatever role happened to
                // carry that name. REST refuses such a request; so does this,
                // once the admin secret has had its say below.
                let auth_result = match token {
                    Ok(auth) => Some(auth),
                    Err(e) => {
                        tracing::debug!("GraphQL auth failed: {}, using the anonymous role", e);
                        jwt_config
                            .anon_role
                            .as_deref()
                            .map(postrust_auth::AuthResult::anonymous)
                    }
                };
                let no_claims = std::collections::HashMap::new();
                let claims = auth_result.as_ref().map_or(&no_claims, |auth| &auth.claims);
                // The token's `exp`, for an identity taken from the token. Not
                // for one the admin secret or the unauthorized role settled
                // with a token beside it: that identity does not stop being
                // valid when the token does, and a WebSocket opened with the
                // secret was being closed at an expiry that was never its own.
                let token_expires_at = token_verified
                    .then(|| claims.get("exp").and_then(serde_json::Value::as_f64))
                    .flatten()
                    .map(|seconds| seconds as i64)
                    // As long as the token would be accepted anew.
                    .map(|exp| {
                        let slack = postrust_auth::expiry_slack(&sent, jwt_config);
                        exp.saturating_add(i64::try_from(slack).unwrap_or(i64::MAX))
                    });

                // Where the identity below came from, which decides whether it
                // expires with the token and how a missing database role is
                // refused.
                enum Settled {
                    Token,
                    HasuraAuth,
                    /// By the auth hook, until when it said, if it said.
                    Hook(Option<i64>),
                    Nothing,
                }

                // Whether a Hasura permission document is in force. While it
                // is, a caller with no Hasura role is granted nothing.
                let permissions_in_force = app_state
                    .gql()
                    .is_some_and(|gql| gql.config.names.has_permissions());

                // Who the caller is in Hasura's sense, which is a different
                // question from which database user the transaction runs as.
                // The secret goes first: a caller that tried to be an
                // administrator and got the secret wrong is refused rather
                // than asked for a token.
                let pairs: Vec<(&str, &str)> = headers
                    .iter()
                    .filter_map(|(name, value)| {
                        value.to_str().ok().map(|value| (name.as_str(), value))
                    })
                    .collect();

                let (hasura_role, session, elevated, settled) = match (
                    postrust_auth::hasura::from_admin_secret(&app_state.hasura_auth, &pairs[..]),
                    token_refusal,
                ) {
                    (postrust_auth::SecretOutcome::Accepted(identity), _) => (
                        Some(identity.role),
                        identity.session,
                        identity.elevated,
                        Settled::HasuraAuth,
                    ),
                    (postrust_auth::SecretOutcome::Rejected, _) => {
                        return Err(postrust_graphql::hasura::denied(
                            postrust_auth::hasura::SECRET_INVALID,
                        ));
                    }
                    // The secret settled nothing, so the token is refused
                    // -- and an administrator's secret beside it wins, as
                    // it does in Hasura.
                    (_, Some(refusal)) => return Err(refusal),
                    // A hook is configured, so nothing below is asked: not a
                    // token, and not the unauthorized role, which a hook that
                    // wants strangers served names itself. No answer at all
                    // means it was never asked, and that is refused rather
                    // than read as anything.
                    _ if hook_in_force => match hooked {
                        Some(crate::auth_hook::Answer::Identity {
                            role,
                            session,
                            expires_at,
                        }) => (Some(role), session, false, Settled::Hook(expires_at)),
                        Some(crate::auth_hook::Answer::Unauthorized) => {
                            return Err(postrust_graphql::hasura::denied(
                                "Authentication hook unauthorized this request",
                            ));
                        }
                        Some(crate::auth_hook::Answer::Failed) | None => {
                            return Err(postrust_graphql::hasura::unavailable(
                                "Invalid response from authorization hook",
                            ));
                        }
                    },
                    // Nothing settled by the secret. A verified token speaks
                    // next, and session variables come from its claims.
                    //
                    // One header is read here and only here: `X-Hasura-Role`,
                    // against the `x-hasura-allowed-roles` the token carries.
                    // That list is inside the signature, so it lets a caller
                    // choose among the identities it was issued and not add
                    // one. Every other `x-hasura-*` header is still ignored --
                    // on a server with no secret to gate them they would let
                    // any caller name its own identity.
                    _ if token_verified => {
                        match postrust_auth::hasura::role_for_token(claims, &pairs[..]) {
                            // A verified token naming no Hasura role, while
                            // a permission document is in force. The normal
                            // shape of a PostgREST token, and it used to be
                            // read as an administrator's -- every row of
                            // every tenant, writes included. Hasura refuses a
                            // token without its role claims, and so does this.
                            postrust_auth::hasura::TokenRole::Is(None) if permissions_in_force => {
                                return Err(postrust_graphql::hasura::missing_role_claim(
                                    "x-hasura-default-role",
                                ));
                            }
                            postrust_auth::hasura::TokenRole::Is(role) => (
                                role,
                                postrust_auth::hasura::session_from_claims(claims),
                                false,
                                Settled::Token,
                            ),
                            // Not allowed, and if that is because the list is
                            // not a list, that is what to say.
                            postrust_auth::hasura::TokenRole::NotAllowed => {
                                return Err(
                                    match postrust_auth::hasura::malformed_allowed_roles(claims) {
                                        Some(fault) => refusal(&fault, "jwt-invalid-claims"),
                                        None => postrust_graphql::hasura::denied(
                                            postrust_auth::hasura::ROLE_NOT_ALLOWED,
                                        ),
                                    },
                                );
                            }
                        }
                    }
                    // A secret is configured and nothing authenticated this
                    // request. Answering it as a stranger is a choice the
                    // deployment makes; refusing is the default.
                    _ if app_state.hasura_auth.is_configured() => {
                        match postrust_auth::hasura::unauthenticated(&app_state.hasura_auth) {
                            Some(identity) => (
                                Some(identity.role),
                                identity.session,
                                false,
                                Settled::HasuraAuth,
                            ),
                            None => {
                                return Err(postrust_graphql::hasura::denied(
                                    postrust_auth::hasura::SECRET_MISSING,
                                ));
                            }
                        }
                    }
                    // No Hasura auth configured at all: unchanged from before
                    // any of this existed.
                    _ => (
                        postrust_auth::hasura::role_from_claims(claims),
                        postrust_auth::hasura::session_from_claims(claims),
                        false,
                        // A verified token was settled by the arm above.
                        Settled::Nothing,
                    ),
                };
                let expires_at = match settled {
                    Settled::Token => token_expires_at,
                    Settled::Hook(until) => until,
                    Settled::HasuraAuth | Settled::Nothing => None,
                };

                // No token verified and no anonymous role configured: there
                // is no database role to run as. Nothing authenticated the
                // request at all, and REST answers 401 here. Hasura's auth did
                // settle it -- the admin secret, or the unauthorized role --
                // and the database role is still missing: Hasura runs an
                // administrator as its own connection's user, but a
                // transaction here is always set up with a role (the session's
                // `role` setting, and the role's own settings keyed by it), so
                // the request is refused saying which setting is missing
                // rather than being told it is anonymous.
                let Some(auth_result) = auth_result else {
                    return Err(match settled {
                        Settled::HasuraAuth | Settled::Hook(_) => {
                            postrust_graphql::hasura::no_database_role()
                        }
                        Settled::Token | Settled::Nothing => {
                            postrust_graphql::hasura::anonymous_disabled()
                        }
                    });
                };

                tracing::debug!(
                    "GraphQL request authenticated as role: {}",
                    auth_result.role
                );

                Ok(GraphQLIdentity {
                    auth_result,
                    hasura_role,
                    session,
                    elevated,
                    headers,
                    expires_at,
                })
            }

            /// Everything between knowing who is asking and running what they
            /// asked: the checks Hasura makes before reading the document, the
            /// schema the role answers from, and the context every resolver
            /// reads the identity from.
            fn prepare_operation(
                app_state: &GraphQLAppState,
                identity: &GraphQLIdentity,
                req: async_graphql::Request,
            ) -> Result<PreparedOperation, serde_json::Value> {
                // Rechecked here rather than trusted from when the identity
                // was settled: a WebSocket reuses one identity for every
                // operation on the connection.
                if expired(identity) {
                    return Err(postrust_graphql::hasura::invalid_jwt(JWT_EXPIRED));
                }
                let GraphQLIdentity {
                    auth_result,
                    hasura_role,
                    session,
                    elevated,
                    headers,
                    expires_at: _,
                } = identity.clone();
                let Some(gql) = app_state.gql() else {
                    return Err(postrust_graphql::hasura::unavailable(
                        "the GraphQL schema could not be built; see the server log",
                    ));
                };
                let pairs: Vec<(&str, &str)> = headers
                    .iter()
                    .filter_map(|(name, value)| {
                        value.to_str().ok().map(|value| (name.as_str(), value))
                    })
                    .collect();

                // A protocol neither server implements, which only one of
                // them says. See `hasura::persisted_query`.
                if postrust_graphql::hasura::persisted_query(&req) {
                    return Err(postrust_graphql::hasura::not_supported(
                        "PersistedQueryNotSupported",
                    ));
                }

                // Before the document is read for anything else, as in
                // Hasura: what is not listed is not validated, planned or
                // explained to the caller. An administrator is never held to
                // the list; a caller with no role is, since under enforcement
                // "no role" must not be the way around it. Asked of the
                // current metadata, so a reload changes the list.
                if app_state.allowlist_enforced
                    && hasura_role.as_deref() != Some(postrust_auth::hasura::ADMIN_ROLE)
                    && !gql
                        .config
                        .names
                        .allowlist()
                        .allows(hasura_role.as_deref(), &req.query)
                {
                    return Err(postrust_graphql::hasura::not_allowed());
                }

                // A header Hasura reads itself, before it reads the
                // document. `x-hasura-use-backend-only-permissions: random` is
                // not false, and treating it as false would send a
                // backend-only write down the path meant for everyone else on
                // a header the client thought it had set.
                if let Some(message) = postrust_auth::hasura::unreadable_boolean_header(&pairs[..])
                {
                    return Err(postrust_graphql::hasura::malformed(&message));
                }

                // Which schema answers. A permission is a statement about what
                // exists, so the role decides the shape of the API before it
                // decides anything about a row: a role the document does not
                // name has no schema at all, and is refused here rather than
                // being answered from someone else's.
                // So does the role its requests run as in the database, whose
                // own grants say which columns it may touch.
                let Some(schema) = gql.schema_for_caller(
                    hasura_role.as_deref(),
                    &auth_result.role,
                    postrust_auth::hasura::backend_only_requested(&pairs[..], elevated),
                ) else {
                    return Err(postrust_graphql::hasura::denied(&format!(
                        "role \"{}\" is not defined in the permissions",
                        hasura_role.as_deref().unwrap_or_default()
                    )));
                };

                // Create SchemaCacheRef from the static Arc<SchemaCache>
                //
                // The unreduced cache, deliberately. The schema above decides
                // what may be asked for; this is what a resolver looks a type
                // up in once something has been asked, and a superset can only
                // answer the same questions.
                let schema_cache_ref = postrust_core::schema_cache::SchemaCacheRef::from_static(
                    (*gql.schema_cache).clone(),
                );

                // Every write in this operation goes into one transaction, and
                // this is the half that decides its fate: a mutation naming
                // several root fields is all-or-nothing, so the second one
                // failing has to take the first one's rows with it. Nothing to
                // settle for a query, which never opens it.
                let write: postrust_graphql::context::SharedWrite = Arc::default();

                let gql_ctx = postrust_graphql::context::GraphQLContext::new(
                    gql.pool.clone(),
                    schema_cache_ref,
                    auth_result,
                )
                .with_session(session)
                .with_identity(hasura_role.clone(), elevated)
                .with_write(Arc::clone(&write))
                .with_config(Arc::clone(&app_state.config))
                .with_validator(app_state.validator.clone())
                .with_client_headers(Arc::new(
                    pairs
                        .iter()
                        .map(|(name, value)| (name.to_string(), value.to_string()))
                        .collect(),
                ));

                // A role may be told it cannot read the schema as data. Not a
                // permission on a table, so it is not settled by which schema
                // answers -- the schema is the thing being withheld.
                //
                // Not withheld from a caller holding the admin secret, whatever
                // role it then names. That is measured rather than assumed: a
                // v2.50.1 reference given `set_graphql_schema_introspection_
                // options` answers `__schema` for the named role when the
                // secret is sent beside the role header, and answers it from
                // that role's own restricted schema. Reading the schema is an
                // administrator's to do; the permissions still apply to it.
                let introspection_disabled_for = hasura_role
                    .as_deref()
                    .filter(|_| !elevated)
                    .filter(|role| gql.config.names.introspection_disabled(role));
                let prepared = postrust_graphql::hasura::prepare(
                    Some(&schema),
                    req,
                    introspection_disabled_for,
                );
                let request = match prepared {
                    Ok(request) => request,
                    // Refused before it ran: nothing was written, so there is
                    // nothing to settle.
                    Err((_, errors)) => {
                        let mut response = async_graphql::Response::new(async_graphql::Value::Null);
                        response.errors = errors;
                        return Err(postrust_graphql::hasura::envelope(response));
                    }
                };
                let request = request
                    .data(gql_ctx)
                    .data(gql.pool.clone())
                    .data(Arc::clone(&gql.broker));
                Ok(PreparedOperation {
                    schema,
                    request,
                    write,
                })
            }

            /// Settle an operation's writes before its answer goes out.
            async fn settle_write(
                write: &postrust_graphql::context::SharedWrite,
                response: &mut async_graphql::Response,
            ) {
                if let Some(tx) = write.lock().await.take() {
                    let settled = if response.errors.is_empty() {
                        tx.commit().await
                    } else {
                        tx.rollback().await
                    };
                    // A commit that fails is a mutation that did not happen,
                    // however well every statement in it went. Saying so is
                    // the whole point of running them together.
                    if let Err(e) = settled {
                        tracing::error!("GraphQL mutation could not be settled: {}", e);
                        response
                            .errors
                            .push(async_graphql::ServerError::new(e.to_string(), None));
                        response.data = async_graphql::Value::Null;
                    }
                }
            }

            /// One operation's answer, and the response headers its resolvers
            /// asked for (`Context::append_http_header`): a cookie an
            /// action's handler set, say. Only of an operation with no error,
            /// whose write was kept -- one that failed set nothing.
            async fn one_graphql(
                app_state: GraphQLAppState,
                headers: HeaderMap,
                req: async_graphql::Request,
                mut watch: Option<&mut Watch>,
            ) -> (serde_json::Value, HeaderMap) {
                if let Some(watch) = &mut watch {
                    watch.graphql(&req);
                }
                ensure_keys(&app_state, &headers).await;
                let hooked = ask_hook(&app_state, &headers).await;
                let identity = match graphql_identity(&app_state, headers, hooked) {
                    Ok(identity) => identity,
                    Err(refusal) => return (refusal, HeaderMap::new()),
                };
                if let Some(watch) = watch {
                    watch.identified(observed(&identity));
                    if let Err(refusal) = watch.admit() {
                        return (refusal.graphql(), HeaderMap::new());
                    }
                }
                let PreparedOperation {
                    schema,
                    request,
                    write,
                } = match prepare_operation(&app_state, &identity, req) {
                    Ok(operation) => operation,
                    Err(refusal) => return (refusal, HeaderMap::new()),
                };
                // One span for the operation, beneath the request's, named by
                // the operation as the GraphQL conventions have it. A span
                // and not async-graphql's OpenTelemetry extension: that is
                // built against opentelemetry 0.27, and this against 0.33.
                use tracing::Instrument as _;
                let span = tracing::debug_span!(
                    "graphql",
                    "graphql.operation.name" = request.operation_name.as_deref(),
                );
                let mut response = schema.execute(request).instrument(span).await;
                settle_write(&write, &mut response).await;
                let set = match response.errors.is_empty() {
                    true => std::mem::take(&mut response.http_headers),
                    false => HeaderMap::new(),
                };
                (postrust_graphql::hasura::envelope(response), set)
            }

            /// A Hasura-shaped body as the response a WebSocket carries, so a
            /// subscription is refused, and its errors read, exactly as the
            /// same operation over HTTP would be.
            fn hasura_response(body: serde_json::Value) -> async_graphql::Response {
                let data = body
                    .get("data")
                    .cloned()
                    .and_then(|data| async_graphql::Value::from_json(data).ok())
                    .unwrap_or(async_graphql::Value::Null);
                let mut response = async_graphql::Response::new(data);
                for error in body
                    .get("errors")
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let message = error
                        .get("message")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    let mut server_error = async_graphql::ServerError::new(message, None);
                    if let Some(fields) = error
                        .get("extensions")
                        .and_then(serde_json::Value::as_object)
                    {
                        let mut extensions = async_graphql::ErrorExtensionValues::default();
                        for (name, value) in fields {
                            if let Ok(value) = async_graphql::Value::from_json(value.clone()) {
                                extensions.set(name, value);
                            }
                        }
                        server_error.extensions = Some(extensions);
                    }
                    response.errors.push(server_error);
                }
                response
            }

            /// The headers a WebSocket connection is authenticated with: the
            /// upgrade request's, overlaid with those the `connection_init`
            /// payload carries. A browser cannot set headers on a WebSocket,
            /// so a client puts `Authorization` in the payload -- Hasura's own
            /// clients under `headers`, others at the top level.
            fn connection_headers(
                mut headers: HeaderMap,
                payload: &serde_json::Value,
            ) -> HeaderMap {
                let nested = payload
                    .get("headers")
                    .and_then(serde_json::Value::as_object);
                for fields in [payload.as_object(), nested].into_iter().flatten() {
                    for (name, value) in fields {
                        let Some(value) = value.as_str() else {
                            continue;
                        };
                        if let (Ok(name), Ok(value)) = (
                            axum::http::HeaderName::from_bytes(name.as_bytes()),
                            axum::http::HeaderValue::from_str(value),
                        ) {
                            headers.insert(name, value);
                        }
                    }
                }
                headers
            }

            /// Whether a page of another origin is opening this WebSocket with
            /// the token in the browser's cookie.
            ///
            /// A browser applies CORS to neither the opening of a WebSocket
            /// nor to what is read from it, and sends the cookie along, so
            /// any site a signed-in user visits could read as them. Hasura
            /// refuses an origin outside its CORS list, and with no list
            /// allows any. This one refuses without a list too: a browser
            /// would not give such a page the answer to an HTTP request made
            /// with the cookie either.
            fn cookie_from_elsewhere(headers: &HeaderMap, state: &AppState) -> bool {
                use axum::http::header::{COOKIE, HOST, ORIGIN};
                // Not a browser, or not one that would say.
                let Some(origin) = headers.get(ORIGIN) else {
                    return false;
                };
                let cookies: Vec<(&str, &[u8])> = headers
                    .get_all(COOKIE)
                    .iter()
                    .map(|value| ("cookie", value.as_bytes()))
                    .collect();
                if !state.jwt_config.reads_cookies()
                    || !postrust_auth::token_offered(&cookies, &state.jwt_config)
                {
                    return false;
                }
                let origin = origin.to_str().unwrap_or_default();
                let own = origin
                    .split_once("://")
                    .zip(headers.get(HOST).and_then(|host| host.to_str().ok()))
                    .is_some_and(|((_, authority), host)| authority.eq_ignore_ascii_case(host));
                let listed = state
                    .config
                    .server_cors_origins
                    .iter()
                    .any(|allowed| allowed == origin);
                !own && !listed
            }

            /// Runs every WebSocket operation -- query, mutation or
            /// subscription -- as the identity its connection was initialised
            /// with, through the same preparation an HTTP request gets.
            #[derive(Clone)]
            struct WebSocketExecutor(GraphQLAppState, Option<Observers>);

            impl async_graphql::Executor for WebSocketExecutor {
                async fn execute(
                    &self,
                    request: async_graphql::Request,
                ) -> async_graphql::Response {
                    use async_graphql::futures_util::StreamExt;
                    // Not reached over a WebSocket, which runs everything as a
                    // stream; answered from the stream so the two cannot differ.
                    self.execute_stream(request, None)
                        .next()
                        .await
                        .unwrap_or_else(|| async_graphql::Response::new(async_graphql::Value::Null))
                }

                fn execute_stream(
                    &self,
                    request: async_graphql::Request,
                    session_data: Option<Arc<async_graphql::Data>>,
                ) -> async_graphql::futures_util::stream::BoxStream<'static, async_graphql::Response>
                {
                    use async_graphql::futures_util::{stream, StreamExt};
                    let mut watch = Watch::start(self.1.as_ref(), Transport::GraphQlWebSocket);
                    if let Some(watch) = &mut watch {
                        watch.graphql(&request);
                    }
                    let identity = session_data
                        .as_deref()
                        .and_then(|data| data.get(&std::any::TypeId::of::<GraphQLIdentity>()))
                        .and_then(|identity| identity.downcast_ref::<GraphQLIdentity>())
                        .cloned();
                    // `connection_init` refuses a connection it cannot
                    // identify, so an operation without an identity is one the
                    // protocol let through before initialising. Refused rather
                    // than run as nobody in particular.
                    let Some(identity) = identity else {
                        if let Some(watch) = watch {
                            watch.finish(None, true);
                        }
                        let refusal =
                            postrust_graphql::hasura::denied("the connection was not initialised");
                        return stream::once(async move { hasura_response(refusal) }).boxed();
                    };
                    if let Some(watch) = &mut watch {
                        watch.identified(observed(&identity));
                    }
                    if let Some(Err(refusal)) = watch.as_mut().map(Watch::admit) {
                        if let Some(watch) = watch {
                            watch.finish(None, true);
                        }
                        let refusal = refusal.graphql();
                        return stream::once(async move { hasura_response(refusal) }).boxed();
                    }
                    let expires_at = identity.expires_at;
                    // Marked as seen before the schema is taken, so a change
                    // landing between the two ends this stream rather than
                    // slipping past it.
                    let mut superseded = self.0.metadata_changes.clone();
                    superseded.borrow_and_update();
                    match prepare_operation(&self.0, &identity, request) {
                        Err(refusal) => {
                            if let Some(watch) = watch {
                                watch.finish(None, true);
                            }
                            stream::once(async move { hasura_response(refusal) }).boxed()
                        }
                        Ok(PreparedOperation {
                            schema,
                            request,
                            write,
                        }) => {
                            let responses = async_graphql::Executor::execute_stream(
                                &schema,
                                request,
                                session_data,
                            )
                            .then(move |mut response| {
                                let write = Arc::clone(&write);
                                // With the first answer, which is a query's
                                // or a mutation's only one.
                                let watch = watch.take();
                                async move {
                                    settle_write(&write, &mut response).await;
                                    if let Some(watch) = watch {
                                        watch.finish(None, !response.errors.is_empty());
                                    }
                                    hasura_response(postrust_graphql::hasura::envelope(response))
                                }
                            });
                            // A subscription outlives the token it started
                            // under, and the permissions too. It stops when
                            // the token expires or the metadata changes, with
                            // one last message saying why, rather than pushing
                            // rows to an identity that is no longer valid or
                            // under a rule that no longer stands. A client
                            // that subscribes again is answered from the
                            // schema now in use.
                            let deadline = expires_at.map(|exp| {
                                Box::pin(tokio::time::sleep(until_expired(exp, unix_now())))
                            });
                            stream::unfold(
                                (responses.boxed(), deadline, superseded, false),
                                |(mut responses, mut deadline, mut superseded, over)| async move {
                                    if over {
                                        return None;
                                    }
                                    let expired = async {
                                        match deadline.as_mut() {
                                            Some(deadline) => deadline.await,
                                            None => std::future::pending().await,
                                        }
                                    };
                                    let changed = async {
                                        // A sender that is gone will never
                                        // announce a change.
                                        if superseded.changed().await.is_err() {
                                            std::future::pending::<()>().await;
                                        }
                                    };
                                    let last = tokio::select! {
                                        // The endings first: when a row and an
                                        // ending are both ready, the row is not sent.
                                        biased;
                                        _ = expired => Some(hasura_response(
                                            postrust_graphql::hasura::invalid_jwt(JWT_EXPIRED),
                                        )),
                                        _ = changed => Some(hasura_response(
                                            postrust_graphql::hasura::denied(PERMISSIONS_CHANGED),
                                        )),
                                        next = responses.next() => match next {
                                            Some(response) => {
                                                return Some((
                                                    response,
                                                    (responses, deadline, superseded, false),
                                                ))
                                            }
                                            None => None,
                                        },
                                    };
                                    last.map(|last| (last, (responses, deadline, superseded, true)))
                                },
                            )
                            .boxed()
                        }
                    }
                }
            }

            /// GraphQL over a WebSocket, authenticated as HTTP is. The
            /// identity is settled once, from `connection_init`, and a
            /// connection that would have been refused over HTTP -- a wrong
            /// admin secret, a role the token does not allow -- is refused
            /// there rather than served as the anonymous role.
            async fn graphql_ws(
                AxumState(app_state): AxumState<GraphQLAppState>,
                protocol: async_graphql_axum::GraphQLProtocol,
                observers: Option<axum::Extension<Observers>>,
                headers: HeaderMap,
                ws: axum::extract::ws::WebSocketUpgrade,
            ) -> axum::response::Response {
                if cookie_from_elsewhere(&headers, &app_state.rest) {
                    return (
                        axum::http::StatusCode::FORBIDDEN,
                        "the token is in a cookie and the origin is not one of \
                         PGRST_SERVER_CORS_ORIGINS",
                    )
                        .into_response();
                }
                ws.protocols(async_graphql::http::ALL_WEBSOCKET_PROTOCOLS)
                    .on_upgrade(move |socket| async move {
                        use async_graphql::futures_util::{SinkExt, StreamExt};
                        use axum::extract::ws::{CloseFrame, Message};

                        let init_state = app_state.clone();
                        let (mut socket_sink, socket_stream) = socket.split();
                        // The protocol writes through a channel rather than
                        // to the socket, so that this task keeps the socket's
                        // sink and can close it when the token expires.
                        let (outgoing, mut to_send) = tokio::sync::mpsc::channel::<Message>(16);
                        let sink = async_graphql::futures_util::sink::unfold(
                            outgoing,
                            |outgoing, message: Message| async move {
                                outgoing.send(message).await.map(|()| outgoing)
                            },
                        );
                        let (expiry_known, expiry) = tokio::sync::oneshot::channel::<i64>();

                        let protocol_served = async_graphql_axum::GraphQLWebSocket::new_with_pair(
                            sink,
                            socket_stream,
                            WebSocketExecutor(app_state, observers.map(|o| o.0)),
                            protocol,
                        )
                        .on_connection_init(move |payload| async move {
                            let headers = connection_headers(headers, &payload);
                            ensure_keys(&init_state, &headers).await;
                            let hooked = ask_hook(&init_state, &headers).await;
                            match graphql_identity(&init_state, headers, hooked) {
                                Ok(identity) => {
                                    if let Some(exp) = identity.expires_at {
                                        let _ = expiry_known.send(exp);
                                    }
                                    let mut data = async_graphql::Data::default();
                                    data.insert(identity);
                                    Ok(data)
                                }
                                Err(refusal) => Err(async_graphql::Error::new(
                                    refusal
                                        .pointer("/errors/0/message")
                                        .and_then(serde_json::Value::as_str)
                                        .unwrap_or("connection refused"),
                                )),
                            }
                        })
                        .serve();

                        // The connection lives no longer than the token it was
                        // opened with. Hasura closes it at expiry; so does this.
                        let expired = {
                            // Ends when the channel is closed and empty, or
                            // as soon as a write to the socket fails.
                            let forwarded = async {
                                while let Some(message) = to_send.recv().await {
                                    if socket_sink.send(message).await.is_err() {
                                        break;
                                    }
                                }
                            };
                            // The protocol and the forwarding, ended together.
                            // A protocol that finishes first leaves what it
                            // queued to be written out. Forwarding that
                            // finishes first ends the protocol with it: the
                            // channel is only closed once the protocol is done,
                            // so that is a socket that cannot be written to,
                            // and the protocol, its channel never drained
                            // again, would wait in a full `send` for ever and
                            // hold the connection's task with it.
                            let served = async {
                                let protocol_served = protocol_served;
                                tokio::pin!(protocol_served);
                                tokio::pin!(forwarded);
                                tokio::select! {
                                    _ = &mut protocol_served => forwarded.await,
                                    _ = &mut forwarded => {}
                                }
                            };
                            // A moment past expiry rather than at it. An open
                            // subscription's own deadline is the same second,
                            // and the last message it sends -- the one saying
                            // the token expired -- would otherwise race the
                            // close frame and usually lose.
                            let token_expires = async {
                                match expiry.await {
                                    Ok(exp) => {
                                        tokio::time::sleep(
                                            until_expired(exp, unix_now())
                                                + std::time::Duration::from_secs(1),
                                        )
                                        .await
                                    }
                                    // No `exp`, or never initialised: nothing to
                                    // wait for.
                                    Err(_) => std::future::pending().await,
                                }
                            };
                            tokio::select! {
                                _ = served => false,
                                _ = token_expires => true,
                            }
                        };
                        if expired {
                            // Whatever was already queued goes out ahead of
                            // the close frame. Only what is there now: the
                            // protocol has stopped, so nothing more is coming.
                            while let Ok(message) = to_send.try_recv() {
                                if socket_sink.send(message).await.is_err() {
                                    break;
                                }
                            }
                            let _ = socket_sink
                                .send(Message::Close(Some(CloseFrame {
                                    code: 4401,
                                    reason: format!("Could not verify JWT: {JWT_EXPIRED}").into(),
                                })))
                                .await;
                        }
                    })
            }

            // Add GraphQL routes with WebSocket support for subscriptions
            let graphql_router = Router::new()
                .route("/", post(handle_graphql))
                .route("/", get(postrust_graphql::handler::graphql_playground))
                .with_state(graphql_app_state.clone());

            // The same state as HTTP, because a WebSocket is authenticated the
            // same way: `postrust_graphql::handler::graphql_ws_handler` carries
            // no caller identity, so every subscription it served ran without
            // a role, a session or claims.
            let ws_router = Router::new()
                .route("/ws", get(graphql_ws))
                .with_state(graphql_app_state);

            let graphql_app = match host.websockets {
                true => graphql_router.merge(ws_router),
                false => graphql_router,
            };
            // `/v1/graphql` is where a Hasura client sends its queries, and it is
            // the only address most of them can be told about: the endpoint is
            // baked into generated clients and codegen configs. `/api/graphql`
            // keeps working for anything already pointed at it, and
            // `/v1alpha1/graphql` is the address Hasura served before `/v1`
            // and still answers on -- a client old enough to have been
            // pointed there is exactly the one that cannot be repointed.
            app = app
                .nest("/v1/graphql", graphql_app.clone())
                .nest("/v1alpha1/graphql", graphql_app.clone())
                .nest("/api/graphql", graphql_app);
        }
    }

    // PostgREST compatibility mode: also serve the REST surface at the root so
    // canonical PostgREST paths (`/rpc/<name>`, `/<table>`) work in addition to
    // the `/api`-prefixed paths. Explicit routes (`/`, `/_`, `/admin`, `/api`,
    // and whatever was given to `Builder::nest`) still take precedence; only
    // otherwise-unmatched paths hit this fallback.
    if config.compat_mode {
        app = app.fallback(handle_request);
        info!("PostgREST compatibility mode enabled: REST surface also served at /");

        // Key ordering is fixed when the binary is compiled, so asking for
        // compatibility at runtime cannot turn it on. Say so, rather than
        // leaving someone to discover the difference by diffing responses.
        if !cfg!(feature = "compat-key-order") {
            tracing::warn!(
                "compatibility mode: except in a plain read, object keys will be returned \
                 in alphabetical order, not in select order as PostgREST returns them. Build with \
                 --features compat-key-order to match, at a cost of up to 15% throughput \
                 on wide rows."
            );
        }
    }

    // Add root info endpoint.
    //
    // Not in compatibility mode: there `/` is part of the API surface -- it is
    // where PostgREST serves the schema description, and where it reports an
    // `Accept-Profile` naming a schema that is not exposed. A directory of
    // this server's own endpoints in its place answers a different question
    // from the one asked.
    if !config.compat_mode {
        app = app.route(
            "/",
            axum::routing::get(|| async {
                Json(serde_json::json!({
                    "name": "postrust",
                    "version": env!("CARGO_PKG_VERSION"),
                    "api": "/api",
                    "custom": "/_",
                    "health": "/_/health",
                    "admin": "/admin",
                    "docs": "/admin/swagger"
                }))
            }),
        );
    }

    // An empty list is "any origin", which is the default and what
    // `PGRST_SERVER_CORS_ORIGINS="*"` asks for. Anything that is not a valid
    // header value is dropped with a warning rather than quietly widening the
    // policy back to `*` -- a typo in an origin should cost that origin, not
    // the restriction.
    let allow_origin = if config.server_cors_origins.is_empty() {
        AllowOrigin::any()
    } else {
        let origins: Vec<HeaderValue> = config
            .server_cors_origins
            .iter()
            .filter_map(|o| match HeaderValue::from_str(o) {
                Ok(v) => Some(v),
                Err(_) => {
                    tracing::warn!("Ignoring CORS origin {:?}: not a valid header value", o);
                    None
                }
            })
            .collect();
        info!("CORS restricted to {} origin(s)", origins.len());
        AllowOrigin::list(origins)
    };

    // Apply CORS and state
    let app = app
        .layer(
            CorsLayer::new()
                .allow_origin(allow_origin)
                .allow_methods([
                    Method::GET,
                    Method::POST,
                    Method::PUT,
                    Method::PATCH,
                    Method::DELETE,
                    Method::OPTIONS,
                    Method::HEAD,
                ])
                .allow_headers(CorsAny)
                .expose_headers(CorsAny),
        )
        // For the routes whose handlers take a body *extractor* -- GraphQL,
        // the admin surface -- which is what this layer reaches. The REST
        // handler takes the whole `Request` and reads the body itself, so it
        // applies `max_body_size` directly; see `postrust_engine::handle`.
        .layer(DefaultBodyLimit::max(config.max_body_size))
        // Outermost, so it runs before the CORS layer -- which answers every
        // OPTIONS itself and never calls what it wraps, so nothing downstream
        // of it can say what a resource allows.
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            app::options_allow,
        ))
        // Outermost of all, so the request span covers everything above --
        // an OPTIONS answered by `options_allow`, a preflight answered by
        // CORS -- and every response, whoever made it, carries the request
        // id. A `Router::layer`, so the router has matched the route before
        // this runs and `MatchedPath` is there to name the span's
        // `http.route`. See `crate::telemetry`.
        .layer(crate::telemetry::RequestTraceLayer)
        .with_state(state.clone());

    Ok(App { router: app, state })
}

/// The GraphQL metadata document, from wherever the environment says it is.
///
/// `PGRST_GRAPHQL_HASURA_METADATA` where that is set, and otherwise
/// `PGRST_GRAPHQL_METADATA` -- or `PGRST_GRAPHQL_NAMES`, which is what it was
/// called when names were all it held, and which a deployment already setting
/// it should not have to change. With none of them, no names and no
/// permission layer.
///
/// An error is a document that was asked for and cannot be used, and is never
/// answered by going without: serving the derived names instead would answer
/// every request under a name the client does not send, and serving without
/// the permissions would answer with rows a rule was written to withhold. At
/// start-up that stops the server; on a reload the caller keeps the document
/// it has.
///
/// `announce` logs what was read, which is wanted once and not on every
/// reload.
#[cfg(feature = "graphql")]
async fn load_graphql_names(
    pool: &sqlx::PgPool,
    validator: &crate::validate::HttpValidator,
    announce: bool,
) -> Result<postrust_graphql::names::NameOverrides> {
    let found = match graphql_metadata_document(pool, announce).await? {
        Some(found) => Some(found),
        None => ["PGRST_GRAPHQL_METADATA", "PGRST_GRAPHQL_NAMES"]
            .into_iter()
            .find_map(|name| std::env::var(name).ok().map(|value| (name, value))),
    };
    let Some((var, value)) = found else {
        if graphql_tracked_only() {
            anyhow::bail!(
                "{TRACKED_ONLY_VAR} is set and there is no metadata to say which tables                  are tracked; set PGRST_GRAPHQL_METADATA or {HASURA_METADATA_VAR}"
            );
        }
        return Ok(postrust_graphql::names::NameOverrides::default());
    };
    let names = postrust_graphql::names::NameOverrides::parse(&value)
        .map_err(|e| anyhow::anyhow!("{var}: {e}"))?;
    // A document that names no table would serve nothing to anyone, which is
    // more likely a document that was emptied by mistake than one meant.
    if graphql_tracked_only() && names.tracks_nothing() {
        anyhow::bail!(
            "{var}: {TRACKED_ONLY_VAR} is set and the document names no table, so nothing              would be served"
        );
    }
    crate::validate::check_document(&names, validator)
        .map_err(|e| anyhow::anyhow!("{var}: {e}"))?;
    if !announce {
        return Ok(names);
    }

    if !names.is_empty() {
        info!("GraphQL names given for {} tables", names.len());
    }
    if names.placed_functions() > 0 {
        info!(
            "GraphQL roots given for {} functions",
            names.placed_functions()
        );
    }
    if names.has_permissions() {
        info!(
            "GraphQL permissions given for {} roles, {} grants",
            names.roles().len(),
            names.granted()
        );
        if names.roles().contains(&postrust_auth::hasura::ADMIN_ROLE) {
            tracing::warn!(
                "{var}: the permissions given to the role \"admin\" are not \
                 applied: a caller speaking as it is an administrator, \
                 whatever the document says. Rename the role to restrict it"
            );
        }
    }
    Ok(names)
}

/// Serve an administrator only the tables the metadata names, as Hasura
/// serves only what it tracks.
#[cfg(feature = "graphql")]
const TRACKED_ONLY_VAR: &str = "PGRST_GRAPHQL_TRACKED_ONLY";

/// Whether `PGRST_GRAPHQL_TRACKED_ONLY` asks for that. Anything but a plain
/// yes is no, as for the other boolean settings.
#[cfg(feature = "graphql")]
fn graphql_tracked_only() -> bool {
    std::env::var(TRACKED_ONLY_VAR)
        .map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "1"))
        .unwrap_or(false)
}

/// Hold every role but an administrator to the metadata's allowlist. Hasura's
/// `HASURA_GRAPHQL_ENABLE_ALLOWLIST`, which is read too.
#[cfg(feature = "graphql")]
const ALLOWLIST_VAR: &str = "PGRST_GRAPHQL_ENABLE_ALLOWLIST";

/// Whether either spelling asks for that; ours wins where both are set.
/// Anything but a plain yes is no, as for the other boolean settings.
#[cfg(feature = "graphql")]
fn graphql_allowlist_enforced() -> bool {
    [ALLOWLIST_VAR, "HASURA_GRAPHQL_ENABLE_ALLOWLIST"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok())
        .is_some_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "1"))
}

/// Hasura's own metadata, read where it is and translated into the document
/// `PGRST_GRAPHQL_METADATA` would have held.
#[cfg(feature = "graphql")]
const HASURA_METADATA_VAR: &str = "PGRST_GRAPHQL_HASURA_METADATA";

/// Refuse metadata this server would enforce less of than Hasura did.
#[cfg(feature = "hasura-metadata")]
const HASURA_METADATA_STRICT_VAR: &str = "PGRST_GRAPHQL_HASURA_METADATA_STRICT";

/// Whether `PGRST_GRAPHQL_HASURA_METADATA_STRICT` asks for that. Anything but
/// a plain yes is no, as for the other boolean settings.
#[cfg(feature = "hasura-metadata")]
fn hasura_metadata_strict() -> bool {
    std::env::var(HASURA_METADATA_STRICT_VAR)
        .map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "1"))
        .unwrap_or(false)
}

/// The document from `PGRST_GRAPHQL_HASURA_METADATA`, as the variable's name
/// and the JSON it stands for, or `None` when the variable is not set.
///
/// The value is a path -- to an export, or to a metadata directory as the
/// Hasura CLI lays one out -- or the word `database`, for the row Hasura keeps
/// in `hdb_catalog.hdb_metadata` of the database this server is connected to.
///
/// Everything that could go wrong here stops the start rather than falling
/// back to no document, because no document means no permission layer:
/// metadata that cannot be read, a build without the feature that reads it,
/// and the variable set beside `PGRST_GRAPHQL_METADATA`, where which of the
/// two decides what a role may see would otherwise be an accident of order.
#[cfg(feature = "graphql")]
async fn graphql_metadata_document(
    pool: &sqlx::PgPool,
    announce: bool,
) -> Result<Option<(&'static str, String)>> {
    let Ok(value) = std::env::var(HASURA_METADATA_VAR) else {
        return Ok(None);
    };
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    if let Some(other) = ["PGRST_GRAPHQL_METADATA", "PGRST_GRAPHQL_NAMES"]
        .into_iter()
        .find(|name| std::env::var(name).is_ok())
    {
        anyhow::bail!(
            "{HASURA_METADATA_VAR} and {other} are both set; each says what a role may \
             see, so set one"
        );
    }

    #[cfg(not(feature = "hasura-metadata"))]
    {
        let _ = (pool, announce);
        anyhow::bail!(
            "{HASURA_METADATA_VAR} is set, and this build cannot read Hasura metadata: \
             it was compiled without the `hasura-metadata` feature. Convert the metadata \
             with scripts/hasura-names.py and set PGRST_GRAPHQL_METADATA instead"
        );
    }

    #[cfg(feature = "hasura-metadata")]
    {
        use postrust_hasura_metadata as hasura;

        const DEFAULT_SCHEMA: &str = "public";
        let converted = if value.eq_ignore_ascii_case("database") {
            hasura::load_from_database(pool, DEFAULT_SCHEMA).await
        } else {
            hasura::load(&hasura::Source::from_path(value), DEFAULT_SCHEMA)
        }
        .map_err(|e| anyhow::anyhow!("{HASURA_METADATA_VAR}: {e}"))?;

        // Each of these is something Hasura enforced that this server will
        // not. Said once at start-up rather than left to be found -- or, where
        // the deployment asked for it, a reason not to serve at all.
        if hasura_metadata_strict() && !converted.warnings.is_empty() {
            let listed: Vec<String> = converted
                .warnings
                .iter()
                .map(|warning| format!("{}: {}", warning.at, warning.message))
                .collect();
            anyhow::bail!(
                "{HASURA_METADATA_VAR}: {} thing(s) in the metadata would not be enforced, and \
                 {HASURA_METADATA_STRICT_VAR} is set: {}",
                listed.len(),
                listed.join("; ")
            );
        }
        if announce {
            for warning in &converted.warnings {
                tracing::warn!("{HASURA_METADATA_VAR}: {}: {}", warning.at, warning.message);
            }
            info!(
                "Hasura metadata read from {}",
                if value.eq_ignore_ascii_case("database") {
                    "hdb_catalog.hdb_metadata"
                } else {
                    value
                }
            );
        }
        let document = converted.document.to_string();
        // Metadata that tracks nothing converts to a document with no
        // permissions in it, and a document with no permissions is no
        // permission layer: every role would be answered by its database
        // grants alone. In Hasura the same metadata shows such a role nothing,
        // so starting would turn "nothing" into "everything granted".
        let declares = postrust_graphql::names::NameOverrides::parse(&document)
            .map(|names| names.has_permissions())
            .unwrap_or(true);
        if !declares {
            anyhow::bail!(
                "{HASURA_METADATA_VAR}: the metadata tracks no tables, so it would be served \
                 with no permission layer at all. Unset the variable to serve by database \
                 grants alone, or point it at metadata that tracks the tables"
            );
        }
        Ok(Some((HASURA_METADATA_VAR, document)))
    }
}

/// Reload the REST schema cache on `NOTIFY <channel>`.
///
/// Reconnects on its own: a listening connection is dropped by a restart of
/// the database or anything between, and a reloader that gives up on the first
/// error is one that stops working silently partway through a deployment.
fn spawn_schema_reloader(
    state: Arc<AppState>,
    channel: String,
    reloaded: tokio::sync::watch::Sender<u64>,
) {
    const RETRY: std::time::Duration = std::time::Duration::from_secs(5);

    tokio::spawn(async move {
        loop {
            let mut listener =
                match sqlx::postgres::PgListener::connect_with(state.session_pool()).await {
                    Ok(listener) => listener,
                    Err(e) => {
                        error!("Schema reloader could not connect: {}; retrying", e);
                        tokio::time::sleep(RETRY).await;
                        continue;
                    }
                };

            if let Err(e) = listener.listen(&channel).await {
                error!("Schema reloader could not LISTEN on {}: {}", channel, e);
                tokio::time::sleep(RETRY).await;
                continue;
            }
            info!("Listening on channel {} for schema reloads", channel);

            // Inner loop until the connection fails, then reconnect.
            loop {
                match listener.recv().await {
                    Ok(notification) => {
                        info!("Schema reload requested: {:?}", notification.payload());
                        match state.reload_schema().await {
                            Ok(()) => {
                                info!(
                                    "Schema cache reloaded: {}",
                                    state.schema_cache().await.summary()
                                );
                                reloaded.send_modify(|n| *n += 1);
                                #[cfg(feature = "otel")]
                                crate::otel::schema_reloaded(true);
                            }
                            // The old cache is kept. Serving the previous
                            // schema is better than serving none, and the next
                            // notification tries again.
                            Err(e) => {
                                error!("Schema cache reload failed: {}", e);
                                #[cfg(feature = "otel")]
                                crate::otel::schema_reloaded(false);
                            }
                        }
                    }
                    Err(e) => {
                        error!("Schema reloader lost its connection: {}; reconnecting", e);
                        break;
                    }
                }
            }
        }
    });
}

/// `graphql` listening where `state` says to, rather than on its own pool.
#[cfg(feature = "graphql")]
fn listening(
    graphql: postrust_graphql::handler::GraphQLState,
    state: &AppState,
) -> postrust_graphql::handler::GraphQLState {
    match &state.direct_pool {
        Some(pool) => graphql.listen_on(pool.clone()),
        None => graphql,
    }
}

/// Rebuild the GraphQL schema each time the REST schema cache is reloaded.
///
/// The new state is built beside the old one and swapped in only once it is
/// whole: a schema that cannot be built leaves the previous one serving, as a
/// failed reload of the REST cache does. Enum tables are read again, since a
/// migration may add a value, and so is the metadata document, since what a
/// role may see changes without the schema changing. The subscription
/// broker carries over to the new state, so a subscription opened on the old
/// schema keeps receiving notifications, and listens on any table the new
/// one adds.
#[cfg(feature = "graphql")]
fn spawn_graphql_rebuilder(
    state: Arc<AppState>,
    current: Arc<std::sync::RwLock<Option<Arc<postrust_graphql::handler::GraphQLState>>>>,
    mut config: postrust_graphql::schema::SchemaConfig,
    validator: Arc<crate::validate::HttpValidator>,
    mut reloads: tokio::sync::watch::Receiver<u64>,
    metadata_changed: tokio::sync::watch::Sender<u64>,
) {
    use postrust_graphql::handler::GraphQLState;

    tokio::spawn(async move {
        // Whether a document read since the last schema that was built
        // differs from the one that schema was built from. Kept across
        // reloads: if the rebuild fails, the old schema and its permissions
        // go on serving, and the streams started on it are told only once a
        // schema with the new ones actually is.
        let mut metadata_differs = false;
        while reloads.changed().await.is_ok() {
            let cache = Arc::new(state.schema_cache().await.clone());
            // The document is read again, so a permission changed in it takes
            // a notification and not a restart. One that can no longer be
            // read, or that would now grant by saying nothing, is not a
            // reason to serve without it: the one in use stays in use.
            match load_graphql_names(&state.pool, &validator, false).await {
                Ok(names) => {
                    if names != config.names {
                        info!("GraphQL metadata changed and was read again");
                        metadata_differs = true;
                    }
                    config.names = names;
                }
                Err(e) => error!(
                    "GraphQL metadata could not be read again, keeping the previous one: {e}"
                ),
            }
            config.enum_values = read_enum_values(&state.pool, &cache, &config.names).await;
            let mut next = match GraphQLState::new(state.pool.clone(), cache, config.clone()) {
                Ok(next) => listening(next, &state),
                Err(e) => {
                    error!(
                        "GraphQL schema rebuild failed, keeping the previous one: {}",
                        e
                    );
                    continue;
                }
            };
            let previous = current.read().unwrap_or_else(|e| e.into_inner()).clone();
            if let Err(e) = next.continue_subscriptions(previous.as_deref()).await {
                // The tables already listened to still are; a new one is
                // answered by the refresh until the next reload retries it.
                tracing::warn!("Subscriptions on the rebuilt schema: {}", e);
            }
            *current.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(next));
            info!("GraphQL schema rebuilt");
            if std::mem::take(&mut metadata_differs) {
                metadata_changed.send_modify(|n| *n += 1);
            }
        }
    });
}

/// The members of every table the GraphQL metadata marks as an enumeration,
/// keyed "schema.table". A table that cannot be read is left out, with a
/// warning, and becomes an ordinary table type.
#[cfg(feature = "graphql")]
async fn read_enum_values(
    pool: &sqlx::PgPool,
    cache: &postrust_core::schema_cache::SchemaCache,
    names: &postrust_graphql::names::NameOverrides,
) -> std::collections::HashMap<String, Vec<(String, Option<String>)>> {
    let mut values_of = std::collections::HashMap::new();
    for (schema, table) in names.enum_tables() {
        let qi = postrust_core::api_request::QualifiedIdentifier::new(&schema, &table);
        let Some(definition) = cache.get_table(&qi) else {
            tracing::warn!(
                "{}.{} is marked as an enumeration but was not found",
                schema,
                table
            );
            continue;
        };
        // One column identifies a member. A composite key names no
        // single value, so there is nothing to call the member.
        let [key_column] = definition.pk_cols.as_slice() else {
            tracing::warn!(
                "{}.{} is marked as an enumeration but its primary key is not one column",
                schema,
                table
            );
            continue;
        };
        // Hasura's convention, and a useful one: a `comment` column
        // describes each value. Read as a role that may read the
        // table, which a NOINHERIT authenticator is not by itself.
        match postrust_core::schema_cache::enum_values(
            pool,
            &schema,
            &table,
            key_column,
            definition.get_column("comment").is_some(),
        )
        .await
        {
            Ok(values) => {
                values_of.insert(format!("{}.{}", schema, table), values);
            }
            Err(e) => {
                tracing::warn!("cannot read the values of {}.{}: {}", schema, table, e)
            }
        }
    }
    values_of
}

/// Describe the database connection for the log, without its password.
///
/// Parsed rather than masked: a password can sit in the userinfo, in a
/// `?password=` parameter, or in a URI with no `@` at all
/// (`postgres:///db?host=h&user=u&password=p`), and masking the text between
/// `://` and `@` caught only the first. Only the fields that say *where* are
/// logged -- host, port, database and user -- so nothing secret can reach the
/// log whatever shape the URI takes.
fn mask_db_uri(uri: &str) -> String {
    match uri.parse::<sqlx::postgres::PgConnectOptions>() {
        Ok(options) => format!(
            "postgres://{}@{}:{}/{}",
            options.get_username(),
            options.get_host(),
            options.get_port(),
            options.get_database().unwrap_or_default()
        ),
        Err(_) => "(connection string not shown: it could not be parsed)".to_string(),
    }
}

/// Seconds since the epoch, as a token's `exp` counts them.
#[cfg(feature = "graphql")]
fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default()
}

/// How long until a token whose `exp` is `exp` has expired, from `now`: the
/// second after `exp`, since a token is valid up to and including it.
///
/// Saturating, because `exp` is whatever the token said. A claim too large
/// for an `i64` is read as `i64::MAX`, and `exp + 1` on that overflows --
/// a panic in a debug build, and in a release one a wrapped value that was
/// only right by accident.
#[cfg(feature = "graphql")]
fn until_expired(exp: i64, now: i64) -> std::time::Duration {
    let remaining = exp.saturating_add(1).saturating_sub(now);
    std::time::Duration::from_secs(u64::try_from(remaining).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A token is good through the second its `exp` names, and an `exp` that
    /// saturated to `i64::MAX` is a long wait rather than an overflow.
    #[cfg(feature = "graphql")]
    #[test]
    fn a_token_expires_the_second_after_its_exp() {
        use std::time::Duration;
        assert_eq!(until_expired(100, 90), Duration::from_secs(11));
        assert_eq!(until_expired(100, 100), Duration::from_secs(1));
        assert_eq!(until_expired(100, 101), Duration::ZERO);
        assert_eq!(until_expired(100, 5_000), Duration::ZERO);
        assert_eq!(
            until_expired(i64::MAX, 1_700_000_000),
            Duration::from_secs((i64::MAX - 1_700_000_000) as u64)
        );
        assert_eq!(until_expired(i64::MIN, 0), Duration::ZERO);
        assert_eq!(
            until_expired(0, i64::MIN),
            Duration::from_secs(i64::MAX as u64)
        );
    }

    /// Assessment finding S1: every spelling sqlx accepts for a password is
    /// kept out of the startup log.
    #[test]
    fn no_password_reaches_the_startup_log() {
        for uri in [
            "postgres://app:SECRET@db:5432/x",
            "postgres://app@db:5432/x?password=SECRET",
            "postgres:///x?host=db&user=app&password=SECRET",
            "postgresql://app:SECRET@db/x?sslmode=disable",
            "not a uri, but SECRET anyway",
        ] {
            let logged = mask_db_uri(uri);
            assert!(!logged.contains("SECRET"), "{uri} was logged as {logged}");
        }
        assert_eq!(
            mask_db_uri("postgres://app:SECRET@db:5432/x"),
            "postgres://app@db:5432/x"
        );
    }

    /// Refused with what to look for, and without the URI, whose password is
    /// often why it does not parse.
    #[test]
    fn a_direct_uri_that_cannot_be_used_is_refused_without_repeating_it() {
        let with = |uri: Option<&str>| {
            let mut config = postrust_core::AppConfig::default();
            config.db_direct_uri = uri.map(str::to_string);
            direct_options(&config)
        };
        assert!(with(None).unwrap().is_none());
        for good in ["postgres://app:pw@db/x", "postgresql:///x?host=/tmp"] {
            assert!(with(Some(good)).unwrap().is_some(), "{good}");
        }
        for bad in [
            "SECRET",
            "https://app:SECRET@db/x",
            "postgres://app:SEC/RET@db:5432/x",
            "postgres://app:pw@db:SECRET/x",
            "postgres://app@db/x?sslmode=SECRET",
        ] {
            let error = with(Some(bad)).unwrap_err().to_string();
            assert!(error.contains("PGRST_DB_DIRECT_URI"), "{error}");
            assert!(!error.contains("SEC"), "{error}");
        }
    }

    fn routes(prefixes: &[&str]) -> Vec<(String, Router<Arc<AppState>>)> {
        prefixes
            .iter()
            .map(|prefix| (prefix.to_string(), Router::new()))
            .collect()
    }

    fn refusal(prefixes: &[&str]) -> String {
        match mount_points(routes(prefixes)) {
            Ok(_) => panic!("{prefixes:?} was accepted"),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn a_prefix_is_normalized() {
        for given in ["hooks", "/hooks", "/hooks/", " /hooks// "] {
            let nests = mount_points(routes(&[given])).unwrap();
            assert_eq!(nests[0].0, "/hooks", "{given:?}");
        }
    }

    #[test]
    fn the_root_and_malformed_prefixes_are_refused() {
        for given in ["", "/", "//", "/a//b", "/{id}", "/files/{*rest}", "/*"] {
            refusal(&[given]);
        }
    }

    #[test]
    fn a_prefix_overlapping_the_servers_own_paths_is_refused() {
        for given in [
            "/api",
            "/api/hooks",
            "/healthz",
            "/v1",
            "/v1/version",
            "/v1/graphql/extra",
            "/v1alpha1",
            "/admin",
            "/_",
            "/_/health",
            "/_/ready/deep",
        ] {
            let refused = refusal(&[given]);
            assert!(refused.contains("serves"), "{given:?}: {refused}");
        }
    }

    #[test]
    fn a_prefix_sharing_only_characters_with_a_reserved_one_is_accepted() {
        let nests = mount_points(routes(&[
            "/apis",
            "/v1/other",
            "/administration",
            "/_/hooks",
            "/__",
        ]))
        .unwrap();
        assert_eq!(nests.len(), 5);
    }

    #[test]
    fn two_prefixes_that_overlap_are_refused() {
        assert!(refusal(&["/hooks", "hooks/"]).contains("nested earlier"));
        assert!(refusal(&["/hooks", "/hooks/stripe"]).contains("nested earlier"));
        assert!(refusal(&["/hooks/stripe", "/hooks"]).contains("nested earlier"));
        assert!(refusal(&["/_/hooks", "/_/hooks"]).contains("nested earlier"));
    }

    /// Whatever `mount_points` accepts, the router takes without panicking.
    /// The built-in routes are laid out as `assemble` lays them out, with
    /// every feature's paths present whether or not the feature is compiled
    /// in, and each nested router serving something, since an empty one
    /// claims no path.
    #[test]
    fn what_is_accepted_does_not_panic_the_router() {
        let stub = || Router::new().route("/", any(|| async {}));
        let nests = mount_points(
            [
                "/_/hooks",
                "/_/jobs/nightly",
                "/hooks",
                "/v1/other",
                "/apis",
            ]
            .into_iter()
            .map(|prefix| (prefix.to_string(), stub()))
            .collect(),
        )
        .unwrap();
        let mut app: Router<Arc<AppState>> = Router::new()
            .nest("/api", Router::new().route("/{*path}", any(|| async {})))
            .route("/healthz", any(|| async {}))
            .route("/v1/version", any(|| async {}))
            .nest(CUSTOM_PREFIX, custom::custom_router());
        for (prefix, router) in nests {
            app = app.nest(&prefix, router);
        }
        let _ = app
            .nest("/admin", stub())
            .nest("/v1/graphql", stub())
            .nest("/v1alpha1/graphql", stub())
            .nest("/api/graphql", stub())
            .route("/", any(|| async {}))
            .fallback(|| async {});
    }
}
