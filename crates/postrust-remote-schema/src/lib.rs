//! Remote schemas for Postrust: the root fields of another GraphQL server,
//! served beside the ones generated from the database.
//!
//! [`RemoteSchemas`] is a [`Plugin`](postrust_server::Plugin). It introspects
//! each configured [`RemoteSchema`] at start-up, adds what it finds to the
//! GraphQL schema of the roles it is meant for, and answers those fields by
//! forwarding the part of the query under them. A [`RemoteRelationship`] puts
//! one of them on the rows of a table, a [`RemoteTypeRelationship`] the rows of
//! a table on one of the remote's types, and a [`RemoteToRemoteRelationship`] a
//! field of one remote on a type of another.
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
mod joined;
mod lookup;
pub mod metadata;
mod plugin;
mod preset;
mod relationship;
mod resolve;
mod subset;
mod types;

#[cfg(test)]
mod tests;

pub use config::{
    ConfigError, RemoteSchema, DEFAULT_BATCH_SIZE, DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_TIMEOUT,
    MAX_TIMEOUT,
};
pub use joined::{RemoteToRemoteRelationship, RemoteTypeRelationship};
pub use metadata::{HasuraRemoteSchemas, IgnoredSetting, MetadataError, RefusedRemote};
pub use plugin::{RemoteSchemaError, RemoteSchemas};
pub use relationship::RemoteRelationship;

/// The README's example, compiled with the documentation tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;
