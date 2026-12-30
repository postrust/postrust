//! Why the server's metrics have to be started before the application is built:
//! an instrument made earlier than that never records, and one made later is in
//! the server's `/metrics`, whichever crate made it.
//!
//! No database. In a binary of its own, since there is one meter provider in a
//! process and this is about the time before it.

use opentelemetry::{global, KeyValue};
use postrust_server::otel;

#[test]
fn an_instrument_records_only_if_made_after_init_metrics() {
    let count = |name: &'static str| global::meter("a plugin").u64_counter(name).build();
    let early = count("postrust.test.early");
    early.add(1, &[]);

    assert!(otel::init_metrics(true));
    let late = count("postrust.test.late");
    for counter in [&early, &late] {
        counter.add(2, &[KeyValue::new("some.label", "x")]);
    }

    let text = otel::prometheus_text().unwrap();
    assert!(
        text.contains("postrust_test_late_total{some_label=\"x\"} 2"),
        "{text}"
    );
    assert!(!text.contains("postrust_test_early"), "{text}");
}
