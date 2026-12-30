# postrust-actions

Hasura actions for [Postrust](https://postrust.org/): query and mutation fields of your own, answered by an HTTP handler, beside the ones generated from your tables. The handler is sent what Hasura sends it, so one written for Hasura can be kept.

It is a plugin for [`postrust-server`](../postrust-server), added to a binary of your own. It is not published yet.

## Using it

```rust,no_run
use postrust_actions::{Action, Actions, EnumType, InputType, ObjectType};
use postrust_server::{Builder, Host};
use std::time::Duration;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let actions = Actions::new(
        [
            Action::mutation("place_order", "{{SHOP_URL}}/orders")
                .argument("items", "[ItemInput!]!")
                .argument("speed", "Speed")
                .returns("PlacedOrder!")
                .header_from_env("x-action-secret", "ACTION_SECRET")
                .timeout(Duration::from_secs(10))
                .roles(["customer"])
                .comment("Place an order and charge for it"),
            // Administrators only, since nobody else is named.
            Action::query("stock_value", "{{SHOP_URL}}/stock-value").returns("Float!"),
        ],
        [
            InputType::new("ItemInput")
                .field("sku", "String!")
                .field("count", "Int!")
                .into(),
            EnumType::new("Speed").value("NORMAL").value("EXPRESS").into(),
            ObjectType::new("PlacedOrder")
                .field("id", "ID!")
                .field("total", "Float!")
                .into(),
        ],
    )?;

    let config = postrust_core::AppConfig::try_from_env()?;
    let app = Builder::new(config, Host::SERVER)
        .plugin(actions)
        .build()
        .await?;

    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await?;
    axum::serve(listener, app.router).await?;
    Ok(())
}
```

```graphql
mutation { place_order(items: [{sku: "a1", count: 2}]) { id total } }
```

| Setting | Default | |
|---|---|---|
| `argument` | none | A name and a GraphQL type |
| `returns` | required | The type of the answer |
| `header`, `header_from_env` | none | Sent with every request to the handler |
| `forward_client_headers` | off | Send the client's own headers on, see [below](#headers) |
| `ignore_client_headers` | none | Of those, ones to hold back too |
| `timeout` | 30 s | For one request, up to its last byte; at most an hour |
| `max_response_bytes` | 16 MiB | A larger answer is dropped and the field fails |
| `request_transform`, `response_transform` | none | Change what is sent and what is read, see [below](#transforms) |
| `roles` | none | Hasura roles that may use it, beside an administrator |
| `comment` | none | The field's description in the schema |

`{{NAME}}` in the handler's URL or in a header's value stands for an environment variable, as in Hasura. It is read once, by `Actions::new`, which fails if it is not set.

`Actions::new` also checks that every type is declared and used where it can be, that no two actions or types have one name, and that all of it makes a GraphQL schema. A name that a table or another plugin has already stops the server from starting.

### Types

`ObjectType` for answers, `InputType` for arguments, and `EnumType` and `ScalarType` for either. A scalar of your own takes and gives any JSON.

**A scalar that a column is of** (`uuid`, `timestamptz`, `jsonb`) is in the schema already, so it is declared with `ScalarType::of_tables("uuid")`, which uses the schema's own where it has one and adds the scalar where it has not (a role's schema has it only when a column the role may read is of that type).

### Relationships to tables

An object type can have a field answered with rows of a table, joined where fields of the handler's answer equal columns: Hasura's `relationships` on a custom type.

```rust
use postrust_actions::{ObjectType, TableRelationship};

let session = ObjectType::new("Session")
    .field("token", "String!")
    .field("user_id", "Int!")
    .relationship(TableRelationship::object("user", "public", "users").on("user_id", "id"))
    .relationship(TableRelationship::array("orders", "public", "orders").on("user_id", "user_id"));
```

The rows are read as the table's own list field reads them, for whoever is asking: the role's row filter and limit apply, an array relationship takes `where`, `order_by`, `limit`, `offset` and `distinct_on`, and the table's own relationships can be selected beyond it. A role that may not read the table, or a column joined on, does not have the field and keeps the rest of the type. A null in a field joined on joins to nothing. The fields joined on need not be selected, but the handler has to answer them.

The objects of an answer are read together: one query for a relationship under an action that answers a list, however long (a thousand objects to a statement), with `limit` and `order_by` holding for each object. In a mutation that has written to a table before the action, the rows are read in that transaction and see what it wrote.

## Asynchronous actions

`Action::asynchronous` is Hasura's `kind: asynchronous`: a mutation that answers with an id at once, while the handler is called in the background, and a query field of the same name for the result.

```graphql
mutation { send_report(month: "2026-01") }   # "4b2f6a55-0b1f-4d8a-9a3e-0d3b7c1f8e11"

query { send_report(id: "4b2f6a55-0b1f-4d8a-9a3e-0d3b7c1f8e11") { id created_at output { url } errors } }
```

`output` and `errors` are both null until the call is settled. A subscription field of the same name answers the same thing, now and each time it changes, where the server has subscriptions on. It looks once a second until the call is settled, and not after. For an id that is not the caller's to read, or not a call at all, the stream completes without an answer (Hasura answers an error for an unknown id).

### Setting it up

Calls are kept in a table, `postrust.action_log`, in the schema `postrust-events` uses too. As there, the server never creates it. This crate generates the SQL and you apply it as a migration:

```rust,no_run
use postrust_actions::sql;

fn main() -> anyhow::Result<()> {
    // Once, and again after upgrading this crate.
    println!("{}", sql::install_sql());
    // What the role in PGRST_DB_URI needs, unless it owns the table.
    println!("{}", sql::grant_sql("authenticator")?);
    // Only with `Actions::keep_results_for`.
    println!("{}", sql::grant_retention_sql("authenticator")?);
    Ok(())
}
```

Grant it to that role alone, and not to the roles your callers are given: whoever can write to the table can have a handler called with a session they made up.

With an asynchronous action among them, `Actions` stops the server from starting when the table is missing or may not be used, and on a host without background work (AWS Lambda). With synchronous ones alone it needs neither.

### What happens to a call

- **It is queued in the mutation's own transaction**, with the writes to your tables beside it. If the mutation fails, on either side of it, nothing was queued and the handler is never called.
- **It is made at most once**, by one server however many there are. A handler that fails is not called again, as in Hasura.
- **It may be lost to a crash, and then says so.** When a server stops with a call under way, nobody can tell whether the handler did its work. The call gets an error that says that, 30 seconds after the action's timeout would have been up, rather than being made again (`postrust-events` does deliver again) or staying unsettled for ever, as in Hasura.
- It is picked up within about a second, and a server has at most 10 calls of one action under way.
- A call of an action that no server has any more stays `created` in the table.

`errors` is `{"error": ..., "path": "$", "code": ...}`, Hasura's shape for it, with the handler's `extensions` added when there is more in them than a code.

### Who may read a result

An administrator, and a caller of a role the action is open to **whose session variables are all those of the caller that started it**, role included. To anybody else the answer is null, as for an id that never was. So a caller whose token gets another `x-hasura-*` claim can no longer read what it started, and callers with the same session, every anonymous one say, are kept apart only by the id, which is random.

### What is stored

| | |
|---|---|
| The arguments, the session variables, the answer or the errors | until the row is deleted |
| With `forward_client_headers`, the client's headers **that the handler will be sent**, `Authorization` and `Cookie` among them | in plain text, until the call is settled |

A header that is [never sent on](#headers), the admin secret included, is not stored, nor is a configured one. Without `forward_client_headers` no header is. Backups and the write-ahead log keep what was there for as long as you keep them.

Nothing is deleted unless you ask: `Actions::keep_results_for(Duration)` deletes a call that long after it was settled.

## What a handler is sent, and answers

A `POST` with this body:

```json
{
  "action": {"name": "place_order"},
  "input": {"items": [{"sku": "a1", "count": 2}]},
  "session_variables": {"x-hasura-role": "customer", "x-hasura-user-id": "42"},
  "request_query": "mutation { place_order(items: [{sku: \"a1\", count: 2}]) { id total } }"
}
```

`session_variables` is the session this server verified, never what a client says of itself. An argument the client leaves out is left out of `input`, and one given as null is null. For an asynchronous action `request_query` is null, as in Hasura.

| The handler answers | The client gets |
|---|---|
| 2xx with JSON of the output type | the fields it selected |
| 2xx with anything else | an error that names the action and, for JSON, the place |
| 4xx with `{"message": "...", "extensions": {"code": "...", ...}}` | that message as the error, with the code |
| anything else, a redirect, or nothing in time | an error that names the action; the detail is in the log |

**The answer is checked in full**, whether or not a field was selected: a non-null field that is missing or null, a list that is not one, a string for an `Int`, a value the enum does not have. What the handler has beside the declared fields is passed over.

**Codes.** The older form, `{"message": ..., "code": ...}`, is read too. As in Hasura, a `code` beside `extensions` is passed over. The handler's `extensions` reach the client whole, with a `path` added and a `code` of `unexpected` where it gave none.

### Cookies

The `Set-Cookie` headers of a handler that succeeded are passed on to the client, at most 32 of them, when the whole operation succeeded: an operation with an error sets none. No other header of the handler's is. Over a WebSocket, and for an asynchronous action, there is no response to carry them and they are dropped.

### Headers

A handler is sent `Content-Type`, `User-Agent` and the headers you configure. With `forward_client_headers` it is sent the client's too, `Authorization` and `Cookie` among them, except:

- those about the request itself: `Content-Length`, `Content-MD5`, `User-Agent`, `Host`, `Origin`, `Referer`, `Accept`, `Accept-Encoding`, `Accept-Language`, `Accept-Datetime`, `Cache-Control`, `Connection`, `DNT`, `Content-Type`, which is Hasura's list, and `Content-Encoding` and `Expect`;
- the hop-by-hop headers and `Sec-WebSocket-*`;
- every `x-hasura-*` header, the admin secret included, also written with `_`;
- one with the name of a header you configured, which is sent instead.

As in Hasura, `Host`, `User-Agent` and `Origin` go as `X-Forwarded-Host`, `X-Forwarded-User-Agent` and `X-Forwarded-Origin`, unless the request already has those.

## Transforms

An API that was not written for Hasura can answer an action, with templates that make its request and read its answer: Hasura's REST connectors, `request_transform` and `response_transform`.

```rust
use postrust_actions::{Action, RequestTransform, ResponseTransform};

let user = Action::query("user_name", "{{USERS_URL}}")
    .argument("id", "Int!")
    .returns("String")
    .header_from_env("authorization", "USERS_TOKEN")
    .request_transform(
        RequestTransform::new()
            .method("GET")
            .url("{{$base_url}}/users/{{$body.input.id}}")
            .query("as", "{{$session_variables['x-hasura-user-id']}}")
            .remove_body()
            .remove_header("content-type"),
    )
    .response_transform(ResponseTransform::new().body(
        r#"{{ if $response.status == 200 }} {{ $body.user.name }}
           {{ else }} {"message": "no such user"} {{ end }}"#,
    ));
```

The templates are [Kriti](../postrust-kriti), and [event triggers](../postrust-events) have the same ones, out of [one crate](../postrust-webhook-transform). They are parsed by `Actions::new`, which names the action, the part and the place of one that is wrong.

| `RequestTransform` | |
|---|---|
| `method` | Not a template |
| `url` | In place of the handler's. **A query in it is not sent**: that is what the next two are for |
| `query`, or `query_string` | In place of the query of the handler's URL, which is sent otherwise. One that comes to `null` is left out |
| `body`, `form` or `remove_body` | JSON, a form, or nothing. The `Content-Type` stays `application/json` until a `header` says otherwise |
| `header`, `remove_header` | `header` replaces one of that name. `Content-Length`, `Transfer-Encoding` and `Connection` cannot be given |

| A template can name | in a request's | in a response's |
|---|---|---|
| `$body` | the whole [payload](#what-a-handler-is-sent-and-answers): `$body.input.id` | what the handler answered, null if that is no JSON |
| `$base_url` | the handler's URL | |
| `$query_params` | its query, as a list of a name and a value each | |
| `$response.status` | | the HTTP status |
| `$request` | | what was sent, if there is a request transform: `$request.body.body`, `$request.body.base_url` |
| `$session_variables`, `getSessionVariable("x-hasura-role")` | the session | the session |

Every template of a request sees it as it was before any of them. Environment variables are not filled in in a template, as in Hasura: have the handler's URL or a configured header name one.

**A response transform is evaluated whatever the status is**, and what it makes is then read as [an answer](#what-a-handler-is-sent-and-answers) with that status. So one for a handler that refuses anything has to make a `message` of a 4xx, as above.

A template that fails fails the field: the client is told "its request transform failed" and the log says where and why, without a value. Nothing was sent if it was the request's. If it was the response's, the handler has done its work.

## Who may use an action

An administrator and the roles given to `roles`. Another role's schema has neither the field nor the types that only such fields name. The permission document has to name a role for it to have a schema at all.

On a server with **no permission document** there is one schema for everybody, so everybody can *see* every action in introspection. Using one is still refused, before the handler is called, unless the caller is known as an administrator or as a listed role.

## From Hasura metadata

`Action::from_hasura_metadata` reads `actions` and `custom_types` from an exported metadata document (as `serde_json::Value`), or from an object with those two alone.

```rust,no_run
# use postrust_actions::{Action, Actions};
# fn run() -> anyhow::Result<()> {
let metadata = serde_json::from_str(&std::fs::read_to_string("metadata.json")?)?;
let read = Action::from_hasura_metadata(&metadata)?;
for ignored in &read.ignored {
    eprintln!("{ignored}");
}
let plugin = Actions::new(read.actions, read.types)?;
# let _ = plugin;
# Ok(())
# }
```

Nothing is run in another way than it was in Hasura. **Look at `ignored`**, which lists what is not there:

| | |
|---|---|
| Read | `name`, `comment`, `type`, `kind`, `handler`, `arguments`, `output_type`, `headers`, `forward_client_headers`, `ignored_client_headers`, `timeout`, `request_transform`, `response_transform`, `permissions`; `scalars`, `enums`, `input_objects`, `objects` |
| Refused | A relationship on an object type to a table of another source than the PostgreSQL one named `default` (or the only PostgreSQL one there is) |
| Read and listed | A type that is not declared, which in Hasura is a column type: it becomes a `ScalarType::of_tables`, with what is said of that [above](#types). An `ignored_client_headers` that leaves out some of Hasura's own list: those are still not sent. A `content_type` in a `request_transform` other than `application/json`: Hasura 2.48.1 does not read it either, and sends what `request_headers` says. A transform that names a session variable with `_` in it, which it [does not find here](#differences-from-hasura) |
| Refused | A key that is not known, or a value that cannot be read. Nothing is loaded, and the error names every entry and the key |

Transforms are read in version 2 and in version 1, which has a body's template in place of an object.

A configured `Content-Type` is passed over, since Hasura sends its own in its place.

An inherited role (`inherited_roles` in the metadata) has the actions of any role it is made of. In code, name it in `roles` itself.

## Differences from Hasura

Checked against the source of 2.48.1 (`GraphQL/Execute/Action.hs`, `GraphQL/Schema/Action.hs`, `RQL/Types/Action.hs`, `RQL/DDL/Webhook/Transform`, `Authentication/Session.hs`).

What a handler receives and a client gets back was also compared with a running 2.50.1.

Different:

- **A session variable with `_` in its name** has `-` here: `x-hasura-org_id` is `x-hasura-org-id` in `session_variables` and for a transform. Hasura keeps it as it was sent.
- **An error's `extensions`** have a `path` and a `code` added where the handler's have none. Hasura adds nothing to those of a handler, and gives `$` as the path of its own.
- **`X-Request-Id`** goes on with `forward_client_headers` only if the client sent one. Hasura makes one up.
- **`request_query` is written again** from the query as it was parsed: the same fields, arguments and fragments, but not the client's spacing or comments. What `@skip` and `@include` left out is not in it, nor are other operations of the same document.
- **A configured header wins** over the client's of the same name. In Hasura the client's wins unless `HASURA_GRAPHQL_CONFIGURED_HEADER_PRECEDENCE` says otherwise, which lets a client replace an action's secret.
- **Redirects are not followed**, and an answer is read up to a limit.
- **The answer is checked further**: nested objects, enum values and the built-in scalars of an object's fields as well. Hasura checks which fields of the outermost object are there.
- **A null in a list** of objects, enums or lists fails the field, since async-graphql cannot express it. One in a list of scalars is fine.
- **An error's `extensions`** reach the client only as far as [the server passes them on](#what-a-handler-is-sent-and-answers).
- **The detail of an internal error** goes to the log alone. Hasura can be told to send it to the client.
- More headers of the client's are held back: the hop-by-hop ones, `Sec-WebSocket-*`, `Content-Encoding`, `Expect`, and `x_hasura_...` as `x-hasura-...` is.
- A mutation selected twice under one name in one operation is refused, because it would be run twice.
- An enum may be the whole answer.

Different about transforms, beside [what is different about the templates](../postrust-kriti/README.md#differences-from-kriti):

- **A transformed URL is not mended.** One with `.` or `..` in its path, an `@` before the path, no host, or a scheme other than `http` and `https` fails the action. Hasura sends the first as it is, and cannot reach the others or goes to the handler's own URL.
- **A header a template makes replaces** the one of that name. Hasura's documentation says so, and it sends both.
- **`Content-Length`, `Transfer-Encoding` and `Connection`** are refused as headers to add, and `CONNECT` as a method.
- A query without any parameter is sent without the `?`.

Different about asynchronous actions:

- **Queued in the mutation's transaction.** Hasura writes to its metadata database, on its own.
- **A caller with another session gets null** always. Hasura compares the session only for an action whose output type has relationships. For any other, whoever may use the action and has the id is given the result.
- **An id that does not exist** is answered with null too, and so is another action's. In Hasura the first is an error, and the second is answered.
- **Fewer headers are stored**: Hasura stores all of the request's, whatever `forward_client_headers` says, and keeps them.
- **`output` is always nullable** in the schema. Hasura declares it as the action does and answers null all the same.
- **An action that returns a scalar** has the same `{ id created_at output errors }`. Hasura gives its query field the scalar's type.
- **The handler's `extensions`** are in `errors`, and a `code` in them is the code. Hasura drops them.
- A call under way when its server stops becomes an error. Hasura makes it again after an orderly stop, and leaves it `processing` for ever after a crash.
- The table is `postrust.action_log`, not `hdb_catalog.hdb_action_log`, and what is in Hasura's is not read.

## Metrics

With the cargo feature `otel` this crate records metrics through OpenTelemetry's global meter, so they are exported with [the server's own](../../docs/observability.md#metrics): over OTLP, and as Prometheus text at `/metrics` on the admin router. The feature is off by default, and without it nothing is measured and OpenTelemetry is not compiled in. It turns on `otel` of `postrust-server` too.

```toml
postrust-actions = { version = "0.1", features = ["otel"] }
```

**Call `init_metrics` before `Builder::build`.** An instrument belongs to the meter provider there was when it was made, and this crate makes its own while the application is built. Built first, it never records anything, and nothing says so.

```rust,no_run
use postrust_server::{custom, Builder, Host};

# #[cfg(feature = "otel")]
async fn start(plugin: postrust_actions::Actions) -> anyhow::Result<postrust_server::App> {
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
| `postrust.actions.calls` | `postrust_actions_calls_total` | counter, `{call}` | `action`, `kind`, `outcome` |
| `postrust.actions.call.duration` | `postrust_actions_call_duration_seconds` | histogram, `s` | `action`, `kind`, `outcome` |
| `postrust.actions.backlog` | `postrust_actions_backlog` | gauge, `{call}` | `action` |
| `postrust.actions.abandoned` | `postrust_actions_abandoned_total` | counter, `{call}` | `action` |

`kind` is `sync` or `async`. No label holds a call's id, a URL, a status code, a role or anything a handler said, so there are as many series as you have actions, times the outcomes.

| `outcome` | |
|---|---|
| `ok` | An answer of the action's type |
| `refused` | A 4xx with a `message`: the handler said no |
| `failed` | The handler could not be reached, or answered with neither a 2xx nor a 4xx, or the request could not be made |
| `timed_out` | No complete answer within the action's `timeout` |
| `bad_answer` | An answer that cannot be used: no JSON, too large, not of the action's type, a 4xx without a `message`, or a response transform that failed |
| `cancelled` | The call was dropped before its answer came, as when the client hangs up. The handler may have done its work |

- **Only calls are counted.** A request refused before one is made, for a role that may not use the action say, is not. An asynchronous action is counted when its handler is called and not when it is queued.
- **The duration** is from sending the request to the end of the answer, or until the call was dropped. A call that sent nothing has none.
- **The backlog** is the calls of an asynchronous action that no server has taken yet. Every server reports that of the database they share, so take the `max` over servers and not the `sum`. It is one query on the index that claiming uses, every 15 seconds and never in a scrape, and only while the metrics are being read (within the last 5 minutes). So the first scrape has none, a figure is up to 15 seconds old, and one that could not be renewed for a minute is left out. It stops counting at 100000 for each action, which then means "at least".
- **Abandoned calls** are those [lost to a crash](#what-happens-to-a-call), counted by the server that finds them. One of an action that this server does not have goes under the action `_OTHER`.

## Mutations

What the handler of a synchronous action does is not part of the database transaction. If an operation writes to your tables and calls an action, and either fails, your rows are rolled back and what the handler did stays done. If the database write came first, its transaction, and the locks it holds, stay open while the handler answers, so keep the timeout of such an action short.

## Security

- **Where requests go** is your configuration. No part of a query reaches the URL unless a `url` template puts it there. A template that does not use `$base_url` can name any host, as in Hasura, and the configured headers go with the request, so write the host out. One that uses `$base_url` has to come to a URL at the handler's scheme, host and port, or the action fails -- stricter than Hasura, where `{{$base_url}}{{$body.input.path}}` has a client lengthen the host's name. Put what a client sent through `escapeUri`.
- **What a template can see** is the payload, the handler's URL and the answer: not the configured headers, the client's, or the environment. What it makes of the session or the answer goes where it says. The admin secret is in none of it.
- A URL that points to a private address is accepted, since an internal service is a normal thing to configure. Set `PGRST_OUTBOUND_DENY_PRIVATE=true` to refuse it, and the same for what a `url` template makes.
- **What a handler may believe**: `session_variables`, if it knows the request is from here. One that anyone else can reach needs a secret to tell them apart, as a configured header.
- **At rest**: see [what is stored](#what-is-stored) for an asynchronous action.
- **Logs**: an error never holds the URL, a header's value, or a value a template had. The log has the first 1 KiB of an answer that could not be used at all (a 5xx, or no JSON), which may have something of your users in it.

## Tests

```bash
docker run --rm -d --name postrust-actions-test -p 55471:5432 -e POSTGRES_PASSWORD=postgres postgres:16-alpine
DATABASE_URL=postgres://postgres:postgres@localhost:55471/postgres \
  cargo test --package postrust-actions -- --include-ignored
```

The role has to be a superuser. Most need no database. The handlers are servers the tests start themselves.
