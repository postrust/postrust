//! Background health checker for backend servers.

use crate::config::{Backend, HealthCheckConfig, Upstream};
use crate::connect::{describe, BackendClients};
use crate::vendored::hyper_ext::empty_body;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

/// Health status for a backend.
#[derive(Clone, Debug, serde::Serialize)]
pub struct BackendHealth {
    /// Whether the backend is healthy
    pub is_healthy: bool,
    /// Consecutive successful health checks
    pub consecutive_successes: u32,
    /// Consecutive failed health checks
    pub consecutive_failures: u32,
    /// Last health check time
    pub last_check: DateTime<Utc>,
    /// Last response time in milliseconds
    pub response_time_ms: Option<u64>,
    /// Last error message
    pub last_error: Option<String>,
}

impl Default for BackendHealth {
    fn default() -> Self {
        Self {
            is_healthy: true,
            consecutive_successes: 0,
            consecutive_failures: 0,
            last_check: Utc::now(),
            response_time_ms: None,
            last_error: None,
        }
    }
}

/// Backend info for health checking.
#[derive(Clone, Debug)]
pub struct BackendInfo {
    /// Backend ID
    pub id: Uuid,
    /// Backend address
    pub address: String,
    /// Backend scheme (http/https)
    pub scheme: String,
    /// Health check path
    pub health_path: String,
}

/// A backend, and how to ask it whether it is well.
#[derive(Clone, PartialEq)]
struct Probe {
    id: Uuid,
    backend: Backend,
    path: String,
}

/// Background health checker.
pub struct HealthChecker {
    /// Backend health status
    health: DashMap<Uuid, BackendHealth>,
    /// What to check
    probes: DashMap<Uuid, Probe>,
    /// The clients requests are forwarded with, so that a check reaches the
    /// backend exactly as a request would: over the same protocol, and with
    /// the same certificate verification. A check that verified less would
    /// call healthy a backend every request to which fails.
    clients: Arc<BackendClients>,
}

impl Default for HealthChecker {
    fn default() -> Self {
        Self::new()
    }
}

impl HealthChecker {
    /// Create a new health checker.
    /// A checker with no backends registered yet.
    ///
    /// Took a `PgPool` until health status was going to be persisted; it never
    /// was, and a parameter nobody uses is a parameter every caller has to
    /// supply for nothing.
    pub fn new() -> Self {
        Self {
            health: DashMap::new(),
            probes: DashMap::new(),
            clients: Arc::default(),
        }
    }

    pub(crate) fn clients(&self) -> Arc<BackendClients> {
        self.clients.clone()
    }

    /// Check if a backend is healthy.
    pub fn is_healthy(&self, backend_id: Uuid) -> bool {
        self.health
            .get(&backend_id)
            .map(|h| h.is_healthy)
            .unwrap_or(true)
    }

    /// Get health status for a backend.
    pub fn get_health(&self, backend_id: Uuid) -> Option<BackendHealth> {
        self.health.get(&backend_id).map(|h| h.clone())
    }

    /// Register a backend for health checking.
    pub fn register_backend(&self, info: BackendInfo) {
        let id = info.id;
        self.probes.insert(
            id,
            Probe {
                id,
                backend: Backend {
                    id: Some(id),
                    address: info.address,
                    scheme: info.scheme,
                    weight: 1,
                    enabled: true,
                    http_version: Default::default(),
                    tls: Default::default(),
                    public_only: false,
                },
                path: info.health_path,
            },
        );
        self.health.insert(id, BackendHealth::default());
    }

    /// Start keeping the health of a backend, or go on keeping it if it is the
    /// same backend checked the same way.
    ///
    /// What is known about a backend survives a change to its upstream that
    /// does not concern it. Starting over would call it healthy, and send
    /// requests to one that is down until the checks found that out again.
    fn watch(&self, probe: Probe) {
        let same = self.probes.get(&probe.id).is_some_and(|known| {
            let mut backend = probe.backend.clone();
            backend.weight = known.backend.weight;
            known.backend == backend && known.path == probe.path
        });
        if !same {
            self.health.insert(probe.id, BackendHealth::default());
        }
        self.probes.insert(probe.id, probe);
    }

    /// The backends of `upstream` that are to be checked, by id. None if it or
    /// its checks are disabled.
    pub(crate) fn checked_backends(upstream: &Upstream) -> impl Iterator<Item = (Uuid, &Backend)> {
        let checked = upstream.enabled && upstream.health_check.enabled;
        upstream
            .backends
            .iter()
            .filter(move |b| checked && b.enabled)
            .map(|b| (upstream.resolved_backend_id(b), b))
    }

    /// Mark a backend unhealthy without running a check.
    #[cfg(test)]
    pub(crate) fn mark_unhealthy_for_test(&self, backend_id: Uuid) {
        self.health.insert(
            backend_id,
            BackendHealth {
                is_healthy: false,
                ..BackendHealth::default()
            },
        );
    }

    /// Unregister a backend.
    pub fn unregister_backend(&self, backend_id: Uuid) {
        self.probes.remove(&backend_id);
        self.health.remove(&backend_id);
    }

    /// Check one upstream's backends on its own schedule until cancelled.
    ///
    /// Probes every enabled backend with the path, interval, timeout and
    /// thresholds of the upstream's `health_check`, over the connection a
    /// request to it would use. Returns at once where there is nothing to
    /// check: the upstream or its checks are disabled, or it has no enabled
    /// backend.
    pub async fn watch_upstream(self: Arc<Self>, upstream: Upstream, cancel: CancellationToken) {
        let config = &upstream.health_check;
        // Replaced or removed before this task first ran.
        if cancel.is_cancelled() {
            return;
        }
        let health_path = match config.path.starts_with('/') {
            true => config.path.clone(),
            false => format!("/{}", config.path),
        };
        let watched: Vec<Probe> = Self::checked_backends(&upstream)
            .map(|(id, backend)| Probe {
                id,
                backend: backend.clone(),
                path: health_path.clone(),
            })
            .collect();
        for probe in &watched {
            self.watch(probe.clone());
        }
        if watched.is_empty() {
            return;
        }

        // Zero is read as one, as it is for the server's own timeouts.
        let interval = Duration::from_secs(u64::from(config.interval_secs.max(1)));
        let timeout = Duration::from_secs(u64::from(config.timeout_secs.max(1)));
        info!(
            "Health-checking {} backend(s) of {} at {} every {:?}",
            watched.len(),
            upstream.name,
            health_path,
            interval
        );
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(interval) => {}
            }
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = self.check_backends(
                    &watched,
                    timeout,
                    config.healthy_threshold,
                    config.unhealthy_threshold,
                ) => {}
            }
        }
    }

    /// Check every registered backend on one schedule.
    ///
    /// The proxy itself uses [`watch_upstream`](Self::watch_upstream), which
    /// keeps each upstream's own settings.
    pub async fn start(
        self: Arc<Self>,
        config: HealthCheckConfig,
        cancel_token: CancellationToken,
    ) {
        if !config.enabled {
            info!("Health checking disabled");
            return;
        }

        let interval = Duration::from_secs(config.interval_secs as u64);
        let timeout = Duration::from_secs(config.timeout_secs as u64);
        let healthy_threshold = config.healthy_threshold;
        let unhealthy_threshold = config.unhealthy_threshold;

        info!(
            "Health checker started with {}s interval, {}s timeout",
            config.interval_secs, config.timeout_secs
        );

        loop {
            tokio::select! {
                _ = cancel_token.cancelled() => {
                    info!("Health checker stopped");
                    break;
                }
                _ = tokio::time::sleep(interval) => {
                    self.check_all_backends(timeout, healthy_threshold, unhealthy_threshold).await;
                }
            }
        }
    }

    async fn check_all_backends(
        &self,
        timeout: Duration,
        healthy_threshold: u32,
        unhealthy_threshold: u32,
    ) {
        // Copied out: holding the map across a request would block whoever
        // registers a backend for as long as the slowest one takes to answer.
        let backends: Vec<Probe> = self.probes.iter().map(|e| e.value().clone()).collect();
        self.check_backends(&backends, timeout, healthy_threshold, unhealthy_threshold)
            .await;
    }

    /// Probe these backends, all at once, so one that hangs delays no other.
    async fn check_backends(
        &self,
        probes: &[Probe],
        timeout: Duration,
        healthy_threshold: u32,
        unhealthy_threshold: u32,
    ) {
        futures::future::join_all(probes.iter().map(|probe| async move {
            let start = Instant::now();
            let result = tokio::time::timeout(timeout, self.probe(probe))
                .await
                .unwrap_or_else(|_| Err(format!("no answer within {timeout:?}")));
            let response_time = start.elapsed().as_millis() as u64;

            self.update_health(
                probe.id,
                result,
                response_time,
                healthy_threshold,
                unhealthy_threshold,
            );
        }))
        .await;
    }

    /// Ask one backend, and say what was wrong with the answer.
    ///
    /// A redirect is not followed and does not count as well: the question is
    /// what this backend answers, not what somewhere it points at does.
    async fn probe(&self, probe: &Probe) -> Result<(), String> {
        let request = http::Request::get(format!(
            "{}://{}{}",
            probe.backend.scheme.to_ascii_lowercase(),
            probe.backend.address,
            probe.path
        ))
        .body(empty_body())
        .map_err(|e| e.to_string())?;
        let client = self
            .clients
            .get(&probe.backend)
            .map_err(|e| e.to_string())?;
        let response = client.request(request).await.map_err(|e| describe(&e))?;
        match response.status() {
            status if status.is_success() => Ok(()),
            status => Err(format!("HTTP {status}")),
        }
    }

    fn update_health(
        &self,
        backend_id: Uuid,
        result: Result<(), String>,
        response_time: u64,
        healthy_threshold: u32,
        unhealthy_threshold: u32,
    ) {
        // Not `entry`: a check that was still running when its backend was
        // removed must not bring it back.
        let Some(mut health) = self.health.get_mut(&backend_id) else {
            return;
        };

        health.last_check = Utc::now();
        health.response_time_ms = Some(response_time);

        match result {
            Ok(()) => {
                health.consecutive_successes = health.consecutive_successes.saturating_add(1);
                health.consecutive_failures = 0;
                health.last_error = None;

                if health.consecutive_successes >= healthy_threshold && !health.is_healthy {
                    info!("Backend {} is now healthy", backend_id);
                    health.is_healthy = true;
                }
            }
            Err(error) => {
                warn!("Health check failed for {}: {}", backend_id, error);

                health.consecutive_failures = health.consecutive_failures.saturating_add(1);
                health.consecutive_successes = 0;
                health.last_error = Some(error);

                if health.consecutive_failures >= unhealthy_threshold && health.is_healthy {
                    warn!("Backend {} is now unhealthy", backend_id);
                    health.is_healthy = false;
                }
            }
        }
    }
}
