//! Event triggers: a row is written, a webhook is told.
//!
//! At least once, with retries, and across a restart. That last part is why
//! this is not built on `LISTEN`/`NOTIFY` the way subscriptions are: a
//! notification sent while nobody listens is gone, and its payload is capped
//! at 8000 bytes. Here the change is written to an outbox table in the same
//! transaction as the row, and `NOTIFY` only says "there is something to
//! deliver".
//!
//! ```text
//! INSERT/UPDATE/DELETE ──trigger──▶ postrust.event_log ──worker──▶ webhook
//!                                          │                          │
//!                                          └── postrust.event_invocation_log
//! ```
//!
//! | module | what it holds |
//! |---|---|
//! | [`config`] | what a trigger is: table, operations, webhook, retries |
//! | [`sql`] | the DDL an operator applies: the outbox tables and the triggers |
//! | [`payload`] | the body a webhook receives, in Hasura's shape |
//! | [`worker`] | claiming, delivering, retrying |
//!
//! The server never runs DDL. [`sql`] generates it and a migration applies
//! it, because the role the server connects as should not be able to create
//! triggers. What the server does do is look, when it starts: without the
//! outbox, or the rights to use it, it refuses to.
//!
//! # PostgreSQL 13 or later is required
//!
//! The rest of Postrust runs on 12. This crate does not: the outbox's ids come
//! from `gen_random_uuid()`, which is built in from 13 on.
//!
//! # Delivery
//!
//! "At least once" means a webhook can see an event twice: when the server
//! stops between the answer and the record of it, say. The `id` in the body is
//! the same on every delivery of one event, and is what to deduplicate on.
//! Events are not delivered in order.
//!
//! An update that changes nothing is not an event. See
//! [`sql::create_trigger_sql`] for what counts as a change.
//!
//! # The webhook sees the whole token
//!
//! `event.session_variables` says who made the change:
//!
//! | the write came from | `session_variables` holds |
//! |---|---|
//! | GraphQL | Hasura's session variables, `x-hasura-*` |
//! | REST | every claim of the verified token, as it was verified |
//! | anything else | `null`, unless it set `hasura.session` or `request.jwt.claims` itself |
//!
//! For REST that is the token's whole payload and not a selection: `sub`,
//! `email`, `exp`, and whatever private claims the issuer adds. The token's
//! signature is not in it, so a webhook cannot use it to act as the user, but
//! it does read everything the token says about them. The same document is kept
//! in `postrust.event_log`, and in the logged request of every attempt in
//! `postrust.event_invocation_log`. So point a trigger only at a webhook that
//! may know all of it, and keep out of the token what no webhook should.

pub mod config;
mod outbound;
pub mod payload;
mod plugin;
mod preflight;
pub mod sql;
pub mod worker;

pub use config::{ConfigError, EventTrigger, Header, Operation, RetryPolicy};
pub use plugin::EventTriggers;
pub use worker::Worker;

/// The schema the outbox tables live in.
pub const SCHEMA: &str = "postrust";
/// The channel a capture trigger notifies on, to wake the worker.
pub const WAKE_CHANNEL: &str = "postrust_events";
