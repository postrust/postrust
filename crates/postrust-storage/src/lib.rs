//! Files: their bytes in an S3-compatible bucket, and who may touch them
//! decided by the permissions of a table.
//!
//! [`Storage`] is the plugin a binary adds. A file is a row of
//! `storage.files`, and the rules for it are the ones the server already has
//! for that table: a caller may upload if they may insert the row, download
//! if they may select it, and delete if they may delete it.
//!
//! ```text
//! client ──POST /files──▶ server ──insert, as the caller──▶ storage.files
//!    │  ◀──presigned PUT──┘
//!    ├──bytes───────────────────────────────▶ bucket: _uploads/<random>
//!    └──POST /files/{id}/complete──▶ server ──copy──▶ bucket: <bucket>/<random>
//! ```
//!
//! # How a caller's permissions are applied
//!
//! Row filters, column presets and checks in a permission document are applied
//! by the GraphQL layer and by nothing else. PostgreSQL does not know of them,
//! so SQL run with the caller's role and claims set would not obey them. So
//! nothing here decides, or runs such SQL: each route sends the server's own
//! `/v1/graphql` an operation, in the process, with the caller's own headers.
//! What the caller could not do there, they cannot do here. The table's
//! grants and row-level security apply as well, as they do to any GraphQL
//! operation.
//!
//! What the server then does as itself is what no caller may: read which
//! object a file is in, and mark it uploaded.
//!
//! # Objects are not the caller's to name
//!
//! Which object belongs to which file is in `postrust.storage_objects`, which
//! callers have no rights on, under names made here. Nothing a caller can
//! write to `storage.files` leads to an object that was not uploaded for that
//! row.
//!
//! # The server does not run DDL
//!
//! [`sql`] generates it and a migration applies it, as for the other plugins.

mod caller;
mod error;
mod file;
mod plugin;
mod preflight;
mod routes;
pub mod s3;
pub mod sql;
mod store;
mod sweep;

pub use caller::GraphqlNames;
pub use plugin::Storage;
pub use s3::{Credentials, InvalidS3, S3};
pub use sql::InvalidRole;
pub use sweep::Swept;

/// The schema of the tables callers have permissions on. One the API serves.
pub const SCHEMA: &str = "storage";

/// The schema of the server's own table. One the API must not serve.
pub const PRIVATE_SCHEMA: &str = "postrust";

/// Compiles the examples in the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;
