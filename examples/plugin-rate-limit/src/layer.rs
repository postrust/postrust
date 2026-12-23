//! The middleware that sees every request, which `Plugin::layer` puts in place.
//!
//! # Who a client is
//!
//! A layer around the whole application runs before anything has verified a
//! token, so the role and the claims are not there to key on. What is there is
//! what the client sent and where it sent it from:
//!
//! - the `Authorization` header, hashed, where there is one;
//! - otherwise the address the connection came from;
//! - otherwise, where the server was not told the address, one window shared
//!   by everybody.
//!
//! That is fair between clients that behave, and no defence against one that
//! does not. The header is unverified, so a client that sends a different
//! made-up token each time gets a new window each time, until the limiter is
//! full and every newcomer shares one. A client whose token is refreshed
//! starts a new window too. And behind a reverse proxy the address is the
//! proxy's, so everybody without a token shares a window; `X-Forwarded-For` is
//! not read, because a client can write it.

use crate::limiter::{ClientKey, Decision, Limiter};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use std::hash::{BuildHasher, RandomState};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Paths a probe polls, which are never counted: an orchestrator refused its
/// health check restarts a server that is only busy.
const PROBES: &[&str] = &["/healthz", "/_/health", "/_/ready"];

/// What the middleware needs: the counters it shares with the rest of the
/// plugin, and the key credentials are hashed with.
#[derive(Clone)]
pub struct Enforcer {
    limiter: Arc<Limiter>,
    /// Keyed at random when the process starts, so nobody outside it can work
    /// out a header that shares another client's window.
    hasher: RandomState,
}

impl Enforcer {
    pub fn new(limiter: Arc<Limiter>) -> Self {
        Enforcer {
            limiter,
            hasher: RandomState::new(),
        }
    }

    fn key(&self, request: &Request) -> ClientKey {
        if let Some(credential) = request.headers().get(header::AUTHORIZATION) {
            return ClientKey::Credential(self.hasher.hash_one(credential.as_bytes()));
        }
        // Put there by `into_make_service_with_connect_info`; see `main`.
        match request.extensions().get::<ConnectInfo<SocketAddr>>() {
            Some(ConnectInfo(peer)) => ClientKey::Peer(peer.ip()),
            None => ClientKey::Shared,
        }
    }
}

/// Serve the request, or answer 429 in its place.
pub async fn enforce(State(enforcer): State<Enforcer>, request: Request, next: Next) -> Response {
    if PROBES.contains(&request.uri().path()) {
        return next.run(request).await;
    }
    let key = enforcer.key(&request);
    match enforcer.limiter.check(key, Instant::now()) {
        Decision::Allowed => next.run(request).await,
        Decision::Refused { retry_after } => too_many_requests(retry_after),
    }
}

/// The refusal, in the shape the API's own errors have.
///
/// Made outside the server's CORS layer, so it carries no CORS headers: a
/// browser on another origin reports a network error rather than a 429.
fn too_many_requests(retry_after: Duration) -> Response {
    // Whole seconds, rounded up: rounded down, a client that waits exactly as
    // long as it was told to is refused again.
    let seconds = retry_after.as_millis().div_ceil(1000).max(1);
    let body = serde_json::json!({
        "code": "RATE_LIMITED",
        "message": "Too many requests",
        "details": null,
        "hint": format!("Retry in {seconds}s"),
    });
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, seconds.to_string())],
        Json(body),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::RateLimit;
    use axum::body::Body;
    use axum::Router;
    use postrust_server::Plugin;
    use tower::ServiceExt;

    /// One request per client, so the second is the one refused. Wrapped by
    /// the plugin itself, as `Builder::build` does it.
    fn app() -> Router {
        let router = Router::new().fallback(|| async { "served" });
        RateLimit::new(1, Duration::from_secs(60)).layer(router)
    }

    async fn send(app: &Router, path: &str, token: Option<&str>, peer: Option<&str>) -> Response {
        let mut request = Request::get(path);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        if let Some(peer) = peer {
            let peer: SocketAddr = peer.parse().unwrap();
            request = request.extension(ConnectInfo(peer));
        }
        let request = request.body(Body::empty()).unwrap();
        app.clone().oneshot(request).await.unwrap()
    }

    #[tokio::test]
    async fn a_refusal_is_429_and_says_when_to_retry() {
        let app = app();
        assert_eq!(
            send(&app, "/", Some("a"), None).await.status(),
            StatusCode::OK
        );
        let refused = send(&app, "/", Some("a"), None).await;
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        let seconds: u64 = refused.headers()[header::RETRY_AFTER]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1..=60).contains(&seconds), "{seconds}");
    }

    #[tokio::test]
    async fn a_client_is_its_credential_then_its_address() {
        let app = app();
        let first = [
            (Some("a"), Some("192.0.2.1:1000")),
            (Some("b"), Some("192.0.2.1:1000")),
            (None, Some("192.0.2.1:1000")),
            (None, Some("192.0.2.2:1000")),
            (None, None),
        ];
        for (token, peer) in first {
            let status = send(&app, "/", token, peer).await.status();
            assert_eq!(status, StatusCode::OK, "{token:?} {peer:?}");
        }
        // The same client from another port, and the same token from another
        // address.
        let again = [
            (None, Some("192.0.2.1:2000")),
            (Some("a"), Some("192.0.2.9:1000")),
        ];
        for (token, peer) in again {
            let status = send(&app, "/", token, peer).await.status();
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{token:?} {peer:?}");
        }
    }

    #[tokio::test]
    async fn probes_are_never_refused() {
        let app = app();
        for _ in 0..3 {
            for path in PROBES {
                assert_eq!(send(&app, path, None, None).await.status(), StatusCode::OK);
            }
        }
    }

    #[test]
    fn retry_after_is_rounded_up() {
        let response = too_many_requests(Duration::from_millis(1200));
        assert_eq!(response.headers()[header::RETRY_AFTER], "2");
        let response = too_many_requests(Duration::from_nanos(1));
        assert_eq!(response.headers()[header::RETRY_AFTER], "1");
    }
}
