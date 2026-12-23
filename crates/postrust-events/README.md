# postrust-events

Event triggers for [Postrust](https://postrust.org/): a row is inserted, updated or deleted, and a webhook is told. The change is written to an outbox table in the same transaction as the row and delivered from there, so it survives a restart. The webhook receives Hasura's payload.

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
    // Only if old events are to be deleted. See "Retention".
    println!("{}", sql::grant_retention_sql("authenticator")?);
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

The server does not start when the outbox is missing or its role may not use it, and the error names the SQL to apply. A capture trigger that is missing is a warning, so the migration may land after the binary. A host without background work (AWS Lambda) is refused.

## Triggers from Hasura metadata

`EventTrigger::from_hasura_metadata` reads the event triggers out of an exported metadata document, versions 1 to 3, with or without the `{"metadata": ...}` around it:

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
    let _plugin = EventTriggers::new(read.triggers)?;
    Ok(())
}
```

A trigger is loaded in full or not at all:

| In the metadata | What happens |
|---|---|
| Not metadata, or two triggers of one name | The load fails |
| `request_transform`, `response_transform`, a payload of selected columns, `trigger_on_replication: true`, a `{{...}}` template in the URL or a header, a key this crate does not know | The trigger is left out and listed in `skipped`, with the reason |
| A trigger on another source than the PostgreSQL one named `default` (or the only PostgreSQL one there is) | The same |
| `cleanup_config` | The trigger is loaded, and the key is listed in `ignored`. Use retention instead |

**Look at `skipped`**: nothing is delivered for a trigger in it. `read.complete()?` gives the triggers only if there are none. The capture triggers still have to be created, with `sql::create_trigger_sql` for each trigger loaded. Turn a trigger off in Hasura before it is created here, or both deliver.

## Admin routes

| Route | |
|---|---|
| `GET /_/events` | Events, newest first, without their rows |
| `GET /_/events/{id}` | One event with its rows, session variables and latest 100 attempts |
| `POST /_/events/{id}/redeliver` | Deliver it again. Answers 202 |

The list takes `trigger`, `status`, `limit` (50 unless given, at most 200) and `before`, which is the `next` of the page before. The statuses are:

| `status` | |
|---|---|
| `pending` | Not attempted yet |
| `retrying` | Failed, and will be tried again at `next_attempt_at` |
| `delivered` | Answered with a 2xx |
| `dead` | Out of retries |

**They require an administrator**, because they show the rows and claims of every watched table, past that table's grants and policies. An administrator is a caller with either of:

- the Hasura admin secret (`PGRST_HASURA_ADMIN_SECRET`) in `x-hasura-admin-secret`, without an `x-hasura-role` other than `admin`;
- a verified token whose database role is the one given to `EventTriggers::admin_role("...")`. Name a role that exists for this.

With neither configured, every request is refused. `EventTriggers::without_admin_routes()` takes the routes away.

```console
$ curl -H "x-hasura-admin-secret: $SECRET" 'http://localhost:3000/_/events?status=dead'
$ curl -X POST -H "x-hasura-admin-secret: $SECRET" http://localhost:3000/_/events/$ID/redeliver
```

Redelivering makes the event as it was when it was captured: `pending`, due now, and with `tries` back at 0, so it has all its trigger's retries again. The attempts already logged are kept, and the new ones are numbered from 1 again. The `id` stays the same, so a webhook that deduplicates may ignore it. An event that is being delivered at that moment is refused with 409, and so is one of a trigger this server does not have.

No response holds a webhook's URL or a header's value. The log of an attempt has the names of the headers, and a webhook's response that repeats the URL or a header as it was sent is masked before it is stored. One shorter than 8 bytes, or encoded differently, is not recognised.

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

The time counts from the delivery, or from the last attempt of a dead event, and the log of the attempts goes with the event. The plugin looks every ten minutes and deletes in batches of 1000, each its own transaction. The server's role needs `sql::grant_retention_sql`. Only events of configured triggers are deleted, since another server may share the outbox; those of a trigger you have taken out are yours to delete.

## What is promised about delivery

- **At least once.** A webhook can see an event twice, when the server stops between the answer and the record of it, say. The `id` in the body is the same each time, and is what to deduplicate on.
- **Not in order.** Neither across rows nor for one row.
- **Several servers** can deliver from one outbox. An event is attempted by one of them at a time.
- Only a 2xx counts as delivered. A redirect is a failure, and is not followed.

Every attempt that fails, every event given up on and every cleanup that deleted something is logged through `tracing`, with the fields `trigger`, `event_id`, `attempt` and `status`. Deliveries are logged at debug.

## The webhook sees the whole token

`event.session_variables` holds Hasura's session variables for a write made over GraphQL. For one made over REST it holds **every claim of the verified token**: `sub`, `email`, `exp` and whatever private claims the issuer adds. The signature is not in it, so a webhook cannot act as the user, but it reads everything the token says about them. The same document is kept in `postrust.event_log` and in the log of every attempt.

So point a trigger only at a webhook that may know all of it, and keep out of the token what no webhook should.

## Tests

The integration tests need a superuser on PostgreSQL 13 or later:

```console
$ DATABASE_URL=postgres://postgres:postgres@localhost:5432/postgres \
    cargo test -p postrust-events -- --include-ignored
```

## License

MIT
