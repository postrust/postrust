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
//! Webhooks are also called on a schedule ([`CronTrigger`]) or once at a given
//! time ([`ScheduledEvent`]), from a table of their own and by the same
//! machinery:
//!
//! ```text
//! cron trigger ──next 100 slots──▶ postrust.scheduled_event ──worker──▶ webhook
//! one-off event ─────────────────────────▲
//! ```
//!
//! | module | what it holds |
//! |---|---|
//! | [`config`] | what a trigger is: table, operations, webhook, retries |
//! | [`schedule`] | what a cron trigger and a one-off event are, and what a schedule may be |
//! | [`sql`] | the DDL an operator applies: the outbox tables and the triggers |
//! | [`payload`] | the body a webhook receives, in Hasura's shape |
//! | [`worker`] | claiming, delivering, retrying |
//! | [`metadata`] | reading triggers from exported Hasura metadata |
//!
//! [`RequestTransform`] and [`ResponseTransform`] change what a webhook is sent
//! and what is logged of its answer.
//!
//! [`EventTriggers`] is the plugin a binary adds. Its documentation has the
//! admin routes, who may use them, and how long events are kept.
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
//! # Scheduled deliveries
//!
//! At least once per slot of a cron trigger, and never two slots as one. Every
//! server writes the coming slots down, in a table where a trigger has one row
//! per time, so however many servers there are a slot is delivered by one of
//! them; the row's `id` is what to deduplicate on, as above.
//!
//! A slot that passed while every server was down is delivered late if it is
//! within the trigger's `tolerance_seconds`, and dropped as `dead` if not. That
//! goes for those already written down, the 100 next ones; later ones are
//! skipped. A trigger that is no longer configured does not fire, and one whose
//! schedule changed drops what it had not attempted yet. [`EventTriggers`] and
//! [`sql::drop_cron_trigger_sql`] have the rest.
//!
//! # What is kept
//!
//! Everything, unless told otherwise: a delivered event stays in the outbox
//! with the rows it carried, until [`EventTriggers::keep_delivered_for`] says
//! for how long. An event out of retries is `dead`, and stays until it is
//! redelivered or [`EventTriggers::keep_dead_for`] says otherwise.
//!
//! # What is logged
//!
//! Every attempt that did not deliver, every event given up on and every
//! cleanup that deleted something, through `tracing` and with the fields
//! `trigger`, `event_id`, `attempt` and `status`; a delivery is logged at
//! debug. A webhook's URL, a header's value and a row's contents are in none
//! of them, nor is the URL as it was written, which may have a credential
//! beside its `{{NAME}}` templates. In the invocation log, a response that
//! repeats the URL, a header or what a variable held as it was sent has it
//! masked, unless it is shorter than 8 bytes.
//!
//! # What is measured
//!
//! With the `otel` feature, deliveries, how long they took, the backlog,
//! deletions and events made by hand, through OpenTelemetry's global meter. Call
//! `postrust_server::otel::init_metrics` before building the application: what
//! is built without a meter provider in place is never measured. The README
//! lists the metrics.
//!
//! # What is an event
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

mod admin;
pub mod config;
mod delivery;
pub mod metadata;
#[cfg(feature = "otel")]
mod metrics;
#[cfg(not(feature = "otel"))]
#[path = "metrics_off.rs"]
mod metrics;
mod outbound;
pub mod payload;
mod plugin;
mod preflight;
mod retention;
pub mod schedule;
mod scheduler;
pub mod sql;
mod template;
pub mod worker;

pub use config::{ConfigError, EventTrigger, Header, Operation, RetryPolicy};
pub use metadata::{
    HasuraTriggers, IgnoredSetting, MetadataError, SkipReason, SkippedTrigger, TriggerKind,
};
pub use plugin::EventTriggers;
pub use postrust_webhook_transform::{RequestTransform, ResponseTransform, TemplateError};
pub use schedule::{CronTrigger, ScheduleRetryPolicy, ScheduledEvent};
pub use scheduler::{Cancellation, ScheduleError};
pub use worker::Worker;

/// The schema the outbox tables live in.
pub const SCHEMA: &str = "postrust";
/// The channel a capture trigger notifies on, to wake the worker.
pub const WAKE_CHANNEL: &str = "postrust_events";

/// Compiles the examples in the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;
