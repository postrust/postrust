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
| `roles` | none | Hasura roles that may use it, beside an administrator |
| `comment` | none | The field's description in the schema |

`{{NAME}}` in the handler's URL or in a header's value stands for an environment variable, as in Hasura. It is read once, by `Actions::new`, which fails if it is not set.

`Actions::new` also checks that every type is declared and used where it can be, that no two actions or types have one name, and that all of it makes a GraphQL schema. A name that a table or another plugin has already stops the server from starting.

### Types

`ObjectType` for answers, `InputType` for arguments, and `EnumType` and `ScalarType` for either. A scalar of your own takes and gives any JSON.

**A scalar that a column is of** (`uuid`, `timestamptz`, `jsonb`) is in the schema already, so it is declared with `ScalarType::of_tables("uuid")`, which uses the schema's own where it has one and adds the scalar where it has not (a role's schema has it only when a column the role may read is of that type).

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

`session_variables` is the session this server verified, never what a client says of itself. An argument the client leaves out is left out of `input`, and one given as null is null.

| The handler answers | The client gets |
|---|---|
| 2xx with JSON of the output type | the fields it selected |
| 2xx with anything else | an error that names the action and, for JSON, the place |
| 4xx with `{"message": "...", "extensions": {"code": "...", ...}}` | that message as the error, with the code |
| anything else, a redirect, or nothing in time | an error that names the action; the detail is in the log |

**The answer is checked in full**, whether or not a field was selected: a non-null field that is missing or null, a list that is not one, a string for an `Int`, a value the enum does not have. What the handler has beside the declared fields is passed over.

**Codes.** The older form, `{"message": ..., "code": ...}`, is read too. As in Hasura, a `code` beside `extensions` is passed over. The handler's `extensions` reach the client whole, with a `path` added and a `code` of `unexpected` where it gave none.

### Headers

A handler is sent `Content-Type`, `User-Agent` and the headers you configure. With `forward_client_headers` it is sent the client's too, `Authorization` and `Cookie` among them, except:

- those about the request itself: `Content-Length`, `Content-MD5`, `User-Agent`, `Host`, `Origin`, `Referer`, `Accept`, `Accept-Encoding`, `Accept-Language`, `Accept-Datetime`, `Cache-Control`, `Connection`, `DNT`, `Content-Type`, which is Hasura's list, and `Content-Encoding` and `Expect`;
- the hop-by-hop headers and `Sec-WebSocket-*`;
- every `x-hasura-*` header, the admin secret included, also written with `_`;
- one with the name of a header you configured, which is sent instead.

As in Hasura, `Host`, `User-Agent` and `Origin` go as `X-Forwarded-Host`, `X-Forwarded-User-Agent` and `X-Forwarded-Origin`, unless the request already has those.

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
| Read | `name`, `comment`, `type`, `kind: synchronous`, `handler`, `arguments`, `output_type`, `headers`, `forward_client_headers`, `ignored_client_headers`, `timeout`, `permissions`; `scalars`, `enums`, `input_objects`, `objects` |
| The action is left out and listed | `kind: asynchronous`, `request_transform`, `response_transform` |
| The field is left out and listed | `relationships` on an object type |
| Read and listed | A type that is not declared, which in Hasura is a column type: it becomes a `ScalarType::of_tables`, with what is said of that [above](#types). An `ignored_client_headers` that leaves out some of Hasura's own list: those are still not sent |
| Refused | A key that is not known, or a value that cannot be read. Nothing is loaded, and the error names every entry and the key |

A configured `Content-Type` is passed over, since Hasura sends its own in its place.

## Differences from Hasura

Checked against the source of 2.48.1 (`GraphQL/Execute/Action.hs`, `RQL/Types/Action.hs`, `Authentication/Session.hs`).

Not supported:

- Asynchronous actions.
- Request and response transforms.
- Relationships from an action's answer to a table.
- Passing on a handler's `Set-Cookie`.
- An inherited role having the actions of its roles. It has to be listed itself.

Different:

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

## Mutations

What a handler does is not part of the database transaction. If an operation writes to your tables and calls an action, and either fails, your rows are rolled back and what the handler did stays done. If the database write came first, its transaction, and the locks it holds, stay open while the handler answers, so keep the timeout of such an action short.

## Security

- **Where requests go** is your configuration and nothing else. No part of a query reaches the URL. A URL that points to a private address is accepted, since an internal service is a normal thing to configure.
- **What a handler may believe**: `session_variables`, if it knows the request is from here. One that anyone else can reach needs a secret to tell them apart, as a configured header.
- **Logs**: an error never holds the URL or a header's value. The log has the first 1 KiB of an answer that could not be used at all (a 5xx, or no JSON), which may have something of your users in it.

## Tests

```bash
docker run --rm -d --name postrust-actions-test -p 55471:5432 -e POSTGRES_PASSWORD=postgres postgres:16-alpine
DATABASE_URL=postgres://postgres:postgres@localhost:55471/postgres \
  cargo test --package postrust-actions -- --include-ignored
```

Most need no database. The handlers are servers the tests start themselves.
