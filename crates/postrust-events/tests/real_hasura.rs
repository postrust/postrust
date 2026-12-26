//! What a running Hasura exported, read. How the document was made is in
//! `fixtures/real-hasura/README.md`.

use postrust_events::{
    CronTrigger, EventTrigger, EventTriggers, Header, Operation, RequestTransform,
};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};

const EXPORT: &str = include_str!("fixtures/real-hasura/export.json");

#[test]
fn the_triggers_of_a_real_export_are_read() {
    let metadata: Value = serde_json::from_str(EXPORT).unwrap();
    let read = EventTrigger::from_hasura_metadata(&metadata).unwrap();

    let headers = vec![
        Header::new("x-static", "v"),
        Header::from_env("x-env", "ENV_TOKEN"),
    ];
    let trigger = |name: &str, operations: Vec<Operation>, webhook: &str| {
        EventTrigger::new(name, "orders", operations, webhook)
    };
    let mut all = trigger(
        "order_all",
        vec![Operation::Insert, Operation::Delete, Operation::Update],
        "",
    );
    all.webhook = None;
    all.webhook_from_env = Some("HOOK_URL".into());
    all.update_columns = vec!["total".into(), "note".into()];
    all.enable_manual = true;
    all.headers = headers.clone();
    all.retry_conf.num_retries = 2;
    all.retry_conf.interval_sec = 3;
    all.retry_conf.timeout_sec = 7;
    let mut shape = trigger(
        "order_shape",
        vec![Operation::Delete],
        "{{STUB_URL}}/hook/shape",
    );
    shape.request_transform =
        Some(RequestTransform::new().body(r#"{"id": {{$body.event.data.old.id}}}"#));
    assert_eq!(
        read.triggers,
        [
            all,
            // `insert.columns` is `["id"]`, and its webhook received the row.
            trigger(
                "order_ins_part",
                vec![Operation::Insert],
                "{{STUB_URL}}/hook/ip"
            ),
            trigger(
                "order_new",
                vec![Operation::Insert],
                "{{STUB_URL}}/hook/new"
            ),
            shape,
        ]
    );

    // Hasura writes no `retry_conf` for one with its defaults.
    let plain = CronTrigger::new("plain_cron", "0 0 1 1 *", "{{STUB_URL}}/hook/plain");
    let mut tick = CronTrigger::new("tick", "* * * * *", "{{STUB_URL}}/hook/tick");
    tick.payload = Some(json!({"a": [1, null]}));
    tick.headers = headers;
    tick.comment = Some("every minute".into());
    tick.retry_conf.num_retries = 3;
    tick.retry_conf.retry_interval_seconds = 4;
    tick.retry_conf.timeout_seconds = 8;
    tick.retry_conf.tolerance_seconds = 900;
    assert_eq!(read.cron_triggers, [plain, tick]);

    let skipped: Vec<String> = read.skipped.iter().map(ToString::to_string).collect();
    let [skipped] = skipped.as_slice() else {
        panic!("{skipped:?}")
    };
    assert!(skipped.starts_with("order_part on public.orders: "));
    assert!(skipped.contains("selected columns"), "{skipped}");
    let ignored: Vec<String> = read.ignored.iter().map(ToString::to_string).collect();
    assert_eq!(
        ignored,
        ["definition.insert.columns of order_ins_part has no effect"]
    );

    std::env::set_var("STUB_URL", "http://localhost:1");
    std::env::set_var("HOOK_URL", "http://localhost:1/hook/all");
    std::env::set_var("ENV_TOKEN", "token");
    EventTriggers::new(read.triggers)
        .unwrap()
        .cron_triggers(read.cron_triggers)
        .unwrap();
}
