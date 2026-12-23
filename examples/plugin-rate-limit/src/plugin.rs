//! The plugin: the layer that counts requests, a status route, and the
//! housekeeping no request should have to wait for.
//!
//! One value holding all three, so a server cannot be given the status route
//! without the limit it reports on, or the limit without its housekeeping.

use crate::layer::{enforce, Enforcer};
use crate::limiter::Limiter;
use axum::{middleware, routing::get, Json, Router};
use postrust_server::plugin::{BackgroundTask, Plugin, PluginContext};
use postrust_server::AppState;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Clients counted apart from one another, at most. An entry is a few dozen
/// bytes, so this is a few megabytes at worst.
const MAX_CLIENTS: usize = 100_000;

/// At most so many requests per client in each window of time.
pub struct RateLimit {
    limiter: Arc<Limiter>,
}

impl RateLimit {
    pub fn new(limit: u32, window: Duration) -> Self {
        RateLimit {
            limiter: Arc::new(Limiter::new(limit, window, MAX_CLIENTS)),
        }
    }
}

impl Plugin for RateLimit {
    fn name(&self) -> &'static str {
        "rate-limit"
    }

    /// Without eviction the limiter fills up and stays full, and from then on
    /// every new client shares one window. Better refused when the server is
    /// built than found out from that.
    fn requires_background(&self) -> bool {
        true
    }

    /// `GET /_/rate-limit`. Totals only: it is served to anybody who can reach
    /// the API, so it says nothing about any one client.
    fn routes(&self) -> Option<(String, Router<Arc<AppState>>)> {
        let limiter = self.limiter.clone();
        let status = move || async move { Json(status(&limiter)) };
        Some((
            "/_/rate-limit".to_string(),
            Router::new().route("/", get(status)),
        ))
    }

    /// Count every request the server gets, the status route's own included.
    fn layer(&self, router: Router) -> Router {
        router.layer(middleware::from_fn_with_state(
            Enforcer::new(self.limiter.clone()),
            enforce,
        ))
    }

    /// Evict ended windows, once per window. A client is therefore remembered
    /// for at most two.
    fn background(&self, _ctx: PluginContext) -> Option<BackgroundTask> {
        let limiter = self.limiter.clone();
        Some(Box::pin(async move {
            let mut ticks = tokio::time::interval(limiter.window());
            loop {
                ticks.tick().await;
                let evicted = limiter.evict_stale(Instant::now());
                tracing::debug!("Rate limit: evicted {evicted} stale client(s)");
            }
        }))
    }
}

fn status(limiter: &Limiter) -> serde_json::Value {
    let now = limiter.snapshot();
    serde_json::json!({
        "limit": limiter.limit(),
        "window_seconds": limiter.window().as_secs(),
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
        let plugin = RateLimit::new(1, Duration::from_secs(60));
        let app = plugin.layer(Router::new().fallback(|| async { "served" }));
        for _ in 0..3 {
            let request = Request::new(Body::empty());
            app.clone().oneshot(request).await.unwrap();
        }
        let expected = serde_json::json!({
            "limit": 1,
            "window_seconds": 60,
            "clients": 1,
            "allowed": 1,
            "refused": 2,
        });
        assert_eq!(status(&plugin.limiter), expected);
    }
}
