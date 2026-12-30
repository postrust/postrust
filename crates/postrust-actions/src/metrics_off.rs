//! `metrics` without the `otel` feature. Nothing is measured, counted or asked
//! of the database, and the calls to these compile to nothing.

use crate::config::Action;
use sqlx::PgPool;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Ok,
    Refused,
    Failed,
    TimedOut,
    BadAnswer,
}

pub(crate) struct Call;

impl Call {
    pub(crate) fn start(_: &Action) -> Self {
        Call
    }

    pub(crate) fn end(self, _: Outcome) {}

    pub(crate) fn not_sent(self) {}
}

pub(crate) fn start() {}

pub(crate) fn abandoned(_: Option<&str>) {}

pub(crate) async fn watch(_: &PgPool, _: &[String]) {}
