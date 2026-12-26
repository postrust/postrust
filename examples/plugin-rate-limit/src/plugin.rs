//! The plugin: the layer that counts requests, a status route, and the
//! housekeeping no request should have to wait for.
//!
//! One value holding all three, so a server cannot be given the status route
//! without the limit it reports on, or the limit without its housekeeping.

use crate::layer::{enforce, Limits};
use crate::limiter::Limiter;
use axum::{middleware, routing::get, Json, Router};
use postrust_server::plugin::{BackgroundTask, Plugin, PluginContext};
use postrust_server::AppState;
use std::hash::Hash;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Clients each limit counts apart from one another, at most. An entry is some
/// tens of bytes and a user's id, so this is a few megabytes.
const MAX_CLIENTS: usize = 100_000;

/// At most so many operations per caller, and requests per address, in each
/// window of time.
pub struct RateLimit {
    limits: Limits,
}

impl RateLimit {
    pub fn new(per_caller: u32, per_address: u32, window: Duration) -> Self {
        RateLimit {
            limits: Limits {
                callers: Arc::new(Limiter::new(per_caller, window, MAX_CLIENTS)),
                addresses: Arc::new(Limiter::new(per_address, window, MAX_CLIENTS)),
            },
        }
    }
}

impl Plugin for RateLimit {
    fn name(&self) -> &'static str {
        "rate-limit"
    }

    /// Without eviction a limiter fills up and stays full, and from then on
    /// every new client shares one window. Better refused when the server is
    /// built than found out from that.
    fn requires_background(&self) -> bool {
        true
    }

    /// `GET /_/rate-limit`. Totals only: it is served to anybody who can reach
    /// the API, so it says nothing about any one client.
    fn routes(&self) -> Option<(String, Router<Arc<AppState>>)> {
        let limits = self.limits.clone();
        let status = move || async move { Json(status(&limits)) };
        Some((
            "/_/rate-limit".to_string(),
            Router::new().route("/", get(status)),
        ))
    }

    /// Count every request the server gets, the status route's own included,
    /// by its address, and every operation of the API by its caller.
    fn layer(&self, router: Router) -> Router {
        router.layer(middleware::from_fn_with_state(self.limits.clone(), enforce))
    }

    /// Evict ended windows, once per window. A client is therefore remembered
    /// for at most two.
    fn background(&self, _ctx: PluginContext) -> Option<BackgroundTask> {
        let Limits { callers, addresses } = self.limits.clone();
        Some(Box::pin(async move {
            let mut ticks = tokio::time::interval(callers.window());
            loop {
                ticks.tick().await;
                let now = Instant::now();
                let evicted = callers.evict_stale(now) + addresses.evict_stale(now);
                tracing::debug!("Rate limit: evicted {evicted} stale client(s)");
            }
        }))
    }
}

fn status(limits: &Limits) -> serde_json::Value {
    serde_json::json!({
        "window_seconds": limits.callers.window().as_secs(),
        "callers": totals(&limits.callers),
        "addresses": totals(&limits.addresses),
    })
}

fn totals<K: Eq + Hash>(limiter: &Limiter<K>) -> serde_json::Value {
    let now = limiter.snapshot();
    serde_json::json!({
        "limit": limiter.limit(),
        "clients": now.clients,
        "allowed": now.allowed,
        "refused": now.refused,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::Request;
    use tower::ServiceExt;

    /// The layer and the status route are made by separate calls, and have to
    /// be looking at the same counters.
    #[tokio::test]
    async fn the_status_reports_what_the_layer_counted() {
        let plugin = RateLimit::new(5, 1, Duration::from_secs(60));
        let app = plugin.layer(Router::new().fallback(|| async { "served" }));
        for _ in 0..3 {
            let request = Request::new(Body::empty());
            app.clone().oneshot(request).await.unwrap();
        }
        let expected = serde_json::json!({
            "window_seconds": 60,
            // Nothing behind the layer is the API, so no caller was asked about.
            "callers": {"limit": 5, "clients": 0, "allowed": 0, "refused": 0},
            "addresses": {"limit": 1, "clients": 1, "allowed": 1, "refused": 2},
        });
        assert_eq!(status(&plugin.limits), expected);
    }
}
