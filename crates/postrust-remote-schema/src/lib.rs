//! Remote schemas for Postrust: the root fields of another GraphQL server,
//! served beside the ones generated from the database.
//!
//! [`RemoteSchemas`] is a [`Plugin`](postrust_server::Plugin). It introspects
//! each configured [`RemoteSchema`] at start-up, adds what it finds to the
//! GraphQL schema of the roles it is meant for, and answers those fields by
//! forwarding the part of the query under them.
//!
//! What it does, what it refuses and what it leaves out are in the crate's
//! README.

#![warn(missing_docs)]
#![forbid(unsafe_code)]

mod client;
mod config;
mod document;
mod headers;
mod introspection;
pub mod metadata;
mod plugin;
mod preset;
mod resolve;
mod subset;
mod types;

#[cfg(test)]
mod tests;

pub use config::{
    ConfigError, RemoteSchema, DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_TIMEOUT, MAX_TIMEOUT,
};
pub use metadata::{HasuraRemoteSchemas, IgnoredSetting, MetadataError, RefusedRemote};
pub use plugin::{RemoteSchemaError, RemoteSchemas};

/// The README's example, compiled with the documentation tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;
