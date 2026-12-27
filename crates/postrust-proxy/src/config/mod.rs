//! Configuration types and loaders for the proxy.
//!
//! Supports both file-based (TOML) and database-backed configuration.
//!
//! What is in the database is reloaded while the proxy runs; see
//! [`crate::reload`]. What is in the file is read once, at start-up.

mod database;
mod file;
mod types;

pub use database::{
    delete_route, delete_upstream, load_from_database, load_routes, load_upstreams, save_route,
    save_upstream,
};
pub(crate) use database::{lb_strategy_from, load_from_connection};
pub use file::load_from_file;
pub use types::*;

impl ProxyConfig {
    /// Check what would otherwise first be noticed as a request failing: that
    /// every backend's TLS settings make sense, and its CA file can be read.
    pub fn validate(&self) -> crate::ProxyResult<()> {
        self.upstreams
            .iter()
            .flat_map(|upstream| &upstream.backends)
            .try_for_each(crate::connect::check_backend_tls)
    }
}
