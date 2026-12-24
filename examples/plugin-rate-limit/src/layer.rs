//! The middleware that sees every request, which `Plugin::layer` puts in place,
//! and the gate it leaves on each one.
//!
//! # Two limits, in two places
//!
//! A layer around the whole application runs before anything has verified a
//! token. A limit for each user cannot be kept there: whatever it read from
//! the token would be the client's own word, and a client that made up a new
//! token each time would get a new window each time. So each of the two limits
//! is kept where what it goes by is known:
//!
//! - **by caller, in a gate.** [`admit`] has the server ask about each
//!   operation once it has verified who sent it, and before it runs. A user is
//!   the same user with a refreshed token, or with a token from another device.
//! - **by address, in the layer.** The gate is never asked about a caller who
//!   was refused, so somebody guessing at tokens would not be counted at all.
//!   The address is known without believing anything the client sent.
//!
//! The second is the looser one, since an office of users has one address.
//! Behind a reverse proxy *everybody* has one, the proxy's: there, keep this
//! limit at the proxy and set it high here. `X-Forwarded-For` is not read,
//! because a client can write it.

use crate::limiter::{Decision, Limiter};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use postrust_server::observe::{admit, Identity, Refusal};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Paths a probe polls, which are never counted: an orchestrator refused its
/// health check restarts a server that is only busy.
const PROBES: &[&str] = &["/healthz", "/_/health", "/_/ready"];

/// Shown to the client as `code`, whichever of the two limits it met.
const CODE: &str = "RATE_LIMITED";

/// Whose operations are counted together, once the server has verified them.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Caller {
    /// By id and not by role: one who may take several roles would otherwise
    /// have a window for each.
    User(String),
    /// Nobody in particular, so there is only the address to go by.
    Anonymous(Option<IpAddr>),
}

impl Caller {
    /// `None` for the admin secret, which is not limited: whoever holds it is
    /// a service of yours, and can name any user it likes.
    fn of(who: &Identity, peer: Option<IpAddr>) -> Option<Self> {
        if who.admin_secret {
            return None;
        }
        let id = who.user_id.as_ref().or(who.subject.as_ref());
        Some(match id {
            Some(id) => Caller::User(id.clone()),
            None => Caller::Anonymous(peer),
        })
    }
}

/// The two limits. Counted apart, so that a flood of addresses cannot use up
/// the room there is for telling users from one another.
#[derive(Clone)]
pub struct Limits {
    pub callers: Arc<Limiter<Caller>>,
    pub addresses: Arc<Limiter<IpAddr>>,
}

/// Count the request by its address, and have its operations counted by their
/// caller.
pub async fn enforce(State(limits): State<Limits>, mut request: Request, next: Next) -> Response {
    if PROBES.contains(&request.uri().path()) {
        return next.run(request).await;
    }
    // Put there by `into_make_service_with_connect_info`; see `main`.
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(peer)| peer.ip());
    if let Decision::Refused { retry_after } = limits.addresses.check(peer, Instant::now()) {
        return too_many_requests(retry_after);
    }

    let callers = limits.callers;
    admit(request.extensions_mut(), move |operation| {
        // Always there: the server asks only about a verified caller.
        let Some(who) = &operation.identity else {
            return Ok(());
        };
        match Caller::of(who, peer) {
            Some(caller) => count(&callers, caller, Instant::now()),
            None => Ok(()),
        }
    });
    next.run(request).await
}

/// Count one operation of `caller`, or say why it may not run.
fn count(callers: &Limiter<Caller>, caller: Caller, now: Instant) -> Result<(), Refusal> {
    match callers.check(Some(caller), now) {
        Decision::Allowed => Ok(()),
        Decision::Refused { retry_after } => {
            let seconds = whole_seconds(retry_after);
            // In the message too: a GraphQL error has no `Retry-After`.
            let message = format!("Too many requests, retry in {seconds}s");
            Err(Refusal::new(429, message).code(CODE).retry_after(seconds))
        }
    }
}

/// The layer's own refusal, in the shape the API's errors have.
///
/// Made outside the server's CORS layer, so it carries no CORS headers: a
/// browser on another origin reports a network error rather than a 429. The
/// gate's refusal is the API's response, and does carry them.
fn too_many_requests(retry_after: Duration) -> Response {
    let seconds = whole_seconds(retry_after);
    let body = serde_json::json!({
        "code": CODE,
        "message": format!("Too many requests, retry in {seconds}s"),
        "details": null,
        "hint": null,
    });
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, seconds.to_string())],
        Json(body),
    )
        .into_response()
}

/// Rounded up: rounded down, a client that waits exactly as long as it was
/// told to is refused again.
fn whole_seconds(wait: Duration) -> u64 {
    wait.as_secs() + u64::from(wait.subsec_nanos() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::RateLimit;
    use axum::body::Body;
    use axum::Router;
    use postrust_server::Plugin;
    use tower::ServiceExt;

    const WINDOW: Duration = Duration::from_secs(60);

    /// One request per address, so the second is the one refused. Wrapped by
    /// the plugin itself, as `Builder::build` does it. There is no API behind
    /// it to ask the gate, whose half is tested by calling `count`.
    fn app() -> Router {
        let router = Router::new().fallback(|| async { "served" });
        RateLimit::new(1, 1, WINDOW).layer(router)
    }

    async fn send(app: &Router, path: &str, token: &str, peer: Option<&str>) -> Response {
        let mut request =
            Request::get(path).header(header::AUTHORIZATION, format!("Bearer {token}"));
        if let Some(peer) = peer {
            let peer: SocketAddr = peer.parse().unwrap();
            request = request.extension(ConnectInfo(peer));
        }
        let request = request.body(Body::empty()).unwrap();
        app.clone().oneshot(request).await.unwrap()
    }

    #[tokio::test]
    async fn a_made_up_token_does_not_get_a_window_of_its_own() {
        let app = app();
        for peer in [Some("192.0.2.1:1000"), Some("192.0.2.2:1000"), None] {
            let status = send(&app, "/", "a", peer).await.status();
            assert_eq!(status, StatusCode::OK, "{peer:?}");
        }
        // The first address again, from another port and with another token.
        let refused = send(&app, "/", "b", Some("192.0.2.1:2000")).await;
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        let seconds: u64 = refused.headers()[header::RETRY_AFTER]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1..=60).contains(&seconds), "{seconds}");
    }

    #[tokio::test]
    async fn probes_are_never_refused() {
        let app = app();
        for _ in 0..3 {
            for path in PROBES {
                assert_eq!(send(&app, path, "a", None).await.status(), StatusCode::OK);
            }
        }
    }

    #[test]
    fn a_caller_over_the_limit_is_refused_and_told_when_to_retry() {
        let callers = Limiter::new(1, WINDOW, 10);
        let user = |id: &str| Caller::User(id.to_string());
        let now = Instant::now();
        assert_eq!(count(&callers, user("7"), now), Ok(()));
        assert_eq!(count(&callers, user("8"), now), Ok(()));
        assert_eq!(count(&callers, Caller::Anonymous(None), now), Ok(()));

        let later = now + Duration::from_millis(29_500);
        let refusal = count(&callers, user("7"), later).unwrap_err();
        assert_eq!((refusal.status, refusal.code.as_str()), (429, CODE));
        assert_eq!(refusal.retry_after, Some(31));
    }

    #[test]
    fn the_wait_is_rounded_up() {
        assert_eq!(whole_seconds(Duration::from_millis(1200)), 2);
        assert_eq!(whole_seconds(Duration::from_nanos(1)), 1);
        assert_eq!(whole_seconds(WINDOW), 60);
    }
}
