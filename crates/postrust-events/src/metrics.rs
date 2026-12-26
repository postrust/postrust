//! What is counted and timed, with the `otel` feature. The README lists it.
//!
//! Recorded through OpenTelemetry's global meter, which is the server's once
//! `postrust_server::otel::init_metrics` has been called. An instrument is tied
//! to the provider there was when it was made, and one made before there was
//! any records nothing for ever. So they are made by [`start`], which building
//! the application calls, and not when the plugin is.
//!
//! `metrics_off` is this module without the feature: the same functions, empty.

use crate::delivery::{Kind, Outcome};
use opentelemetry::metrics::{Counter, Histogram, Meter};
use opentelemetry::{global, InstrumentationScope, KeyValue};
use sqlx::PgPool;
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tracing::debug;

const DELIVERIES: &str = "postrust.events.deliveries";
const DELIVERY_DURATION: &str = "postrust.events.delivery.duration";
const BACKLOG: &str = "postrust.events.backlog";
const DELETED: &str = "postrust.events.deleted";
const MANUAL_INVOCATIONS: &str = "postrust.events.manual_invocations";

/// Seconds. The server's own for requests, and on past them: a webhook has a
/// minute unless its trigger says otherwise.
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

/// The most events of one trigger that are counted, so that a count costs no
/// more than this however long a webhook has been down.
const COUNT_AT_MOST: i64 = 100_000;

static INSTRUMENTS: OnceLock<Instruments> = OnceLock::new();
static COUNTED: Counted = Counted::new();

struct Instruments {
    deliveries: Counter<u64>,
    duration: Histogram<f64>,
    deleted: Counter<u64>,
    manual: Counter<u64>,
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
            .with_unit("{event}")
            .with_description("Events waiting to be delivered.")
            .with_callback(|observer| {
                for (attributes, events) in counted.read() {
                    observer.observe(events, &attributes);
                }
            })
            .build();
        Instruments {
            deliveries: meter
                .u64_counter(DELIVERIES)
                .with_unit("{delivery}")
                .with_description("Attempts to deliver an event, by what came of them.")
                .build(),
            duration: meter
                .f64_histogram(DELIVERY_DURATION)
                .with_unit("s")
                .with_description("How long a webhook took to answer.")
                .with_boundaries(DURATION_BOUNDARIES.to_vec())
                .build(),
            deleted: meter
                .u64_counter(DELETED)
                .with_unit("{event}")
                .with_description("Settled events deleted because they were old enough.")
                .build(),
            manual: meter
                .u64_counter(MANUAL_INVOCATIONS)
                .with_unit("{invocation}")
                .with_description("Event triggers fired by an administrator.")
                .build(),
        }
    }

    fn attempted(&self, kind: Kind, trigger: &str, outcome: Outcome, took: Took) {
        let mut attributes = labels(kind, trigger);
        attributes.push(KeyValue::new("outcome", outcome.label()));
        self.deliveries.add(1, &attributes);
        if let Some(took) = took.0 {
            self.duration.record(took.as_secs_f64(), &attributes);
        }
    }

    fn deleted(&self, kind: Kind, trigger: &str, status: &'static str, events: u64) {
        let mut attributes = labels(kind, trigger);
        attributes.push(KeyValue::new("status", status));
        self.deleted.add(events, &attributes);
    }

    fn invoked(&self, trigger: &str) {
        self.manual
            .add(1, &[KeyValue::new("trigger", trigger.to_string())]);
    }
}

/// Names from the configuration, and so as many as there are triggers. Never
/// what a caller or a webhook chose.
fn labels(kind: Kind, trigger: &str) -> Vec<KeyValue> {
    let label = match kind {
        Kind::Event => "event",
        Kind::Cron => "cron",
        Kind::OneOff => "scheduled",
    };
    let mut attributes = Vec::with_capacity(3);
    attributes.push(KeyValue::new("kind", label));
    // A one-off event has no trigger.
    if kind != Kind::OneOff {
        attributes.push(KeyValue::new("trigger", trigger.to_string()));
    }
    attributes
}

impl Outcome {
    fn label(self) -> &'static str {
        match self {
            Outcome::Delivered => "delivered",
            Outcome::Retried => "retried",
            Outcome::Dead => "dead",
            Outcome::Unrecorded => "unrecorded",
        }
    }
}

/// How long a webhook took, if it was asked and that is measured.
#[derive(Clone, Copy)]
pub(crate) struct Took(Option<Duration>);

impl Took {
    /// No webhook was asked.
    pub(crate) const NOTHING: Took = Took(None);
}

/// Started when a webhook is asked.
pub(crate) struct Clock(Option<Instant>);

impl Clock {
    pub(crate) fn start() -> Self {
        Clock(INSTRUMENTS.get().map(|_| Instant::now()))
    }

    pub(crate) fn stop(self) -> Took {
        Took(self.0.map(|started| started.elapsed()))
    }
}

/// One attempt has ended.
pub(crate) fn attempted(kind: Kind, trigger: &str, outcome: Outcome, took: Took) {
    if let Some(instruments) = INSTRUMENTS.get() {
        instruments.attempted(kind, trigger, outcome, took);
    }
}

/// Retention deleted `events` that had this status.
pub(crate) fn deleted(kind: Kind, trigger: &str, status: &'static str, events: u64) {
    if let Some(instruments) = INSTRUMENTS.get().filter(|_| events > 0) {
        instruments.deleted(kind, trigger, status, events);
    }
}

/// An administrator fired `trigger`, one of those configured.
pub(crate) fn invoked(trigger: &str) {
    if let Some(instruments) = INSTRUMENTS.get() {
        instruments.invoked(trigger);
    }
}

// ---------------------------------------------------------------------------
// The backlog.
// ---------------------------------------------------------------------------

/// The latest count of each queue, between the task that counts and the gauge.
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
    queues: BTreeMap<(Kind, String), (u64, Instant)>,
}

impl Counted {
    const fn new() -> Self {
        Counted {
            state: Mutex::new(State {
                read_at: None,
                queues: BTreeMap::new(),
            }),
            read: Notify::const_new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read(&self) -> Vec<(Vec<KeyValue>, u64)> {
        let mut state = self.state();
        state.read_at = Some(Instant::now());
        let fresh = state
            .queues
            .iter()
            .filter(|(_, (_, at))| at.elapsed() < FRESH)
            .map(|((kind, trigger), (events, _))| (labels(*kind, trigger), *events))
            .collect();
        drop(state);
        self.read.notify_waiters();
        fresh
    }

    fn store(&self, kind: Kind, counts: Vec<(String, i64)>) {
        let now = Instant::now();
        let mut state = self.state();
        for (trigger, events) in counts {
            let events = u64::try_from(events).unwrap_or(0);
            state.queues.insert((kind, trigger), (events, now));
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

/// Count the backlog of `queues` for as long as somebody reads it, until the
/// pool is closed or the future is dropped.
pub(crate) async fn watch(pool: PgPool, queues: Vec<(Kind, String)>) {
    let mut by_kind: BTreeMap<Kind, Vec<String>> = BTreeMap::new();
    for (kind, trigger) in queues {
        by_kind.entry(kind).or_default().push(trigger);
    }
    if by_kind.is_empty() {
        return;
    }
    loop {
        COUNTED.wanted().await;
        for (&kind, triggers) in &by_kind {
            match count(&pool, kind, triggers).await {
                Ok(counts) => COUNTED.store(kind, counts),
                Err(sqlx::Error::PoolClosed) => return,
                // The worker's own queries fail with it, and are an error.
                Err(e) => debug!("Could not count the events to deliver: {e}"),
            }
        }
        tokio::time::sleep(COUNT_EVERY).await;
    }
}

/// How many events each of `triggers` has to deliver, those being delivered
/// included.
///
/// Read from the partial index that claiming uses, which has undelivered rows
/// only; the order is the index's, and is what has the planner use it. A
/// scheduled delivery counts once it is due: a cron trigger always has its next
/// 100 occurrences in the table, and they are no backlog.
async fn count(
    pool: &PgPool,
    kind: Kind,
    triggers: &[String],
) -> Result<Vec<(String, i64)>, sqlx::Error> {
    let sql = match kind {
        Kind::Event => {
            "SELECT name, (
                 SELECT count(*) FROM (
                     SELECT FROM postrust.event_log
                     WHERE trigger_name = name AND status IN ('pending', 'error')
                     ORDER BY next_retry_at
                     LIMIT $2
                 ) AS waiting
             )
             FROM unnest($1::text[]) AS name"
        }
        Kind::Cron | Kind::OneOff => {
            "SELECT name, (
                 SELECT count(*) FROM (
                     SELECT FROM postrust.scheduled_event
                     WHERE coalesce(trigger_name, '') = name
                       AND status IN ('pending', 'error')
                       AND next_retry_at <= now()
                     ORDER BY next_retry_at
                     LIMIT $2
                 ) AS waiting
             )
             FROM unnest($1::text[]) AS name"
        }
    };
    sqlx::query_as(sql)
        .bind(triggers)
        .bind(COUNT_AT_MOST)
        .fetch_all(pool)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::metrics::MeterProvider as _;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
    use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};
    use pretty_assertions::assert_eq;

    /// A provider of its own, so that no test needs the global one.
    fn meter() -> (SdkMeterProvider, InMemoryMetricExporter) {
        let exporter = InMemoryMetricExporter::default();
        let reader = PeriodicReader::builder(exporter.clone()).build();
        let provider = SdkMeterProvider::builder().with_reader(reader).build();
        (provider, exporter)
    }

    fn text<'a>(attributes: impl Iterator<Item = &'a KeyValue>) -> String {
        let mut all: Vec<String> = attributes
            .map(|kv| format!("{}={}", kv.key, kv.value))
            .collect();
        all.sort();
        all.join(",")
    }

    /// `name{attributes} value` for each series, a histogram's value being how
    /// many it holds.
    fn series(provider: &SdkMeterProvider, exporter: &InMemoryMetricExporter) -> Vec<String> {
        exporter.reset();
        provider.force_flush().unwrap();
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
        let (provider, exporter) = meter();
        let instruments = Instruments::new(&provider.meter("test"), &COUNTED);
        let took = Took(Some(Duration::from_millis(3)));
        instruments.attempted(Kind::Event, "a", Outcome::Delivered, took);
        instruments.attempted(Kind::Event, "a", Outcome::Delivered, took);
        instruments.attempted(Kind::Cron, "a", Outcome::Retried, took);
        // Nothing was sent, so nothing was timed.
        instruments.attempted(Kind::OneOff, "", Outcome::Dead, Took::NOTHING);
        instruments.attempted(Kind::Event, "a", Outcome::Unrecorded, Took::NOTHING);
        instruments.deleted(Kind::OneOff, "", "cancelled", 7);
        instruments.invoked("a");
        COUNTED.store(Kind::Event, vec![("a".into(), 3), ("b".into(), 0)]);
        COUNTED.store(Kind::OneOff, vec![(String::new(), 1)]);
        assert_eq!(
            series(&provider, &exporter),
            [
                "postrust.events.backlog{kind=event,trigger=a} 3",
                "postrust.events.backlog{kind=event,trigger=b} 0",
                "postrust.events.backlog{kind=scheduled} 1",
                "postrust.events.deleted{kind=scheduled,status=cancelled} 7",
                "postrust.events.deliveries{kind=cron,outcome=retried,trigger=a} 1",
                "postrust.events.deliveries{kind=event,outcome=delivered,trigger=a} 2",
                "postrust.events.deliveries{kind=event,outcome=unrecorded,trigger=a} 1",
                "postrust.events.deliveries{kind=scheduled,outcome=dead} 1",
                "postrust.events.delivery.duration{kind=cron,outcome=retried,trigger=a} 1",
                "postrust.events.delivery.duration{kind=event,outcome=delivered,trigger=a} 2",
                "postrust.events.manual_invocations{trigger=a} 1",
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

    #[test]
    fn an_old_count_is_not_reported() {
        let counted = Counted::new();
        counted.store(Kind::Event, vec![("a".into(), 3)]);
        assert_eq!(counted.read().len(), 1);
        // `Instant` cannot go back beyond the start of the machine.
        let Some(old) = Instant::now().checked_sub(FRESH) else {
            return;
        };
        counted
            .state()
            .queues
            .values_mut()
            .for_each(|(_, at)| *at = old);
        assert_eq!(counted.read(), []);
    }
}
