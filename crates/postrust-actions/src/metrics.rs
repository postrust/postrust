//! What is counted and timed, with the `otel` feature. The README lists it.
//!
//! Recorded through OpenTelemetry's global meter, which is the server's once
//! `postrust_server::otel::init_metrics` has been called. An instrument is tied
//! to the provider there was when it was made, and one made before there was
//! any records nothing for ever. So they are made by [`start`], which building
//! the application calls, and not when the plugin is.
//!
//! `metrics_off` is this module without the feature: the same functions, empty.

use crate::config::{Action, ActionKind};
use crate::log;
use opentelemetry::metrics::{Counter, Histogram, Meter};
use opentelemetry::{global, InstrumentationScope, KeyValue};
use sqlx::PgPool;
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tracing::debug;

const CALLS: &str = "postrust.actions.calls";
const CALL_DURATION: &str = "postrust.actions.call.duration";
const BACKLOG: &str = "postrust.actions.backlog";
const ABANDONED: &str = "postrust.actions.abandoned";

/// Seconds. The server's own for requests, and on past them: a handler has half
/// a minute unless its action says otherwise.
const DURATION_BOUNDARIES: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0,
];

/// How often the backlog is counted while somebody reads it.
const COUNT_EVERY: Duration = Duration::from_secs(15);

/// How long after it was last read the backlog is still counted. Beyond any
/// usual interval between two scrapes, so that each finds a recent figure.
const READ_WITHIN: Duration = Duration::from_secs(5 * 60);

/// How old a figure may be and still be reported. None is better than one from
/// before the database went away.
const FRESH: Duration = Duration::from_secs(60);

/// The most calls of one action that are counted, so that a count costs no more
/// than this however long the queue is.
const COUNT_AT_MOST: i64 = 100_000;

static INSTRUMENTS: OnceLock<Instruments> = OnceLock::new();
static COUNTED: Counted = Counted::new();

struct Instruments {
    calls: Counter<u64>,
    duration: Histogram<f64>,
    abandoned: Counter<u64>,
}

/// Make the instruments, if they are not there yet.
pub(crate) fn start() {
    INSTRUMENTS.get_or_init(|| {
        let scope = InstrumentationScope::builder(env!("CARGO_PKG_NAME"))
            .with_version(env!("CARGO_PKG_VERSION"))
            .build();
        Instruments::new(&global::meter_with_scope(scope), &COUNTED)
    });
}

impl Instruments {
    fn new(meter: &Meter, counted: &'static Counted) -> Self {
        meter
            .u64_observable_gauge(BACKLOG)
            .with_unit("{call}")
            .with_description("Calls of asynchronous actions that wait to be made.")
            .with_callback(|observer| {
                for (action, calls) in counted.read() {
                    observer.observe(calls, &[KeyValue::new("action", action)]);
                }
            })
            .build();
        Instruments {
            calls: meter
                .u64_counter(CALLS)
                .with_unit("{call}")
                .with_description("Calls of actions, by what came of them.")
                .build(),
            duration: meter
                .f64_histogram(CALL_DURATION)
                .with_unit("s")
                .with_description("How long an action's handler took to answer.")
                .with_boundaries(DURATION_BOUNDARIES.to_vec())
                .build(),
            abandoned: meter
                .u64_counter(ABANDONED)
                .with_unit("{call}")
                .with_description("Calls given up on because the server making them was gone.")
                .build(),
        }
    }

    /// The names are the configuration's, and so as many as there are actions.
    /// Never what a caller or a handler chose.
    fn called(&self, action: &Action, outcome: Outcome, took: Option<Duration>) {
        let kind = match action.kind {
            ActionKind::Query | ActionKind::Mutation => "sync",
            ActionKind::Asynchronous => "async",
        };
        let attributes = [
            KeyValue::new("action", action.name.clone()),
            KeyValue::new("kind", kind),
            KeyValue::new("outcome", outcome.label()),
        ];
        self.calls.add(1, &attributes);
        if let Some(took) = took {
            self.duration.record(took.as_secs_f64(), &attributes);
        }
    }
}

/// What came of a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Ok,
    /// The handler said no, and why.
    Refused,
    /// It could not be reached or it broke, or the call could not be made.
    Failed,
    TimedOut,
    /// It answered with what cannot be used.
    BadAnswer,
    /// Nobody waited for the answer.
    Cancelled,
}

impl Outcome {
    fn label(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Refused => "refused",
            Outcome::Failed => "failed",
            Outcome::TimedOut => "timed_out",
            Outcome::BadAnswer => "bad_answer",
            Outcome::Cancelled => "cancelled",
        }
    }
}

/// A call that is being made. Counted as cancelled when it is dropped before
/// anything came of it, as it is when a client hangs up: one with less patience
/// than the action's timeout would otherwise leave no trace of a slow handler.
pub(crate) struct Call<'a>(Option<(&'a Instruments, &'a Action, Instant)>);

impl<'a> Call<'a> {
    pub(crate) fn start(action: &'a Action) -> Self {
        Call(
            INSTRUMENTS
                .get()
                .map(|instruments| (instruments, action, Instant::now())),
        )
    }

    pub(crate) fn end(mut self, outcome: Outcome) {
        if let Some((instruments, action, started)) = self.0.take() {
            instruments.called(action, outcome, Some(started.elapsed()));
        }
    }

    /// It failed before anything was sent, so no handler took any time.
    pub(crate) fn not_sent(mut self) {
        if let Some((instruments, action, _)) = self.0.take() {
            instruments.called(action, Outcome::Failed, None);
        }
    }
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        if let Some((instruments, action, started)) = self.0.take() {
            instruments.called(action, Outcome::Cancelled, Some(started.elapsed()));
        }
    }
}

/// Given up on a call of `action`, or of one this server does not have. Those
/// go by one name: they are what the table says and not the configuration.
pub(crate) fn abandoned(action: Option<&str>) {
    if let Some(instruments) = INSTRUMENTS.get() {
        let action = action.unwrap_or("_OTHER").to_string();
        instruments
            .abandoned
            .add(1, &[KeyValue::new("action", action)]);
    }
}

// ---------------------------------------------------------------------------
// The backlog.
// ---------------------------------------------------------------------------

/// The latest count of each action, between the task that counts and the gauge.
///
/// The gauge's callback cannot ask the database: it is not async, and runs
/// where a scrape is waiting. So it reads what is here, and that it was called
/// is what has the task count. Where nobody reads the metrics it never is, and
/// no query is made.
struct Counted {
    state: Mutex<State>,
    read: Notify,
}

struct State {
    read_at: Option<Instant>,
    actions: BTreeMap<String, (u64, Instant)>,
}

impl Counted {
    const fn new() -> Self {
        Counted {
            state: Mutex::new(State {
                read_at: None,
                actions: BTreeMap::new(),
            }),
            read: Notify::const_new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read(&self) -> Vec<(String, u64)> {
        let mut state = self.state();
        state.read_at = Some(Instant::now());
        let fresh = state
            .actions
            .iter()
            .filter(|(_, (_, at))| at.elapsed() < FRESH)
            .map(|(action, (calls, _))| (action.clone(), *calls))
            .collect();
        drop(state);
        self.read.notify_waiters();
        fresh
    }

    fn store(&self, counts: Vec<(String, i64)>) {
        let now = Instant::now();
        let mut state = self.state();
        for (action, calls) in counts {
            let calls = u64::try_from(calls).unwrap_or(0);
            state.actions.insert(action, (calls, now));
        }
    }

    /// Return once the gauge has been read lately.
    async fn wanted(&self) {
        loop {
            // Made before looking, so that a read in between is not missed.
            let read = self.read.notified();
            let read_at = self.state().read_at;
            if read_at.is_some_and(|at| at.elapsed() < READ_WITHIN) {
                return;
            }
            read.await;
        }
    }
}

/// Count the calls of `actions` that wait for as long as somebody reads it,
/// until the pool is closed or the future is dropped.
pub(crate) async fn watch(pool: &PgPool, actions: &[String]) {
    loop {
        COUNTED.wanted().await;
        match log::waiting(pool, actions, COUNT_AT_MOST).await {
            Ok(counts) => COUNTED.store(counts),
            Err(sqlx::Error::PoolClosed) => return,
            // The worker's own queries fail with it, and are an error.
            Err(e) => debug!("Could not count the calls that wait: {e}"),
        }
        tokio::time::sleep(COUNT_EVERY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::metrics::MeterProvider as _;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
    use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};
    use pretty_assertions::assert_eq;

    fn text<'a>(attributes: impl Iterator<Item = &'a KeyValue>) -> String {
        let mut all: Vec<String> = attributes
            .map(|kv| format!("{}={}", kv.key, kv.value))
            .collect();
        all.sort();
        all.join(",")
    }

    /// `name{attributes} value` for each series, a histogram's value being how
    /// many it holds.
    fn series(exporter: &InMemoryMetricExporter) -> Vec<String> {
        let mut all = Vec::new();
        for resource in exporter.get_finished_metrics().unwrap() {
            for metric in resource.scope_metrics().flat_map(|scope| scope.metrics()) {
                let name = metric.name();
                match metric.data() {
                    AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                        all.extend(sum.data_points().map(|point| {
                            format!("{name}{{{}}} {}", text(point.attributes()), point.value())
                        }))
                    }
                    AggregatedMetrics::U64(MetricData::Gauge(gauge)) => {
                        all.extend(gauge.data_points().map(|point| {
                            format!("{name}{{{}}} {}", text(point.attributes()), point.value())
                        }))
                    }
                    AggregatedMetrics::F64(MetricData::Histogram(histogram)) => {
                        all.extend(histogram.data_points().map(|point| {
                            format!("{name}{{{}}} {}", text(point.attributes()), point.count())
                        }))
                    }
                    other => panic!("{name}: {other:?}"),
                }
            }
        }
        all.sort();
        all
    }

    #[test]
    fn each_figure_has_the_labels_the_readme_says() {
        static COUNTED: Counted = Counted::new();
        // A provider of its own, so that no test needs the global one.
        let exporter = InMemoryMetricExporter::default();
        let reader = PeriodicReader::builder(exporter.clone()).build();
        let provider = SdkMeterProvider::builder().with_reader(reader).build();
        let instruments = Instruments::new(&provider.meter("test"), &COUNTED);

        let find = Action::query("find", "http://localhost");
        let later = Action::asynchronous("later", "http://localhost");
        let call = |action| Call(Some((&instruments, action, Instant::now())));
        call(&find).end(Outcome::Ok);
        call(&find).end(Outcome::Ok);
        call(&find).not_sent();
        drop(call(&find));
        call(&later).end(Outcome::TimedOut);
        COUNTED.store(vec![("later".into(), 4), ("other".into(), 0)]);
        provider.force_flush().unwrap();
        assert_eq!(
            series(&exporter),
            [
                "postrust.actions.backlog{action=later} 4",
                "postrust.actions.backlog{action=other} 0",
                "postrust.actions.call.duration{action=find,kind=sync,outcome=cancelled} 1",
                "postrust.actions.call.duration{action=find,kind=sync,outcome=ok} 2",
                "postrust.actions.call.duration{action=later,kind=async,outcome=timed_out} 1",
                "postrust.actions.calls{action=find,kind=sync,outcome=cancelled} 1",
                "postrust.actions.calls{action=find,kind=sync,outcome=failed} 1",
                "postrust.actions.calls{action=find,kind=sync,outcome=ok} 2",
                "postrust.actions.calls{action=later,kind=async,outcome=timed_out} 1",
            ]
        );
    }

    #[tokio::test]
    async fn the_backlog_is_wanted_only_once_it_was_read() {
        let counted = Counted::new();
        let soon = Duration::from_millis(50);
        assert!(tokio::time::timeout(soon, counted.wanted()).await.is_err());
        let (_, read) = tokio::join!(counted.wanted(), async { counted.read() });
        assert_eq!(read, []);
        counted.wanted().await;
    }
}
