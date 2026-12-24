//! GraphQL support for Postrust.
//!
//! This crate provides GraphQL API generation from PostgreSQL schema,
//! including queries, mutations, and subscriptions.

#![warn(missing_docs)]

pub mod allowlist;
pub mod error;
pub mod extension;
pub mod scalar;
pub mod types;
pub mod validate;

pub mod input;
pub mod resolver;
pub mod schema;
pub mod subscription;

pub mod context;
mod grants;
pub mod handler;
pub mod hasura;
pub(crate) mod joined;
pub mod names;
pub mod role;

// Re-exports
pub use error::GraphQLError;
pub use extension::{
    ParentRow, RootField, Rows, RowsKey, SchemaExtender, SchemaExtension, Scope,
    SubscriptionRootField, TableField,
};

/// The GraphQL library the schema is built with, for whoever writes a
/// [`SchemaExtension`]: its fields and types are this library's, and have to
/// be this version's.
pub use async_graphql;
pub use types::GraphQLType;
