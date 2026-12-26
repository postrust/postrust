//! Postrust's API behind a rate limit, as a worked example of a plugin.
//!
//! Serves everything the `postrust` binary serves, configured from the same
//! `PGRST_*` environment variables, and answers 429 to a client that has made
//! too many requests: each user by what their verified token says, and each
//! address besides. Run it with:
//!
//! ```text
//! export PGRST_DB_URI=postgres://...
//! export RATE_LIMIT_REQUESTS=5 RATE_LIMIT_WINDOW_SECS=30
//! cargo run --manifest-path examples/plugin-rate-limit/Cargo.toml
//! curl localhost:3000/_/rate-limit
//! for i in 1 2 3 4 5 6; do curl -i localhost:3000/api; done
//! ```
//!
//! All of it is one plugin, added with one call. `plugin` says what it is made
//! of, `layer` counts every request and has the server ask it about every
//! caller, and `limiter` is the counting itself. See `docs/plugins.md` for a
//! walkthrough.
//!
//! Teaching material, not a production limiter. The counters are in this
//! process's memory: a restart forgets them, and three replicas allow three
//! times the limit. `layer` says what else it does not protect against.

mod layer;
mod limiter;
mod plugin;

use anyhow::Context;
use plugin::RateLimit;
use postrust_server::{Builder, Host};
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::time::Duration;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(
            std::env::var("RUST_LOG").unwrap_or_else(|_| "info".to_string()),
        ))
        .init();

    let config = postrust_core::AppConfig::try_from_env()?;
    let addr = format!("{}:{}", config.server_host, config.server_port);

    let limit = positive("RATE_LIMIT_REQUESTS", 60)?;
    // Looser by default, since many users can be behind one address.
    let per_address = positive("RATE_LIMIT_ADDRESS_REQUESTS", limit.saturating_mul(10))?;
    let window = Duration::from_secs(positive("RATE_LIMIT_WINDOW_SECS", 60)?.into());

    let app = Builder::new(config, Host::SERVER)
        .plugin(RateLimit::new(limit, per_address, window))
        .build()
        .await?;

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("Listening on http://{}", addr);
    // With the peer's address, which the layer counts requests by.
    // `axum::serve(listener, app.router)` would leave it out, and everybody
    // would share one window.
    let service = app
        .router
        .into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, service).await?;
    Ok(())
}

/// The number `name` is set to, or `default`.
///
/// Zero is refused with everything else that is not a count: no requests at
/// all, or a window that has always ended, is a mistake rather than a limit.
fn positive(name: &str, default: u32) -> anyhow::Result<u32> {
    match std::env::var(name) {
        Ok(value) => value
            .parse::<NonZeroU32>()
            .map(NonZeroU32::get)
            .with_context(|| format!("{name} must be a whole number above zero, not {value:?}")),
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(e) => Err(e).with_context(|| format!("could not read {name}")),
    }
}
