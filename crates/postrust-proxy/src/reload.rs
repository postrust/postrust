//! Live reload: the database's configuration, applied while serving.
//!
//! [`DatabaseReloader`] reads every route and upstream the database holds --
//! the operator's and the tenants' -- builds a complete configuration out of
//! them and the config file's, and only then puts it in place of the running
//! one. Requests already being served, and tunnels already open, hold what
//! they need of the old one and are not touched.
//!
//! # What makes it reload
//!
//! Three things, each covering for the one before:
//!
//! 1. Triggers on the tables `NOTIFY` the `proxy_config_change` channel, which
//!    every instance listens on. It does not matter who wrote the row: the
//!    admin API, the tenant API, or somebody with `psql`.
//! 2. When the listening connection is lost, whatever was announced meanwhile
//!    is gone. So the configuration is read again each time one is made.
//! 3. Every `server.config_poll_interval_secs`, regardless.
//!
//! # What a bad row does
//!
//! Nothing is applied by halves. The operator's tables are one unit, and each
//! tenant's are another: a unit that cannot be read or is not valid keeps what
//! it last had, and the others are updated without it. So one tenant's bad row
//! holds back that tenant and nobody else.
//!
//! The unit is the tenant rather than the row because leaving out just the bad
//! row is not safe. A route that is missing does not mean its requests are
//! refused; it means they fall through to the next route that matches, such as
//! a catch-all that was never meant to answer for `/admin`.
//!
//! What a tenant keeps is still subject to what it is entitled to *now*:
//! suspending the tenant or disabling the domain takes effect whatever state
//! the tenant's other rows are in.

use crate::config::{
    self, Backend, HealthCheckConfig, PathMatchType, ProxyConfig, RateLimitKey, Route, RouteMatch,
    RouteRateLimit, Upstream, UpstreamHttpVersion,
};
use crate::connect::{check_backend_tls, describe};
use crate::error::{ProxyError, ProxyResult};
use crate::saas::types::DomainPathMatchType;
use crate::saas::validation;
use crate::vendored::ProxyService;
use sqlx::postgres::{PgListener, PgPoolOptions, PgRow};
use sqlx::types::Json;
use sqlx::{PgConnection, PgPool, Row};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// The channel the tables' triggers announce changes on.
const CHANNEL: &str = "proxy_config_change";

/// A change is applied once nothing further has been announced for this long:
/// creating a tenant writes a dozen rows, and they are one change.
const QUIET: Duration = Duration::from_millis(100);

/// ...but no later than this after the first, however busy the tables are.
const MAX_DELAY: Duration = Duration::from_secs(1);

/// How long one read of the database may take before it is given up on.
const RELOAD_TIMEOUT: Duration = Duration::from_secs(30);

/// Keeps a [`ProxyService`] serving what the database says.
pub struct DatabaseReloader {
    pool: PgPool,
    service: Arc<ProxyService>,
    /// What the config file declared. Every configuration starts from it.
    base: ProxyConfig,
    /// Held across a reload, so that two cannot interleave.
    state: Mutex<State>,
}

/// The last good version of each unit.
#[derive(Default)]
struct State {
    operator: Unit,
    tenants: HashMap<Uuid, Unit>,
    /// The problem last logged for each unit, so that one nobody has fixed is
    /// not logged again on every poll.
    reported: HashMap<Option<Uuid>, String>,
    /// Likewise the tenants' domains last found to be the operator's.
    claimed: HashSet<(Uuid, String)>,
}

/// Routes, and the upstreams they use.
#[derive(Clone, Default)]
struct Unit {
    routes: Vec<Route>,
    upstreams: Vec<Upstream>,
}

impl DatabaseReloader {
    /// A reloader for `service`, over the configuration `base` that came from
    /// the config file (without anything from the database).
    pub fn new(pool: PgPool, service: Arc<ProxyService>, base: ProxyConfig) -> Self {
        Self {
            pool,
            service,
            base,
            state: Mutex::default(),
        }
    }

    /// Load the configuration for the first time.
    ///
    /// Unlike [`reload`](Self::reload) this fails if the operator's own
    /// configuration cannot be used: there is no earlier version to go on
    /// serving, and a proxy that starts without its routes answers 404 for all
    /// of them. A tenant's bad configuration still only costs that tenant.
    pub async fn load(&self) -> ProxyResult<()> {
        self.refresh(true).await
    }

    /// Read the database and apply what it holds.
    ///
    /// An error means the database could not be read and nothing has changed.
    /// Rows that could be read but not used are logged, and do not fail it.
    pub async fn reload(&self) -> ProxyResult<()> {
        self.refresh(false).await
    }

    /// Reload whenever the database changes, until cancelled.
    pub async fn run(self: Arc<Self>, cancel: CancellationToken) {
        tokio::select! {
            _ = cancel.cancelled() => {}
            _ = self.follow() => {}
        }
    }

    async fn follow(&self) {
        let poll = Duration::from_secs(self.base.server.config_poll_interval_secs.max(1));
        let mut backoff = Duration::from_secs(1);
        loop {
            match self.listen().await {
                Ok(mut listener) => {
                    backoff = Duration::from_secs(1);
                    // Whatever changed while nobody was listening.
                    self.reload_or_log().await;
                    let lost = self.follow_listener(&mut listener, poll).await;
                    tracing::warn!(
                        reason = %lost,
                        "lost the connection that announces configuration changes; reconnecting"
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "cannot listen for configuration changes; polling every {poll:?} instead"
                    );
                    tokio::time::sleep(backoff.min(poll)).await;
                    backoff = (backoff * 2).min(poll);
                    self.reload_or_log().await;
                }
            }
        }
    }

    /// Reload on every notification and every `poll`, until the connection is
    /// lost. Returns why it was.
    async fn follow_listener(&self, listener: &mut PgListener, poll: Duration) -> String {
        let mut next_poll = Instant::now() + poll;
        loop {
            tokio::select! {
                received = listener.try_recv() => match received {
                    Ok(Some(_)) => {
                        if let Err(lost) = settle(listener).await {
                            return lost;
                        }
                    }
                    Ok(None) => return "closed".into(),
                    Err(error) => return error.to_string(),
                },
                _ = tokio::time::sleep_until(next_poll) => {}
            }
            // Announcements made during this wait in the socket, and cause
            // another.
            self.reload_or_log().await;
            next_poll = Instant::now() + poll;
        }
    }

    /// A connection of its own, outside the pool: it is held for the life of
    /// the process, and must not be one the pool was counting on.
    async fn listen(&self) -> Result<PgListener, sqlx::Error> {
        let own = PgPoolOptions::new()
            .max_connections(1)
            .max_lifetime(None)
            .idle_timeout(None)
            .connect_with((*self.pool.connect_options()).clone())
            .await?;
        let mut listener = PgListener::connect_with(&own).await?;
        // Reconnecting is `follow`'s business, because it has to reload after.
        listener.eager_reconnect(false);
        listener.listen(CHANNEL).await?;
        Ok(listener)
    }

    async fn reload_or_log(&self) {
        if let Err(error) = self.reload().await {
            tracing::error!(
                %error,
                "could not read the configuration from the database; still serving the last one"
            );
        }
    }

    async fn refresh(&self, first: bool) -> ProxyResult<()> {
        let mut state = self.state.lock().await;
        let snapshot = tokio::time::timeout(RELOAD_TIMEOUT, Snapshot::read(&self.pool))
            .await
            .map_err(|_| {
                ProxyError::Config(format!(
                    "reading the proxy configuration took longer than {RELOAD_TIMEOUT:?}"
                ))
            })??;

        match snapshot
            .operator
            .and_then(|unit| check_operator(&self.base, &unit).map(|()| unit))
        {
            Ok(unit) => {
                state.operator = unit;
                state.reported.remove(&None);
            }
            Err(error) if first => return Err(error),
            Err(error) => state.report(
                None,
                error,
                "the routes and upstreams in the database are not usable; \
                 still serving the last ones that were",
            ),
        }

        let mut tenants = HashMap::new();
        for (id, tenant) in snapshot.tenants {
            let live = tenant.live_domains.clone();
            let unit = match tenant.build(id, self.base.server.allow_private_tenant_backends) {
                Ok(unit) => {
                    state.reported.remove(&Some(id));
                    unit
                }
                Err(error) => {
                    state.report(
                        Some(id),
                        error,
                        "a tenant's configuration is not usable; \
                         still serving the last one that was, if there is one",
                    );
                    let mut last = state.tenants.remove(&id).unwrap_or_default();
                    last.retain_hosts(|host| live.contains(host));
                    last
                }
            };
            tenants.insert(id, unit);
        }
        state.tenants = tenants;
        let State {
            tenants, reported, ..
        } = &mut *state;
        reported.retain(|unit, _| unit.is_none_or(|id| tenants.contains_key(&id)));

        let (config, claimed) = self.assemble(&state);
        for (tenant, domain) in claimed.difference(&state.claimed) {
            tracing::warn!(
                %tenant,
                domain,
                "a tenant's domain is not served: a route of the operator's names that host"
            );
        }
        state.claimed = claimed;
        self.service.apply(config).await;
        Ok(())
    }

    /// The file's configuration, then the operator's tables, then the tenants.
    ///
    /// The order is part of the meaning: of two routes that match a request
    /// equally well, the later one is used. A tenant's route for its own domain
    /// therefore beats an operator's catch-all of the same priority.
    ///
    /// Also returns the tenants' domains that were left out.
    fn assemble(&self, state: &State) -> (ProxyConfig, HashSet<(Uuid, String)>) {
        let mut config = self.base.clone();
        config.routes.extend_from_slice(&state.operator.routes);
        config
            .upstreams
            .extend_from_slice(&state.operator.upstreams);

        // A host the operator's own routes name is the operator's, even if a
        // tenant has verified it. Which of them got a request would otherwise
        // depend on a priority the tenant chooses.
        let operator: Vec<RouteMatch> = config
            .routes
            .iter()
            .filter(|r| r.enabled && r.match_.names_a_host())
            .map(|r| r.match_.clone())
            .collect();
        let taken: HashSet<Uuid> = config.upstreams.iter().map(|u| u.resolved_id()).collect();

        // Sorted, so that the same database always makes the same table.
        let mut left_out = HashSet::new();
        let mut tenants: Vec<_> = state.tenants.iter().collect();
        tenants.sort_by_key(|(id, _)| **id);
        for (id, unit) in tenants {
            let mut unit = unit.clone();
            unit.retain_hosts(|host| {
                let claimed = operator.iter().any(|m| m.host_matches(host));
                if claimed {
                    left_out.insert((*id, host.to_string()));
                }
                !claimed
            });
            if unit
                .upstreams
                .iter()
                .any(|u| taken.contains(&u.resolved_id()))
            {
                tracing::error!(
                    tenant = %id,
                    "a tenant is not served: an upstream of the operator's has the id of one of theirs"
                );
                continue;
            }
            config.routes.append(&mut unit.routes);
            config.upstreams.append(&mut unit.upstreams);
        }
        (config, left_out)
    }
}

/// Wait for a burst of announcements to end. `Err` if the connection did.
async fn settle(listener: &mut PgListener) -> Result<(), String> {
    let deadline = Instant::now() + MAX_DELAY;
    loop {
        let quiet = (Instant::now() + QUIET).min(deadline);
        match tokio::time::timeout_at(quiet, listener.try_recv()).await {
            Err(_) => return Ok(()),
            Ok(Ok(Some(_))) if Instant::now() < deadline => {}
            Ok(Ok(Some(_))) => return Ok(()),
            Ok(Ok(None)) => return Err("closed".into()),
            Ok(Err(error)) => return Err(error.to_string()),
        }
    }
}

impl State {
    fn report(&mut self, unit: Option<Uuid>, error: ProxyError, what: &str) {
        let error = describe(&error);
        if self.reported.get(&unit) == Some(&error) {
            return;
        }
        match unit {
            Some(tenant) => tracing::error!(%tenant, %error, "{what}"),
            None => tracing::error!(%error, "{what}"),
        }
        self.reported.insert(unit, error);
    }
}

impl Unit {
    /// Keep the routes whose host `keep` accepts, and the upstreams they use.
    ///
    /// For a tenant, whose every route has a host.
    fn retain_hosts(&mut self, mut keep: impl FnMut(&str) -> bool) {
        let mut decided: HashMap<String, bool> = HashMap::new();
        self.routes.retain(|route| {
            let Some(host) = route.match_.host.as_deref() else {
                return false;
            };
            match decided.get(host) {
                Some(kept) => *kept,
                None => {
                    let kept = keep(host);
                    decided.insert(host.to_string(), kept);
                    kept
                }
            }
        });
        let used: HashSet<&str> = self.routes.iter().map(|r| r.upstream.as_str()).collect();
        self.upstreams.retain(|u| used.contains(u.name.as_str()));
    }
}

/// Refuse operator configuration that cannot be served beside the file's.
///
/// Names and ids have to be unique across both. Routes find their upstream by
/// name, and balancing and rate limits are kept by id, so where two share one
/// of either, one silently takes the other's traffic.
fn check_operator(base: &ProxyConfig, unit: &Unit) -> ProxyResult<()> {
    let twice = |what: &str, which: &dyn std::fmt::Debug| {
        Err(ProxyError::Config(format!(
            "{what} {which:?} is declared in both the config file and the database"
        )))
    };
    for upstream in &unit.upstreams {
        if base.upstreams.iter().any(|u| u.name == upstream.name) {
            return twice("upstream", &upstream.name);
        }
        let id = upstream.resolved_id();
        if base.upstreams.iter().any(|u| u.resolved_id() == id) {
            return twice("upstream id", &id);
        }
        upstream.backends.iter().try_for_each(check_backend_tls)?;
    }
    for route in &unit.routes {
        if base.routes.iter().any(|r| r.name == route.name) {
            return twice("route", &route.name);
        }
        if route.id.is_some() && base.routes.iter().any(|r| r.id == route.id) {
            return twice("route id", &route.id);
        }
    }
    Ok(())
}

// ============================================================================
// Reading
// ============================================================================

/// Everything the database says, as of one moment.
struct Snapshot {
    /// `Err` where the rows were read and could not be understood.
    operator: ProxyResult<Unit>,
    /// Active tenants only.
    tenants: HashMap<Uuid, TenantRows>,
}

/// One tenant's rows, not yet looked at.
#[derive(Default)]
struct TenantRows {
    /// Enabled and verified.
    live_domains: HashSet<String>,
    /// Enabled routes on live domains.
    routes: Vec<PgRow>,
    upstreams: HashMap<Uuid, PgRow>,
    /// By upstream.
    backends: HashMap<Uuid, Vec<PgRow>>,
}

impl Snapshot {
    /// Read it in one transaction, so that a change another session commits
    /// halfway through is seen whole or not at all.
    async fn read(pool: &PgPool) -> ProxyResult<Self> {
        let mut tx = pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;

        let operator = match config::load_from_connection(&mut tx).await {
            Ok((routes, upstreams)) => Ok(Unit { routes, upstreams }),
            // Not a bad row: the query itself failed, and with it the
            // transaction.
            Err(ProxyError::Database(error)) if !is_decode_error(&error) => {
                return Err(error.into())
            }
            Err(error) => Err(error),
        };
        let tenants = read_tenants(&mut tx).await?;
        tx.commit().await?;
        Ok(Self { operator, tenants })
    }
}

fn is_decode_error(error: &sqlx::Error) -> bool {
    matches!(
        error,
        sqlx::Error::ColumnDecode { .. } | sqlx::Error::Decode(_)
    )
}

async fn read_tenants(conn: &mut PgConnection) -> ProxyResult<HashMap<Uuid, TenantRows>> {
    let mut tenants: HashMap<Uuid, TenantRows> = HashMap::new();
    for row in sqlx::query(
        "SELECT t.id, d.domain::text AS domain \
         FROM proxy_tenants t \
         JOIN proxy_domains d ON d.tenant_id = t.id \
         WHERE t.status = 'active' AND d.enabled AND d.verification_status = 'verified'",
    )
    .fetch_all(&mut *conn)
    .await?
    {
        let tenant = tenants.entry(row.try_get("id")?).or_default();
        // The API stores names normalised. One that is not, written some other
        // way, is brought to the form a request's host is compared in.
        let domain: String = row.try_get("domain")?;
        tenant.live_domains.insert(domain.to_ascii_lowercase());
    }

    for row in sqlx::query(
        "SELECT r.*, d.domain::text AS domain \
         FROM proxy_domain_routes r \
         JOIN proxy_domains d ON d.id = r.domain_id AND d.tenant_id = r.tenant_id \
         JOIN proxy_tenants t ON t.id = d.tenant_id \
         WHERE t.status = 'active' AND d.enabled AND d.verification_status = 'verified' \
           AND r.enabled \
         ORDER BY r.priority DESC, r.created_at, r.id",
    )
    .fetch_all(&mut *conn)
    .await?
    {
        if let Some(tenant) = tenants.get_mut(&row.try_get("tenant_id")?) {
            tenant.routes.push(row);
        }
    }

    let mut owners: HashMap<Uuid, Uuid> = HashMap::new();
    for row in sqlx::query(
        "SELECT u.* FROM proxy_domain_upstreams u \
         JOIN proxy_tenants t ON t.id = u.tenant_id WHERE t.status = 'active'",
    )
    .fetch_all(&mut *conn)
    .await?
    {
        let owner: Uuid = row.try_get("tenant_id")?;
        if let Some(tenant) = tenants.get_mut(&owner) {
            let id: Uuid = row.try_get("id")?;
            owners.insert(id, owner);
            tenant.upstreams.insert(id, row);
        }
    }

    for row in sqlx::query(
        "SELECT b.* FROM proxy_domain_backends b \
         JOIN proxy_domain_upstreams u ON u.id = b.upstream_id \
         JOIN proxy_tenants t ON t.id = u.tenant_id \
         WHERE t.status = 'active' ORDER BY b.address, b.id",
    )
    .fetch_all(&mut *conn)
    .await?
    {
        let upstream: Uuid = row.try_get("upstream_id")?;
        let tenant = owners.get(&upstream).and_then(|id| tenants.get_mut(id));
        if let Some(tenant) = tenant {
            tenant.backends.entry(upstream).or_default().push(row);
        }
    }
    Ok(tenants)
}

impl TenantRows {
    /// Turn the rows into routes and upstreams, or say what is wrong.
    ///
    /// Everything the API checks before storing is checked again. The API is
    /// not the only way to write these tables, and what reaches this point is
    /// about to decide where requests are sent.
    fn build(mut self, tenant: Uuid, allow_private: bool) -> ProxyResult<Unit> {
        for domain in &self.live_domains {
            if validation::normalize_domain(domain)? != *domain {
                return Err(ProxyError::Validation(format!(
                    "{domain:?} is not a normalised domain name"
                )));
            }
        }

        let mut unit = Unit::default();
        let mut wanted = Vec::new();
        for row in &self.routes {
            let (route, upstream) = tenant_route(tenant, row)
                .map_err(|e| in_row("route", row.try_get("id").unwrap_or_default(), e))?;
            unit.routes.push(route);
            if let Some(upstream) = upstream.filter(|id| !wanted.contains(id)) {
                wanted.push(upstream);
            }
        }

        // Only the ones a route uses. The rest get no traffic, and should not
        // be health-checked, or be able to fail the tenant, on that account.
        for id in wanted {
            let row = self.upstreams.remove(&id).ok_or_else(|| {
                ProxyError::Validation(format!(
                    "a route uses upstream {id}, which is not this tenant's"
                ))
            })?;
            let backends = self.backends.remove(&id).unwrap_or_default();
            unit.upstreams.push(
                tenant_upstream(tenant, id, &row, &backends, allow_private)
                    .map_err(|e| in_row("upstream", id, e))?,
            );
        }
        Ok(unit)
    }
}

fn in_row(what: &str, id: Uuid, error: ProxyError) -> ProxyError {
    ProxyError::Config(format!("{what} {id}: {}", describe(&error)))
}

/// The name a tenant's upstream goes by among everyone's.
///
/// Built from ids and not from the name the tenant gave it, which another
/// tenant or the operator may be using too.
fn tenant_upstream_name(tenant: Uuid, upstream: Uuid) -> String {
    format!("tenant {tenant} upstream {upstream}")
}

/// An `INTEGER` that has to be at least one.
fn at_least_one(row: &PgRow, column: &str) -> ProxyResult<u32> {
    let value: i32 = row.try_get(column)?;
    u32::try_from(value)
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| ProxyError::Validation(format!("{column} must be at least 1, not {value}")))
}

fn tenant_route(tenant: Uuid, row: &PgRow) -> ProxyResult<(Route, Option<Uuid>)> {
    let id: Uuid = row.try_get("id")?;
    let domain: String = row.try_get::<String, _>("domain")?.to_ascii_lowercase();
    let path: String = row.try_get("path_pattern")?;
    let (path_type, checked_as) = match row.try_get::<String, _>("path_type")?.as_str() {
        "prefix" => (PathMatchType::Prefix, DomainPathMatchType::Prefix),
        "exact" => (PathMatchType::Exact, DomainPathMatchType::Exact),
        "regex" => (PathMatchType::Regex, DomainPathMatchType::Regex),
        other => {
            return Err(ProxyError::Validation(format!(
                "unknown path_type {other:?}"
            )))
        }
    };
    let methods: Option<Vec<String>> = row.try_get("methods")?;
    validation::validate_route_match(&path, &checked_as, methods.as_deref())?;
    let add_headers: Json<HashMap<String, String>> = row.try_get("add_headers")?;
    validation::validate_add_headers(&add_headers.0)?;
    let remove_headers: Vec<String> = row.try_get("remove_headers")?;
    validation::validate_remove_headers(&remove_headers)?;

    let requests: Option<i32> = row.try_get("rate_limit_requests")?;
    let window: Option<i32> = row.try_get("rate_limit_window_secs")?;
    let rate_limit = match (requests, window) {
        (None, None) => None,
        (Some(_), Some(_)) => Some(RouteRateLimit {
            requests: at_least_one(row, "rate_limit_requests")?,
            window_secs: at_least_one(row, "rate_limit_window_secs")?,
            key: RateLimitKey::ClientIp,
        }),
        _ => {
            return Err(ProxyError::Validation(
                "rate_limit_requests and rate_limit_window_secs must be set together".into(),
            ))
        }
    };

    // Deleting an upstream leaves its routes with none. They still match, and
    // are answered 503, rather than letting their requests go to another route.
    let upstream: Option<Uuid> = row.try_get("upstream_id")?;
    let route = Route {
        id: Some(id),
        name: format!("tenant {tenant} route {id} ({domain})"),
        description: None,
        match_: RouteMatch {
            host: Some(domain),
            path: Some(path),
            path_type,
            headers: HashMap::new(),
            methods,
        },
        priority: row.try_get("priority")?,
        upstream: match upstream {
            Some(upstream) => tenant_upstream_name(tenant, upstream),
            None => format!("tenant {tenant}, deleted upstream"),
        },
        strip_path: row.try_get("strip_path")?,
        add_headers: add_headers.0,
        remove_headers,
        rate_limit,
        timeout_secs: at_least_one(row, "timeout_secs")?,
        retry_count: 0,
        enabled: true,
        tenant_id: Some(tenant),
    };
    Ok((route, upstream))
}

fn tenant_upstream(
    tenant: Uuid,
    id: Uuid,
    row: &PgRow,
    backends: &[PgRow],
    allow_private: bool,
) -> ProxyResult<Upstream> {
    let path: String = row.try_get("health_check_path")?;
    validation::validate_health_check_path(&path)?;
    Ok(Upstream {
        id: Some(id),
        name: tenant_upstream_name(tenant, id),
        description: None,
        lb_strategy: config::lb_strategy_from(row.try_get("lb_strategy")?)?,
        backends: backends
            .iter()
            .map(|row| tenant_backend(row, allow_private))
            .collect::<ProxyResult<_>>()?,
        health_check: HealthCheckConfig {
            enabled: row.try_get("health_check_enabled")?,
            path,
            interval_secs: at_least_one(row, "health_check_interval_secs")?,
            timeout_secs: at_least_one(row, "health_check_timeout_secs")?,
            healthy_threshold: at_least_one(row, "healthy_threshold")?,
            unhealthy_threshold: at_least_one(row, "unhealthy_threshold")?,
        },
        enabled: row.try_get("enabled")?,
        tenant_id: Some(tenant),
    })
}

fn tenant_backend(row: &PgRow, allow_private: bool) -> ProxyResult<Backend> {
    let address: String = row.try_get("address")?;
    let scheme: String = row.try_get("scheme")?;
    validation::validate_scheme(&scheme)?;
    let address = if allow_private {
        let uri: http::Uri = format!("http://{address}/")
            .parse()
            .map_err(|e| ProxyError::Validation(format!("invalid backend address: {e}")))?;
        // Round-trips, so there was nothing in it but a host and a port.
        match uri.authority() {
            Some(a) if a.as_str() == address && !address.contains('@') && a.port().is_some() => {}
            _ => {
                return Err(ProxyError::Validation(
                    "invalid backend address: expected host:port".into(),
                ))
            }
        }
        address
    } else {
        validation::validate_backend_address(&address)?
    };
    let mut backend = Backend {
        id: Some(row.try_get("id")?),
        address,
        scheme,
        weight: at_least_one(row, "weight")?,
        enabled: row.try_get("enabled")?,
        http_version: UpstreamHttpVersion::Http11,
        tls: Default::default(),
        public_only: !allow_private,
    };
    // The one TLS setting a tenant has. There is no column for a CA file.
    backend.tls.server_name = row.try_get("tls_server_name")?;
    check_backend_tls(&backend)?;
    Ok(backend)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::HealthChecker;
    use crate::ratelimit::RateLimiter;
    use tokio::sync::RwLock;

    fn upstream(name: &str, tenant_id: Option<Uuid>) -> Upstream {
        Upstream {
            id: tenant_id.map(|_| Uuid::new_v4()),
            name: name.into(),
            description: None,
            lb_strategy: Default::default(),
            backends: vec![],
            health_check: Default::default(),
            enabled: true,
            tenant_id,
        }
    }

    fn route(name: &str, host: Option<&str>, upstream: &str) -> Route {
        Route {
            id: None,
            name: name.into(),
            description: None,
            match_: RouteMatch {
                host: host.map(Into::into),
                ..Default::default()
            },
            priority: 0,
            upstream: upstream.into(),
            strip_path: false,
            add_headers: HashMap::new(),
            remove_headers: vec![],
            rate_limit: None,
            timeout_secs: 30,
            retry_count: 0,
            enabled: true,
            tenant_id: None,
        }
    }

    fn reloader(base: ProxyConfig) -> DatabaseReloader {
        let service = ProxyService::new(
            Arc::new(RwLock::new(ProxyConfig::default())),
            Arc::new(HealthChecker::new()),
            Arc::new(RateLimiter::default()),
        );
        let pool = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
        DatabaseReloader::new(pool, Arc::new(service), base)
    }

    #[test]
    fn a_name_or_an_id_in_both_the_file_and_the_database_is_refused() {
        let mut base = ProxyConfig::default();
        base.routes.push(route("r", None, "u"));
        base.upstreams.push(upstream("u", None));
        let unit = |routes, upstreams| Unit { routes, upstreams };
        assert!(check_operator(&base, &unit(vec![route("r2", None, "u")], vec![])).is_ok());
        assert!(check_operator(&base, &unit(vec![route("r", None, "u")], vec![])).is_err());
        assert!(check_operator(&base, &unit(vec![], vec![upstream("u", None)])).is_err());

        // A different name, under the id the file's upstream resolves to.
        let mut same_id = upstream("other", None);
        same_id.id = Some(base.upstreams[0].resolved_id());
        assert!(check_operator(&base, &unit(vec![], vec![same_id])).is_err());
    }

    #[tokio::test]
    async fn a_host_the_operator_names_is_not_a_tenants() {
        let mut base = ProxyConfig::default();
        base.routes.extend([
            route("app", Some("app.example.com"), "u"),
            route("wild", Some("*.apps.example.com"), "u"),
            route("any", None, "u"),
            route("star", Some("*"), "u"),
        ]);
        let reloader = reloader(base);
        let tenant = Uuid::new_v4();
        let mut unit = Unit::default();
        for host in ["APP.example.com", "x.apps.example.com", "tenant.example"] {
            unit.routes.push(route(host, Some(host), host));
            unit.upstreams.push(upstream(host, Some(tenant)));
        }
        let mut state = State::default();
        state.tenants.insert(tenant, unit);

        let (config, left_out) = reloader.assemble(&state);
        assert_eq!(left_out.len(), 2);
        let hosts: Vec<_> = config.routes[4..].iter().map(|r| &*r.name).collect();
        assert_eq!(hosts, ["tenant.example"]);
        // And nothing is left to health-check for the others.
        assert_eq!(config.upstreams.len(), 1);
    }

    #[test]
    fn what_a_tenant_keeps_is_cut_to_the_domains_it_still_has() {
        let mut unit = Unit {
            routes: vec![
                route("a", Some("a.example"), "ua"),
                route("b", Some("b.example"), "ub"),
            ],
            upstreams: vec![upstream("ua", None), upstream("ub", None)],
        };
        unit.retain_hosts(|host| host == "b.example");
        assert_eq!(unit.routes.len(), 1);
        assert_eq!(unit.upstreams.len(), 1);
        assert_eq!(unit.upstreams[0].name, "ub");
    }
}
