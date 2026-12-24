//! An audit log: who asked the API for which write, and how it ended.
//!
//! One row in `postrust.audit_log` for each write the API was asked for, over
//! REST, GraphQL and GraphQL over a WebSocket: when, by whom, what, and the
//! outcome. [`AuditLog`] is the plugin a binary adds.
//!
//! ```text
//! request ──▶ API ──▶ answer
//!              │ observed, once answered
//!              ▼
//!        bounded queue ──batches──▶ postrust.audit_log
//! ```
//!
//! # Best effort
//!
//! A row is written after the request was answered and apart from it, so that
//! logging neither slows a request nor fails one. The price is that a row can
//! be lost, though never written twice:
//!
//! - when the server stops or dies with rows in the queue, which is up to a
//!   fraction of a second of them while the database keeps up, and
//! - when the queue is full, because the database does not keep up or cannot
//!   be reached. Those are counted and logged; see [`AuditLog::stats`].
//!
//! There is no strict mode, in which a request that cannot be logged is
//! refused. The write is committed before its outcome is known here, so all
//! such a mode could promise is a row about an intention. Where the record has
//! to be exactly as durable as the change, make it with a trigger on the
//! table, in the transaction of the change.
//!
//! # What is and is not logged
//!
//! The README has the whole list. In short: never a body, a variable, a query
//! string, a header, a token or the admin secret; reads only with
//! [`AuditLog::reads`]; and nothing that does not go through the API, which
//! includes SQL sent straight to the database and the routes of plugins.
//!
//! # The server does not run DDL
//!
//! [`sql`] generates it and a migration applies it, as for the other plugins.
//! The role the server connects as gets to add rows and nothing else: it can
//! neither read the log nor change what is in it.

mod entry;
mod plugin;
mod preflight;
mod retention;
pub mod sql;
mod writer;

pub use plugin::{AuditLog, AuditStats};
pub use sql::InvalidRole;

/// The schema the log is in. One the API must not serve.
pub const SCHEMA: &str = "postrust";

/// Compiles the examples in the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;
