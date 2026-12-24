//! Hasura actions for Postrust: query and mutation fields of your own,
//! answered by an HTTP handler.
//!
//! [`Actions`] is a [`Plugin`](postrust_server::Plugin). It adds a root field
//! for each [`Action`] to the GraphQL schema of the roles that may use it,
//! sends the field's arguments to the action's handler in the form Hasura
//! sends them, and checks what comes back against the type the action
//! declares. Both can be changed on the way, with Hasura's transforms:
//! [`RequestTransform`] and [`ResponseTransform`].
//!
//! An [asynchronous](Action::asynchronous) one answers with an id at once. Its
//! call is written to a table in the mutation's transaction, made by a
//! background task, and its result asked for with the id. The table is the
//! operator's to create, with [`sql`].
//!
//! What it does, what it refuses and where it differs from Hasura are in the
//! crate's README.

#![warn(missing_docs)]
#![forbid(unsafe_code)]

mod answer;
mod client;
mod config;
mod custom;
mod headers;
mod log;
pub mod metadata;
mod payload;
mod plugin;
mod preflight;
pub mod sql;
mod transform;
mod worker;

#[cfg(test)]
mod tests;

pub use config::{
    Action, ActionKind, ConfigError, DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_TIMEOUT, MAX_TIMEOUT,
};
pub use custom::{CustomType, EnumType, InputType, ObjectType, ScalarType, TableRelationship};
pub use metadata::{HasuraActions, IgnoredSetting, MetadataError, RefusedEntry};
pub use plugin::Actions;
pub use postrust_kriti::Error as TemplateError;
pub use transform::{RequestTransform, ResponseTransform};

/// The README's example, compiled with the documentation tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;
