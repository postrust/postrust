# postrust-events

Event triggers for [Postrust](https://postrust.org/): a row is inserted, updated or deleted, and a webhook is told. The change is written to an outbox table in the same transaction as the row and delivered from there, so it survives a restart. The webhook receives Hasura's payload. Webhooks can also be called on a schedule, or once at a given time: see [Cron triggers and scheduled events](#cron-triggers-and-scheduled-events).

It is a plugin for [`postrust-server`](../postrust-server), added to a binary of your own. It is not published yet.

**Requires PostgreSQL 13 or later.** Postrust itself also runs on 12; the outbox does not, because its ids come from `gen_random_uuid()`, which is built in from 13 on.

## Setting it up

### 1. Generate the SQL

The server never creates tables or triggers, because the role it connects as should not be able to. This crate generates the SQL, and you apply it as a migration, as a role that owns the watched tables:

```rust,no_run
use postrust_events::{sql, EventTrigger, Operation};

fn main() -> anyhow::Result<()> {
    let mut trigger = EventTrigger::new(
        "order_paid",
        "orders",
        vec![Operation::Update],
        "https://example.com/hook",
    );
    trigger.schema = "shop".to_string();
    // Fire only when this column changed.
    trigger.update_columns = vec!["paid_at".to_string()];
    trigger.retry_conf.num_retries = 5;

    println!("BEGIN;");
    // The outbox. Once, and again after upgrading this crate.
    println!("{}", sql::install_sql());
    // What the role in PGRST_DB_URI needs, unless it owns the outbox.
    println!("{}", sql::grant_sql("authenticator")?);
    // Only for cron triggers and one-off scheduled events.
    println!("{}", sql::grant_scheduled_sql("authenticator")?);
    // Only if old events are to be deleted. See "Retention".
    println!("{}", sql::grant_retention_sql("authenticator")?);
    // Only if triggers may be fired by hand. See "Admin routes".
    println!("{}", sql::grant_manual_sql("authenticator")?);
    // For each trigger.
    println!("{}", sql::create_trigger_sql(&trigger)?);
    println!("COMMIT;");
    Ok(())
}
```

All of it can be applied more than once. Apply it in a transaction: a trigger is dropped before it is replaced, and a row written in between would not be captured. `sql::drop_trigger_sql` removes a trigger; events already captured are still delivered for as long as the trigger is configured.

An update that changes nothing is not an event.

### 2. Add the plugin

```rust,no_run
use postrust_events::{EventTrigger, EventTriggers, Operation};
use postrust_server::{Builder, Host};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut trigger = EventTrigger::new("order_paid", "orders", vec![Operation::Update], "");
    // A URL holding a credential is better kept in the environment.
    trigger.webhook = None;
    trigger.webhook_from_env = Some("ORDER_HOOK".to_string());

    let config = postrust_core::AppConfig::try_from_env()?;
    let app = Builder::new(config, Host::SERVER)
        .plugin(EventTriggers::new(vec![trigger])?)
        .build()
        .await?;

    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await?;
    axum::serve(listener, app.router).await?;
    Ok(())
}
```

**Variables.** `{{NAME}}` in a webhook, or in a header's `value`, stands for the environment variable `NAME`: `https://{{HOOKS_HOST}}/orders`. `webhook_from_env` and a header's `value_from_env` name one that holds all of it. They are read when the plugin is made, which fails where one is not set, so no request goes to an address half filled in. What was filled in is neither logged nor stored; the error names the variable.

The server does not start when the outbox is missing or its role may not use it, and the error names the SQL to apply. A capture trigger that is missing is a warning, so the migration may land after the binary. A host without background work (AWS Lambda) is refused.

## Cron triggers and scheduled events

```rust,no_run
use postrust_events::{CronTrigger, EventTriggers};

fn plugin() -> anyhow::Result<EventTriggers> {
    // Weekdays at 22:00 UTC.
    let mut report = CronTrigger::new("eod_reports", "0 22 * * 1-5", "https://example.com/eod");
    report.payload = Some(serde_json::json!({"report": "sales"}));
    report.retry_conf.num_retries = 3;

    Ok(EventTriggers::new(vec![])?
        .cron_triggers(vec![report])?
        // One-off events, created at run time.
        .scheduled_events())
}
```

It is the same plugin, with or without event triggers. The server's role needs `sql::grant_scheduled_sql`, and an outbox from before this needs `sql::install_sql` applied again; the server says so and does not start otherwise. A server with neither cron triggers nor one-off events needs neither.

**The schedule** is standard cron, `minute hour day-of-month month day-of-week`, in UTC: `*`, numbers, ranges, `/` steps, lists, `jan` to `dec`, `mon` to `sun`, and `@hourly`, `@daily`, `@weekly`, `@monthly`, `@yearly`. With both day fields restricted, either one is a match. One that cannot be read, or never comes due, is refused when the plugin is made.

**The webhook receives** what Hasura sends:

```json
{
  "id": "...",
  "name": "eod_reports",
  "scheduled_time": "2026-01-02T22:00:00Z",
  "payload": {"report": "sales"},
  "comment": "only if there is one"
}
```

A one-off event has no `name`, and has a `created_at`.

**`retry_conf`** has Hasura's keys and defaults: `num_retries` (0), `retry_interval_seconds` (10), `timeout_seconds` (60) and `tolerance_seconds` (21600, 6 hours). A webhook can [ask for another time](#what-is-promised-about-delivery) with `Retry-After`.

### One-off events

From Rust, in a transaction of your own if you like, with `ScheduledEvent::new(at, webhook).create(&pool)` and `ScheduledEvent::cancel(id, &pool)`. Over HTTP, by an administrator, with the arguments of Hasura's `create_scheduled_event`:

```console
$ curl -H "x-hasura-admin-secret: $SECRET" -H 'content-type: application/json' \
    -d '{"webhook": "https://example.com/remind", "schedule_at": "2026-06-18T18:45:00Z", "payload": {"order": 7}}' \
    http://localhost:3000/_/events/scheduled
{"event_id":"...","message":"success"}
```

They are off until `scheduled_events()` is called, because **they let an administrator have this server send a request to any address it can reach**, internal ones included, and read the start of the answer. `PGRST_OUTBOUND_DENY_PRIVATE=true` keeps it to public ones, for these and for every trigger. The webhook and the headers are stored in `postrust.scheduled_event`, readable to whoever may read that table. An event may take them from the environment (`webhook_from_env`, `value_from_env`, `{{NAME}}`), and is then stored as it was written, but only from variables you name with `scheduled_event_variable("...")`.

### What is promised

- **Each slot of a cron trigger is delivered at least once, and is a delivery of its own.** Servers write the next 100 occurrences into `postrust.scheduled_event`, where a trigger has one row per time, so however many servers run a trigger, a slot fires once. Two slots are never merged into one. As for any event the webhook can see one twice, with the same `id`.
- **One missed while every server was down is delivered late**, if it is no more than `tolerance_seconds` late. One later than that is dropped and marked `dead`, as is one whose retries go on past it. Only occurrences already written down can be made up for: the 100 next ones (within a year) when the last server stopped, which for `* * * * *` is an hour and forty minutes. Those beyond are skipped.
- The time is the database's, so servers whose clocks differ agree. An occurrence is sent within about 5 seconds of its time, if its trigger has fewer than 10 deliveries in flight.
- **A trigger taken out of the configuration does not fire.** A server delivers only for the triggers it has. The occurrences written down stay in the table until you apply `sql::drop_cron_trigger_sql("name")`. Do so before a trigger of the same name and schedule comes back, or those missed in between are delivered as if every server had been down. The server does not delete them itself, since it cannot tell a removed trigger from another server's.
- **A schedule that was changed** drops the occurrences of the old one that were not attempted yet. While servers with the old and the new schedule run side by side, both schedules fire, a slot they share once.

## Transforms

An API that was not written for Hasura can be the webhook of a trigger, with templates that make its request: Hasura's REST connectors, `request_transform` and `response_transform`. Event triggers and cron triggers have them, with the same two fields.

```rust
use postrust_events::{EventTrigger, Header, Operation, RequestTransform, ResponseTransform};

let mut trigger = EventTrigger::new(
    "order_to_crm", "orders", vec![Operation::Insert], "{{CRM_URL}}/v2",
);
trigger.headers = vec![Header::from_env("authorization", "CRM_TOKEN")];
trigger.request_transform = Some(
    RequestTransform::new()
        .method("PUT")
        .url("{{$base_url}}/orders/{{$body.event.data.new.id}}")
        .query("by", "{{$session_variables['x-hasura-user-id']}}")
        .body(r#"{"total": {{$body.event.data.new.total}}, "event": {{$body.id}}}"#)
        .header("x-source", "{{$body.table.name}}"),
);
trigger.response_transform = Some(ResponseTransform::new().body(r#"{"crm_id": {{$body.id}}}"#));
```

The templates are [Kriti](../postrust-kriti), parsed when the plugin is made, which names the trigger, the part and the place of one that is wrong. What each method does, and what a URL may be, is in [`postrust-webhook-transform`](../postrust-webhook-transform), which actions use too. A template can name

| | |
|---|---|
| `$body` | the whole payload, as the webhook would receive it: `$body.event.data.new.id`, `$body.payload` for a cron trigger. In a response's, what the webhook answered, null if that is no JSON |
| `$base_url`, `$query_params` | the webhook's URL, and its query as a list of a name and a value each. In a request's only |
| `$session_variables`, `getSessionVariable("x-hasura-role")` | `event.session_variables` of the payload. Null for a cron trigger, for which the function fails |
| `$response.status`, `$request` | the HTTP status, and what was sent if there is a request transform. In a response's only |

**The environment comes first.** `{{NAME}}` in a webhook or a header is filled in once, when the server starts, and the transforms are evaluated over the result at every attempt. In a transform `{{NAME}}` is a variable of the template's and not of the environment, as in Hasura, so have the webhook or a header name it.

**When a request transform fails**, nothing is sent and the event is `dead` at once, whatever its `num_retries`, since the same templates would see the same event again. The log has one attempt without a status, which says which template failed, where and why. Mend it, restart, and redeliver the event. A scheduled delivery cannot be redelivered.

**A response transform changes what is logged, and nothing else.** It is evaluated for a 2xx only; any other answer is logged as it came. What it makes is the `response` of the attempt, up to the 4096 bytes that are kept of any. If it fails, or the answer has more than 16 MiB, the attempt is logged with the status 500 and **the event is delivered again**, as often as `num_retries` says, though the webhook has done its work. So make one that copes with whatever a 2xx can hold (`{{$body?.id}}`), or none.

**The log** has the names of the headers that were sent and the body that was, or null for a form or no body. The URL and the method are not in it. The webhook's URL, the parameters of its query, the configured headers and what came from the environment are masked in both the body and the response, within [the same limits](#admin-routes) as elsewhere. A credential written into a body's template is not known for one and is logged with the body: put it in a header.

A one-off event has no transforms, and one that is given any is refused. Hasura takes them there, does not store them, and sends the event as if they had not been given.

## Triggers from Hasura metadata

`EventTrigger::from_hasura_metadata` reads the event triggers and cron triggers out of an exported metadata document, versions 1 to 3, with or without the `{"metadata": ...}` around it:

```rust,no_run
use postrust_events::{EventTrigger, EventTriggers};

fn main() -> anyhow::Result<()> {
    let metadata = serde_json::from_str(&std::fs::read_to_string("metadata.json")?)?;
    let read = EventTrigger::from_hasura_metadata(&metadata)?;
    for skipped in &read.skipped {
        eprintln!("not loaded: {skipped}");
    }
    for ignored in &read.ignored {
        eprintln!("{ignored}");
    }
    let _plugin = EventTriggers::new(read.triggers)?.cron_triggers(read.cron_triggers)?;
    Ok(())
}
```

[Transforms](#transforms) are read in versions 1 and 2. A trigger is loaded in full or not at all:

| In the metadata | What happens |
|---|---|
| Not metadata, or two event triggers or two cron triggers of one name | The load fails |
| A payload of selected columns, `trigger_on_replication: true`, a schedule or a template that cannot be read, a transform with another `template_engine` than Kriti, or one that names a session variable with `_` in it ([see below](#differences-from-hasura)), a key this crate does not know | The trigger is left out and listed in `skipped`, with the reason |
| A trigger on another source than the PostgreSQL one named `default` (or the only PostgreSQL one there is) | The same |
| `cleanup_config` | The trigger is loaded, and the key is listed in `ignored`. Use retention instead |
| A list of `columns` for an insert or a delete | The same. It has no effect in Hasura either, which sends the whole row: `payload` is what selects columns |
| A `content_type` in a `request_transform`, other than `application/json` | The same. It has no effect in Hasura either: a `Content-Type` in `request_headers` has |

**Look at `skipped`**: nothing is delivered for a trigger in it. `read.complete_all()?` gives the triggers only if there are none. A `{{NAME}}` template is kept as it is, and a variable that is not set is found by `EventTriggers::new` and `cron_triggers`, which fail. The capture triggers still have to be created, with `sql::create_trigger_sql` for each event trigger loaded. Turn a trigger off in Hasura before it is created here, or both deliver.

## Admin routes

| Route | |
|---|---|
| `GET /_/events` | Events, newest first, without their rows |
| `GET /_/events/{id}` | One event with its rows, session variables and latest 100 attempts |
| `POST /_/events/{id}/redeliver` | Deliver it again. Answers 202 |
| `POST /_/events/invoke` | Fire a trigger by hand. Answers 201 |
| `GET /_/events/scheduled` | Occurrences of cron triggers and one-off events, latest scheduled first |
| `GET /_/events/scheduled/{id}` | One of them with its payload and latest 100 attempts |
| `POST /_/events/scheduled` | Create a one-off event. Answers 201 |
| `POST /_/events/scheduled/{id}/cancel` | Have a one-off event not delivered. 409 if it is being delivered, or was settled before |

`invoke` is there with `EventTriggers::manual_invocation()`. Those under `scheduled` are there with cron triggers or one-off events, and the last two only with one-off events. Their list also takes `type` (`cron` or `one_off`) and the status `cancelled`. A scheduled delivery cannot be redelivered, in Hasura neither.

The list takes `trigger`, `status`, `limit` (50 unless given, at most 200) and `before`, which is the `next` of the page before. The statuses are:

| `status` | |
|---|---|
| `pending` | Not attempted yet |
| `retrying` | Failed, and will be tried again at `next_attempt_at` |
| `delivered` | Answered with a 2xx |
| `dead` | Out of retries, or its request could not be made |

**They require an administrator**, because they show the rows and claims of every watched table, past that table's grants and policies. An administrator is a caller with either of:

- the Hasura admin secret (`PGRST_HASURA_ADMIN_SECRET`) in `x-hasura-admin-secret`, without an `x-hasura-role` other than `admin`;
- a verified token whose database role is the one given to `EventTriggers::admin_role("...")`. Name a role that exists for this.

With neither configured, every request is refused. `EventTriggers::without_admin_routes()` takes the routes away.

```console
$ curl -H "x-hasura-admin-secret: $SECRET" 'http://localhost:3000/_/events?status=dead'
$ curl -X POST -H "x-hasura-admin-secret: $SECRET" http://localhost:3000/_/events/$ID/redeliver
```

Redelivering makes the event as it was when it was captured: `pending`, due now, and with `tries` back at 0, so it has all its trigger's retries again. The attempts already logged are kept, and the new ones are numbered from 1 again. The `id` stays the same, so a webhook that deduplicates may ignore it. An event that is being delivered at that moment is refused with 409, and so is one of a trigger this server does not have.

**Firing a trigger by hand** takes the arguments of Hasura's `invoke_event_trigger`, for a trigger with `enable_manual`:

```console
$ curl -H "x-hasura-admin-secret: $SECRET" -H 'content-type: application/json' \
    -d '{"name": "order_paid", "payload": {"id": 7}}' http://localhost:3000/_/events/invoke
{"event_id":"..."}
```

The webhook receives an event with the `op` `MANUAL`, the payload as `data.new` and `{"x-hasura-role": "admin"}` as the session variables. It is retried, logged and redelivered like any other. A trigger with `enable_manual` needs no operations. It is off until `manual_invocation()` is called, because the server's role then has to be able to write to the outbox: it needs `sql::grant_manual_sql`, and an outbox from before this needs `sql::install_sql` applied again. The server says so and does not start otherwise.

No response holds a webhook's URL or a header's value. The log of an attempt has the names of the headers, and a webhook's response that repeats the URL, a header or what a variable held as it was sent is masked before it is stored. One shorter than 8 bytes, or encoded differently, is not recognised.

## Retention

Nothing is deleted unless you say so, and the outbox grows with every event. To limit it:

```rust,no_run
use postrust_events::{EventTrigger, EventTriggers};
use std::time::Duration;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn plugin(triggers: Vec<EventTrigger>) -> anyhow::Result<EventTriggers> {
    Ok(EventTriggers::new(triggers)?
        .keep_delivered_for(7 * DAY)
        // Dead events are kept without this.
        .keep_dead_for(90 * DAY))
}
```

The time counts from the delivery, or from the last attempt of a dead event, and the log of the attempts goes with the event. The plugin looks every ten minutes and deletes in batches of 1000, each its own transaction. The server's role needs `sql::grant_retention_sql`. Scheduled deliveries are deleted by the same limits, a cancelled one as a delivered one, and need no more than `sql::grant_scheduled_sql`. Only events of configured triggers are deleted, since another server may share the outbox; those of a trigger you have taken out are yours to delete.

## What is promised about delivery

- **At least once.** A webhook can see an event twice, when the server stops between the answer and the record of it, say. The `id` in the body is the same each time, and is what to deduplicate on.
- **Not in order.** Neither across rows nor for one row.
- **Promptly**, on a `NOTIFY`. Behind a pooler in transaction mode those are lost, and an event waits for a poll, up to 5 seconds: set `PGRST_DB_DIRECT_URI`, or call `Worker::listen_on` for a worker run by itself.
- **Several servers** can deliver from one outbox. An event is attempted by one of them at a time.
- Only a 2xx counts as delivered. A redirect is a failure, and is not followed.
- **`Retry-After`** on any other answer is when the next attempt is made, instead of the trigger's own interval, shorter or longer. It gets the webhook another attempt even when there are no retries left. It has to be a whole number of seconds above 0; a date, or anything else, is as if it were not there. It puts an attempt off by 24 hours at most, or by the trigger's own interval if that is longer, and it adds at most 100 attempts to those of `num_retries`, after which the event is `dead`. A scheduled delivery is still dropped once it is later than its tolerance. Redelivering an event that waits makes it due now.

Every attempt that fails, every event given up on and every cleanup that deleted something is logged through `tracing`, with the fields `trigger`, `event_id`, `attempt` and `status`. Deliveries are logged at debug.

## Metrics

With the cargo feature `otel` this crate records metrics through OpenTelemetry's global meter, so they are exported with [the server's own](../../docs/observability.md#metrics): over OTLP, and as Prometheus text at `/metrics` on the admin router. The feature is off by default, and without it nothing is measured and OpenTelemetry is not compiled in. It turns on `otel` of `postrust-server` too.

```toml
postrust-events = { version = "0.1", features = ["otel"] }
```

**Call `init_metrics` before `Builder::build`.** An instrument belongs to the meter provider there was when it was made, and this crate makes its own while the application is built. Built first, it never records anything, and nothing says so.

```rust,no_run
use postrust_server::{custom, Builder, Host};

# #[cfg(feature = "otel")]
async fn start(plugin: postrust_events::EventTriggers) -> anyhow::Result<postrust_server::App> {
    let config = postrust_core::AppConfig::try_from_env()?;
    // First. True is for `/metrics`; OTLP is on where the environment says so.
    postrust_server::otel::init_metrics(true);
    let app = Builder::new(config, Host::SERVER).plugin(plugin).build().await?;

    // `/metrics` is on the admin router, which is yours to serve, on a port of
    // its own.
    let admin = custom::admin_router().with_state(app.state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:3001").await?;
    tokio::spawn(async move { axum::serve(listener, admin).await });
    Ok(app)
}
# fn main() {}
```

A meter provider of your own, set with `opentelemetry::global::set_meter_provider` before the application is built, does as well, if it is of the same `opentelemetry` version (0.33).

| Metric | In Prometheus | Type, unit | Labels |
|---|---|---|---|
| `postrust.events.deliveries` | `postrust_events_deliveries_total` | counter, `{delivery}` | `kind`, `trigger`, `outcome` |
| `postrust.events.delivery.duration` | `postrust_events_delivery_duration_seconds` | histogram, `s` | `kind`, `trigger`, `outcome` |
| `postrust.events.backlog` | `postrust_events_backlog` | gauge, `{event}` | `kind`, `trigger` |
| `postrust.events.deleted` | `postrust_events_deleted_total` | counter, `{event}` | `kind`, `trigger`, `status` (`delivered`, `dead`, `cancelled`) |
| `postrust.events.manual_invocations` | `postrust_events_manual_invocations_total` | counter, `{invocation}` | `trigger` |

`kind` is `event`, `cron` or `scheduled`, which is a one-off event and has no `trigger`. No label holds an event's id, a URL, a status code or anything a webhook said, so there are as many series as your configuration has triggers, times the outcomes.

| `outcome` | |
|---|---|
| `delivered` | Answered with a 2xx |
| `retried` | Failed, and will be tried again |
| `dead` | Given up on: out of retries, a request that could not be made, or a scheduled delivery past its tolerance |
| `unrecorded` | The attempt was made and the outbox does not have it, because the database failed or the row was no longer this server's. The event may be delivered again |

- **Deliveries are attempts**: an event delivered at the third is two `retried` and one `delivered`.
- **The duration** is from sending the request to the end of what is read of the answer. An attempt that sent nothing has none.
- **The backlog** of an event trigger is every event not settled yet, one waiting for its next attempt included. That of a cron trigger, and of one-off events, is what is due now: a cron trigger always has its next 100 occurrences written down. Every server reports the backlog of the database they share, so take the `max` over servers and not the `sum`.
- **What the backlog costs**: one query on the index that claiming uses, every 15 seconds and never in a scrape, and only while the metrics are being read (within the last 5 minutes). So the first scrape has no backlog, a figure is up to 15 seconds old, and one that could not be renewed for a minute is left out. It stops counting at 100000 for each trigger, which then means "at least". It is counted by the plugin, not by a `Worker` run on its own.
- **Deletions** are retention's only.

## The webhook sees the whole token

`event.session_variables` holds Hasura's session variables for a write made over GraphQL. For one made over REST it holds **every claim of the verified token**: `sub`, `email`, `exp` and whatever private claims the issuer adds. The signature is not in it, so a webhook cannot act as the user, but it reads everything the token says about them. The same document is kept in `postrust.event_log` and in the log of every attempt.

So point a trigger only at a webhook that may know all of it, and keep out of the token what no webhook should.

## Differences from Hasura

Checked against the source of graphql-engine v2.48.1, and what a webhook receives against a running v2.50.1.

| | Hasura | Here |
|---|---|---|
| `event.trace_context` | The trace of the request, or null | Not there |
| `created_at` of an event | UTC, without saying so: `2026-01-02T03:04:05.678901` | With a `Z` |
| A session variable with `_` in its name, `x-hasura-org_id` | Under that name | `x-hasura-org-id`, in the payload and for a transform |
| `Retry-After` | No limit on the time, nor on how often it gets another attempt | At most 24 hours, and 100 attempts beyond `num_retries` |
| `{{ NAME }}` with spaces | The spaces are part of the name | They are not |
| A `{{` that is never closed | Sent as it is written | Refused |
| A variable that is not set | The metadata is inconsistent, and the trigger is left out | The plugin is not made, so the server does not start |
| Variables of a one-off event | Any | Only those offered with `scheduled_event_variable` |
| Redirects | Followed, as its HTTP client does by default | A failure |
| Redelivering | Keeps the time of the next attempt, if one was set | Due now |
| Redelivering an event of a trigger that is gone | Accepted, and not delivered | Refused |
| Firing by hand | On for every trigger with `enable_manual` | Also has to be turned on for the server |
| Session variables of an event fired by hand | The caller's | Always `{"x-hasura-role": "admin"}` |
| Session variables of a write over REST | There is no such write | Every claim of the token, for a transform's `$session_variables` too |
| A request transform that fails | Not retried either, but there is no attempt in the log and none is counted | One attempt in the log, with the reason |
| A transformed URL with `.` or `..` in its path, an `@` before the path, no host, or a scheme other than `http` and `https` | Sent as it is, or somewhere else | The request transform fails |
| A transformed URL made of `$base_url` that is at another scheme, host or port | Sent there | The request transform fails. If the webhook has a user name or password in it, which such a URL cannot have, the server does not start |
| A header a transform adds that is there already | Both are sent | It replaces the other |
| `Content-Length`, `Transfer-Encoding` or `Connection` in `add_headers`, and the method `CONNECT` | Accepted | Refused |
| An answer that is transformed | Of any size | At most 16 MiB, or the attempt fails |
| Headers in the log of a transformed request | The configured ones | The names of those sent |
| What a cron trigger with a transform sends | Has the transforms themselves in its payload, so in `$body` | Has not |
| Transforms of a one-off event | Accepted, and lost | Refused |

Not there:

- A payload of selected columns, and `trigger_on_replication`.
- `cleanup_config`: retention is set for all triggers at once.
- Hasura's metadata API. Redelivering, firing by hand and one-off events have routes of their own, and triggers are configured, not created at run time.
- Any limit on the addresses a webhook may be at.

## Tests

The integration tests need a superuser on PostgreSQL 13 or later:

```console
$ DATABASE_URL=postgres://postgres:postgres@localhost:5432/postgres \
    cargo test -p postrust-events -- --include-ignored
```

## License

MIT
