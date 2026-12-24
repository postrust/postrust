//! `metrics` without the `otel` feature. Nothing is measured, counted or asked
//! of the database, and the calls to these compile to nothing.

use crate::delivery::{Kind, Outcome};
use sqlx::PgPool;

#[derive(Clone, Copy)]
pub(crate) struct Took;

impl Took {
    pub(crate) const NOTHING: Took = Took;
}

pub(crate) struct Clock;

impl Clock {
    pub(crate) fn start() -> Self {
        Clock
    }

    pub(crate) fn stop(self) -> Took {
        Took
    }
}

pub(crate) fn start() {}

pub(crate) fn attempted(_: Kind, _: &str, _: Outcome, _: Took) {}

pub(crate) fn deleted(_: Kind, _: &str, _: &'static str, _: u64) {}

pub(crate) fn invoked(_: &str) {}

pub(crate) async fn watch(_: PgPool, _: Vec<(Kind, String)>) {}
