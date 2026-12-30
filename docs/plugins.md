# Plugins

A plugin is a Rust value linked into your binary and given to
`postrust_server::Builder::plugin`. It can serve routes, as
[`Builder::nest`](./custom-routes.md) does, and it can also do what a router
cannot:

- work while no request is being answered: deliver events, run a schedule,
  tidy up;
- check at start-up that it can work, and stop the server if it cannot;
- hear that the schema cache was reloaded.

And it can wrap the whole application in a layer, as `Builder::layer` does, so
that something made of several of these is added in one call.

You add one from a small binary crate of your own, set up as
[Custom Routes](./custom-routes.md#quick-start) describes. A complete,
compiling example is in
[`examples/plugin-rate-limit`](../examples/plugin-rate-limit), and is walked
through [below](#walkthrough-a-rate-limit).

## Plugin, Nest or Layer

| You want to | Use |
|---|---|
| Serve endpoints of your own | `Builder::nest` |
| See or refuse every request, the API's included | `Builder::layer` |
| Do background work, check something at start-up, or react to a schema reload | `Builder::plugin` |
| Package any of these together as one thing | `Builder::plugin` |

If all you have is a router, `nest` is less to write and serves it the same
way, and the same goes for a layer on its own and `Builder::layer`. A plugin is
for when there is more than one part, as the rate limit has: a single
`.plugin(...)` adds all of them, and none can be forgotten.

## A Small Plugin

Every method but `name` has a default, so a plugin implements the hooks it
uses:

```rust
use axum::{routing::get, Router};
use postrust_server::plugin::{BackgroundTask, Plugin, PluginContext};
use postrust_server::AppState;
use std::sync::Arc;

struct Heartbeat;

impl Plugin for Heartbeat {
    fn name(&self) -> &'static str {
        "heartbeat"
    }

    fn routes(&self) -> Option<(String, Router<Arc<AppState>>)> {
        let router = Router::new().route("/", get(|| async { "beating" }));
        Some(("/heartbeat".to_string(), router))
    }

    fn background(&self, _ctx: PluginContext) -> Option<BackgroundTask> {
        Some(Box::pin(async {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                tracing::info!("still here");
            }
        }))
    }
}
```

```rust
let app = Builder::new(config, Host::SERVER)
    .plugin(Heartbeat)
    .build()
    .await?;
```

`plugin` may be called as many times as you like.

## The Hooks

| Method | Default | What it is for |
|---|---|---|
| `name` | none, required | What logs and errors call the plugin |
| `requires_background` | `false` | Refusing a host where it could not work |
| `routes` | `None` | Routes beside the API |
| `layer` | the router unchanged | Seeing, refusing or changing every request |
| `init` | `Ok(())` | Refusing to start when something it needs is missing |
| `background` | `None` | Work done for as long as the server runs |
| `on_reload` | does nothing | Hearing that the schema cache was reloaded |

`Builder::build` calls them in this order: `name`, `requires_background` and
`routes` before it connects to anything; `init` for every plugin once the
database is connected and the schema cache loaded; then `background`; and
`layer` last, around the finished router. `on_reload` comes later, whenever
there is a reload.

### `name`

Unique among the plugins of one application, and not empty. `build()` returns
an error for two plugins of one name.

### `routes`

A prefix and a router. The prefix follows [the rules for
`nest`](./custom-routes.md#prefixes), and is checked against the server's own
paths, your nests and every other plugin's routes. The router is served as a
nested one is: the same CORS policy, body limit, `OPTIONS` handling and shared
`Arc<AppState>`.

A plugin's handler is an ordinary handler, so it can take the caller as a
[`User`](./custom-routes.md#running-as-the-caller) and run queries as them.

### `layer`

Given the whole application as a `Router`, and returns it wrapped. This is the
rate limit's:

```rust
fn layer(&self, router: Router) -> Router {
    router.layer(middleware::from_fn_with_state(self.limits.clone(), enforce))
}
```

It is outside everything the server serves and the server's own layers, so it
sees each request as it arrived, before the CORS policy and before the token is
verified. Of several plugins with a layer, the one added last is the outermost;
a layer given to `Builder::layer` is outside all of them, wherever in the chain
it was given.

For something only the plugin's own routes need, put the layer on the router
that `routes` returns instead.

#### Who the caller turned out to be

A layer that needs to know who a request was for, or what a GraphQL request
asked, does not verify the token or read the body itself. It asks to be told,
with `postrust_server::observe::observe`, on the request it passes on:

```rust
use postrust_server::observe::{observe, OperationKind};

async fn log_writes(mut request: Request, next: Next) -> Response {
    let path = request.uri().path().to_string();
    observe(request.extensions_mut(), move |operation| {
        if operation.kind == OperationKind::Write {
            let role = operation.identity.as_ref().map(|who| who.role.as_str());
            tracing::info!(path, role, outcome = ?operation.outcome, "a write");
        }
    });
    next.run(request).await
}
```

The function is called once for each `Operation` the API answered:

| Field | |
|---|---|
| `transport` | `Rest`, `GraphQl` or `GraphQlWebSocket` |
| `kind` | `Read`, `Write`, `Subscription`, or `Unknown` for a GraphQL document that could not be read. A REST call of a function is a write unless it is a `GET`, or the function is declared `STABLE` or `IMMUTABLE` |
| `identity` | The database role, the Hasura role, the token's `sub`, `x-hasura-user-id`, and whether the admin secret was given. `None` for a caller who was refused. No token and no other claims |
| `name`, `fields` | Of GraphQL: the operation's name and its root fields |
| `outcome`, `status` | `Succeeded`, `Failed` or `Unanswered`, and the HTTP status where there is one |
| `duration`, `request_id`, `trace_id` | |

- **One request can be several operations.** Each part of a GraphQL batch is
  one, and so is each operation over a WebSocket, told of when it is answered
  and long after the request that opened the connection was.
- **An operation nobody got an answer to is told of too**, as `Unanswered`: a
  client that hangs up while its write is being committed does not go unseen.
- **It is for telling, not for deciding.** By then the operation is over. The
  function is called on the request's own task before the answer goes out, so
  note what it was told and return, and never panic in it.
- **Only the API is observed**: not `/_/health`, not the admin UI, and not the
  routes of a plugin or a nest, which know their own caller. Nor is what was
  refused before the API had it: a GraphQL body that is not a GraphQL request,
  a WebSocket whose `connection_init` is refused, whatever another layer turned
  away.
- **It costs nothing on a request nobody observes.** One that is observed has
  its GraphQL document parsed once more, and over REST its token checked once
  more, which counts as a second lookup in the token cache's statistics.

`crates/postrust-audit`, an audit log, is built on this.

#### Refusing by the verified caller

A layer sees a token, not who it is, so it cannot limit a role or a user by
itself. `postrust_server::observe::admit` puts a gate on the request: a
function asked about each operation once its caller is verified and before it
runs, which answers `Ok(())` or a `Refusal`.

```rust
use postrust_server::observe::{admit, Refusal};

async fn limit(mut request: Request, next: Next) -> Response {
    admit(request.extensions_mut(), |operation| {
        let who = operation.identity.as_ref().and_then(|who| who.user_id.as_deref());
        match over_the_limit(who) {
            true => Err(Refusal::new(429, "slow down").code("too-many").retry_after(30)),
            false => Ok(()),
        }
    });
    next.run(request).await
}
```

Over REST the refusal is the response: its status, a body in PostgREST's shape
with the code, and `Retry-After` if given. Over GraphQL it is an error with
`extensions.code` in a 200, for that operation alone: the other parts of a
batch, and the other operations of a WebSocket, are asked about one by one.
Over a WebSocket it is a `next` message with that error, then `complete`, and
the connection stays open. GraphQL has no place for `Retry-After`, so say in the
message when to come back.

An operation whose caller was not verified is not asked about; the server
refuses it itself. The gate is synchronous and runs on the request's task:
decide from what is in memory. Observers are told of a refused operation as
one that failed.

The rate limit [below](#walkthrough-a-rate-limit) is built on this.

### `init`

Called once, after the database is connected and the schema cache is loaded,
and before anything is served. It is for what a constructor cannot know: that
the tables the plugin needs are there, that the server may read them. An error
stops `build()`, which returns it with the plugin's name in front:

```rust
use postrust_server::plugin::{Init, Plugin, PluginContext};

struct Outbox;

impl Plugin for Outbox {
    fn name(&self) -> &'static str {
        "outbox"
    }

    fn init<'a>(&'a self, ctx: &'a PluginContext) -> Init<'a> {
        Box::pin(async move {
            // No rows wanted: this fails if the table is missing, or may not
            // be read by the role the server connects as.
            sqlx::query("SELECT 1 FROM app.outbox LIMIT 0")
                .execute(&ctx.state.pool)
                .await?;
            Ok(())
        })
    }
}
```

It is called on every host, Lambda included, one plugin after another in the
order they were added. No plugin's background task starts until every `init`
has succeeded. The server does not listen until it returns, so check something
and return; work that takes a while belongs in `background`.

A setting that can be checked without the database is better refused by your
own constructor, or in `main`, before there is a builder at all.

### `background`

Called once, after the database is connected and the schema cache is loaded.
It returns a future, which the server spawns:

- one that returns is finished, and is not started again;
- one that panics is not restarted either, so handle errors inside your loop.
  In a build that unwinds the panic takes down only the task; the published
  binaries are built with `panic = "abort"`, where it takes the process;
- either way of stopping is logged under the plugin's name;
- nothing tells it that the server is stopping; see [Stopping](#stopping).

It is given a `PluginContext`, whose `state` is the shared `AppState` (the
pool, the schema cache, the configuration) and whose `host` is what you gave
the builder. The pool connects as the authenticator role, and a background
task has no caller: its queries run with every grant that role has.

For a connection that has to stay the same one from one statement to the next --
`LISTEN`, a session's advisory lock, a temporary table -- take it from
`ctx.state.session_pool()` and not from `ctx.state.pool`, which may go through a
pooler. It is the pool of
[`PGRST_DB_DIRECT_URI`](./configuration.md#behind-a-connection-pooler) where that
is set, and `ctx.state.pool` where it is not. It has five connections, which the
server and every plugin share: hold one, and run ordinary queries on the other
pool.

### `on_reload`

See [Schema Reloads](#schema-reloads).

### `graphql`

Root fields of your own on the GraphQL schema, with the server's `graphql`
feature. It returns a `SchemaExtension`, which is asked to add to every
schema the server builds:

```rust
use postrust_server::graphql::async_graphql::dynamic::{FieldFuture, TypeRef};
use postrust_server::graphql::async_graphql::Value;
use postrust_server::graphql::{RootField, SchemaExtender, SchemaExtension, Scope};

struct Version;

impl SchemaExtension for Version {
    fn name(&self) -> &str {
        "version"
    }

    fn extend(&self, scope: Scope<'_>, schema: &mut SchemaExtender) -> Result<(), String> {
        // Only for the administrator's schema and the role `support`.
        if !matches!(scope.role, None | Some("support")) {
            return Ok(());
        }
        schema.query_field(RootField::new(
            "service_version",
            TypeRef::named_nn(TypeRef::STRING),
            |_| FieldFuture::new(async { Ok(Some(Value::from(env!("CARGO_PKG_VERSION")))) }),
        ));
        Ok(())
    }
}
```

`extend` runs once for the unrestricted schema (`scope.role` is `None`) and
once for each role the permission document names, at start-up and again on
every reload. Keep it cheap and free of IO; read what it needs in `init`,
which has run by the time `graphql` is asked for the extension.

**Which roles get a field is yours to decide.** The permission document is
about tables, and a field you add is not one, so nothing checks it for you:
what you add to a role's schema, that role can call. Two cases to keep in
mind:

- A server with no permission document answers *everyone* from the
  unrestricted schema, so a field added when `scope.role` is `None` is public
  there.
- A resolver that queries the database through the pool runs as the
  authenticator role, outside the caller's transaction, with no row-level
  security of the caller's applied.

What an extension cannot do:

- Replace anything. A root field or a type whose name is already in the
  schema, or that two extensions both add, is refused. A role whose schema
  hits such a clash is answered as a role with nothing granted, with an error
  in the log. A clash in the unrestricted schema stops the server from
  starting; one that first appears on a schema reload keeps the previous
  schema in service.
- Reach a role the permission document does not name. That schema is built
  without extensions.

#### A subscription field

`SchemaExtender::subscription_field` takes a `SubscriptionRootField`: a name,
a type, and a resolver that returns a stream of values. It may not take the
name of a field the subscription root has. Where the server has subscriptions
off there is no such root, and the field is left out rather than refused.

The stream is the plugin's own: what wakes it and how often it looks are its
decisions, and its cost is paid for every client that subscribes. The server
ends it as it ends a table's -- with the connection, when the caller's token
expires, and when the metadata changes -- and does not check again who may
read what it yields; a stream that outlives a decision about access has to
make it again at each look. A stream cannot yield null for an object type;
end it instead.

#### Response headers

A resolver that calls `ctx.ctx.append_http_header(name, value)` has the header
put on the HTTP response, when the operation had no error. In a batch the
headers of every operation are put together. A WebSocket has no response to
carry them.

#### A field answered with a table's rows

`SchemaExtender::rows_field` makes a field for one of the plugin's own object
types that is answered with rows of a table: those whose columns equal the
values a closure gives for the object being resolved. It is how an answer
that came from somewhere else is joined to the database.

```rust
let key: RowsKey = Arc::new(|ctx| {
    Ok(ctx.parent_value.try_downcast_ref::<serde_json::Value>().ok()
        .map(|parent| vec![parent["user_id"].clone()]))
});
if let Some(field) =
    schema.rows_field("public", "users", "user", Rows::One, &["id".to_string()], key)?
{
    object = object.field(field);
}
```

The rows are read by the table's own list reader as whoever is asking, with
the join as one more condition: the role's row filter and limit apply, the
selection may name only what the role may read, and `Rows::Many` takes the
arguments the table's list field takes. It returns `None` where the schema
being built has no such rows to give -- a role that may not read the table or
a column of the join -- and the plugin leaves the field out. A table or column
that does not exist is an error, and stops the start. A null in the key joins
to nothing without asking the database. A number or boolean in the key is
compared as text cast to the column's type, so `7` finds a text column's
`"7"`. A list or an object in the key is an error. The objects one selection
is resolved on are read together: one query for all of them (a thousand keys
to a statement), in which each key has its own rows, so `limit`, `order_by`
and the role's row limit hold for each object as they would alone. Objects
with the same key are read once. `Rows::Aggregate` makes the field the
table's `<table>_aggregate` type instead -- numbers about the rows each
object is joined to, and the rows -- with the same arguments; it is null for
a null key, and there is no such field for a role that may not aggregate the
table. Below a mutation that has written, the rows
are read in its transaction, so they include what it wrote.

#### A field on a table's rows

`SchemaExtender::table_field` adds a field to the type of a table's rows,
answered from columns of the row:

```rust
schema.table_field(
    TableField::new("public", "author", "profile", TypeRef::named("Profile"), |ctx, row| {
        let id = row.get("id").cloned();
        FieldFuture::new(async move { /* look `id` up somewhere */ Ok(None) })
    })
    .requires(["id"]),
);
```

The resolver is handed the columns it said it requires, by the table's own
column names, whether or not the request asked for them. The field is answered
wherever a row is: from the table's roots, through a relationship, under an
aggregate's `nodes`, in what a mutation returns, and in a subscription.

Who gets it is narrowed by more than the extension's choice of roles. A role
that cannot read the table does not get the field, and neither does a role
that cannot read every column it requires, since the field is a function of
them. A field that takes the name of a column, a relationship or another added
field is refused, and so is one on a table or a column that does not exist.

The resolver is called once per row. One that asks another service should
gather the rows of a request and ask once. Selecting such a field through a
relationship makes the query read every column of the related rows, not only
the ones named.

The resolver finds the caller in the context's data as a
`postrust_server::graphql::context::GraphQLContext`.

## Requests to Other Servers

Send a request to a configured URL with `postrust_server::outbound::Client` and
not with a client of your own. It is reqwest's, and keeps to
[`PGRST_OUTBOUND_DENY_PRIVATE`](./configuration.md#outbound-requests): make it in
the plugin's constructor, and in `init` give it
`ctx.state.config.outbound_deny_private` and `check` the URL, so that a refused
address stops the start.

## Hosts Without Background Work

A server process (`Host::SERVER`) runs background tasks. AWS Lambda
(`Host::LAMBDA`) freezes a function between invocations, so there they are not
started. What that means for a plugin is its own to say:

- `requires_background` returning `false`, the default: the plugin is accepted
  on Lambda, its `init` is run, its routes and layer are served, and
  `background` and `on_reload` are never called.
- `requires_background` returning `true`: `build()` returns an error on Lambda,
  naming the plugin, before connecting to anything.

Return `true` when the plugin is wrong, and not merely less useful, without its
task. A plugin that is accepted and never runs is found out from the events it
did not deliver.

## Stopping

There is no shutdown hook. Nothing tells a plugin that the server is stopping,
because nothing tells the server: it ends with its process, and a background
task ends with it, at whatever `.await` it had reached.

So a task must be one that can be cut off anywhere. Work that has to survive
that belongs in the database, not in the task's memory:

- keep each piece of work as a row, and mark it done only once it is done;
- claim a row under a lease, a time after which the claim no longer counts,
  rather than with a flag. A flag set by a process that has since died is never
  cleared; a lease runs out, and another process takes the row;
- expect a piece of work to be done twice now and then, when a process dies
  between doing it and saying so, and make that harmless.

This is no more than a crash or a lost machine asks for already. The rate limit
needs none of it: its counters may be forgotten.

## Schema Reloads

The schema cache is reloaded on `NOTIFY` when `db_channel_enabled` is on. A
plugin that keeps something derived from the cache can hear of it in two ways.

`on_reload` is called after each successful reload, one plugin after another in
the order they were added. It is not `async` and should not block: note that
something changed, and return. A panic in it is logged and the other plugins
still hear of the reload, in a build that unwinds; with `panic = "abort"`, as in
the published binaries, it takes the process.

```rust
use postrust_server::plugin::{Plugin, PluginContext};
use std::sync::atomic::{AtomicBool, Ordering};

struct TableList {
    stale: AtomicBool,
}

impl Plugin for TableList {
    fn name(&self) -> &'static str {
        "table-list"
    }

    fn on_reload(&self, _ctx: &PluginContext) {
        self.stale.store(true, Ordering::Release);
    }
}
```

A background task that is already a loop can wait for `ctx.reloaded()` beside
whatever else it waits for:

```rust
use postrust_server::plugin::{BackgroundTask, Plugin, PluginContext};
use std::time::Duration;

struct TableCount;

impl Plugin for TableCount {
    fn name(&self) -> &'static str {
        "table-count"
    }

    fn background(&self, mut ctx: PluginContext) -> Option<BackgroundTask> {
        Some(Box::pin(async move {
            let mut ticks = tokio::time::interval(Duration::from_secs(60));
            loop {
                tokio::select! {
                    _ = ticks.tick() => {}
                    _ = ctx.reloaded() => tracing::info!("schema reloaded"),
                }
                let tables = ctx.state.schema_cache().await.tables.len();
                tracing::info!("{tables} tables");
            }
        }))
    }
}
```

Reloads are counted, not queued: two in quick succession may be seen as one.
That is right for "read the cache again" and wrong for anything that needs each
one. With `db_channel_enabled` off, neither ever fires.

## Acting as the Caller

What a role may do with a row is decided where GraphQL operations are
answered, and nowhere else: SQL a route runs as the caller's database role
does not go by the permission document. A plugin whose routes must respect
it can ask the server itself. [`layer`](#layer) is handed the whole
application; a plugin may keep a clone of that `Router`, put it on the
requests under its own prefix, and have its routes send it
`POST /v1/graphql` with the caller's headers -- in process, with no socket.
Whatever identifies a caller and limits them then applies unchanged.
`crates/postrust-storage` is built this way; see `src/caller.rs` there.

## Metrics From a Plugin

A plugin records metrics through OpenTelemetry's global meter:
`opentelemetry::global::meter("my-plugin")`. With the server's `otel` feature,
`postrust_server::otel::init_metrics` installs the server's provider there, so
a plugin's metrics appear at `/metrics` and over OTLP beside the server's.
`crates/postrust-events` and `crates/postrust-actions` do this behind their
own `otel` feature. The rules:

- Make instruments in [`init`](#init) or later, and call `init_metrics` before
  `Builder::build`. An instrument made before the provider is installed never
  records, and nothing says so.
- Depend on the same `opentelemetry` version as the server. Another version
  has a global meter of its own; `cargo tree -i opentelemetry` should show
  one.
- `/metrics` does not show the scope, so give metrics names of their own:
  `my_plugin.*`.
- Labels are names from configuration and fixed words, never what a caller
  sent.
- An observable gauge's callback is not async and runs while a scrape waits.
  Have it read a figure a background task keeps, not ask the database.

## Walkthrough: a Rate Limit

[`examples/plugin-rate-limit`](../examples/plugin-rate-limit) lets each caller
make so many requests in a window of time and refuses the rest with 429, going
by who the server verified them to be. It is teaching material rather than a
production limiter: the counters are in one process's memory, so a restart
forgets them, and three replicas allow three times the limit.

```
src/
├── main.rs      → Configuration, and the Builder
├── plugin.rs    → The plugin: its layer, status route and background task
├── layer.rs     → The middleware, and the gate it puts on each request
└── limiter.rs   → The counting, with no HTTP in it
```

Try it with a small limit:

```bash
export PGRST_DB_URI=postgres://...
export RATE_LIMIT_REQUESTS=5 RATE_LIMIT_WINDOW_SECS=30
cargo run --manifest-path examples/plugin-rate-limit/Cargo.toml

curl localhost:3000/_/rate-limit
for i in 1 2 3 4 5 6; do curl -i localhost:3000/api; done
```

The sixth request of the loop is refused, with a `Retry-After` header saying how
many seconds are left of the window. Send a token with a `sub` or an
`x-hasura-user-id`, and that user has a window of their own.

`RATE_LIMIT_REQUESTS` is for each caller. `RATE_LIMIT_ADDRESS_REQUESTS`, ten
times that unless it is set, is for each address; [The layer and the
gate](#the-layer-and-the-gate) says why there are two.

### One plugin, three parts

Counting has to happen in front of the whole API, which is a layer's place.
The totals are read from a route, and old counters are evicted by a background
task. All three use the same counters, so the plugin owns them:

```rust
pub struct RateLimit {
    limits: Limits,
}

impl RateLimit {
    pub fn new(per_caller: u32, per_address: u32, window: Duration) -> Self {
        RateLimit {
            limits: Limits {
                callers: Arc::new(Limiter::new(per_caller, window, MAX_CLIENTS)),
                addresses: Arc::new(Limiter::new(per_address, window, MAX_CLIENTS)),
            },
        }
    }
}
```

and `main` adds the whole of it with one call:

```rust
let app = Builder::new(config, Host::SERVER)
    .plugin(RateLimit::new(limit, per_address, window))
    .build()
    .await?;
```

There is no way to add the status route without the limit it reports on, or the
limit without its housekeeping. It has no `init`: it needs nothing of the
database, and `main` has already refused a limit that is not a whole number
above zero.

### The layer and the gate

`Plugin::layer`, shown [above](#layer), wraps the application in this
middleware:

```rust
pub async fn enforce(State(limits): State<Limits>, mut request: Request, next: Next) -> Response {
    if PROBES.contains(&request.uri().path()) {
        return next.run(request).await;
    }
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(peer)| peer.ip());
    if let Decision::Refused { retry_after } = limits.addresses.check(peer, Instant::now()) {
        return too_many_requests(retry_after);
    }

    let callers = limits.callers;
    admit(request.extensions_mut(), move |operation| {
        // Always there: the server asks only about a verified caller.
        let Some(who) = &operation.identity else {
            return Ok(());
        };
        match Caller::of(who, peer) {
            Some(caller) => count(&callers, caller, Instant::now()),
            None => Ok(()),
        }
    });
    next.run(request).await
}
```

It keeps two limits, each where what it goes by is known:

- **By caller, in the gate.** The layer runs before the token is verified, so
  a limit it kept by token would give a new window to every made-up one. The
  [gate](#refusing-by-the-verified-caller) is asked once the server knows who it
  is, and goes by the verified user id, or `sub`: the same user with a refreshed
  token is still the same user. A caller with neither is anonymous, and told
  apart by address. The admin secret is not limited.
- **By address, in the layer.** The gate is not asked about a caller who was
  refused, so on its own it would let somebody guess at tokens for ever. The
  address needs nothing the client sent to be believed. This limit is the looser
  one, because an office of users has one address.

The gate counts operations rather than requests. With the server's `graphql`
feature, ten mutations in one batch are ten, and so are ten over one WebSocket.

A plugin's layer is outside everything the server does, which has
consequences the example deals with or points out:

- **It sees health checks.** They are let through uncounted: an orchestrator
  refused its probe restarts a server that is only busy.
- **It is outside the CORS policy.** The layer's own 429 carries no CORS
  headers, so a browser on another origin reports a network error, and preflight
  requests are counted by address too. The gate's refusal is the API's response
  and has them.

Behind a reverse proxy the address is the proxy's, so all anonymous callers are
one, and everybody together shares the limit by address: keep that one at the
proxy, and set it high here. The number of windows is capped, so addresses cannot
exhaust memory; once the cap is reached, newcomers share one window until the
next eviction.

The address is there only because `main` serves the router with it:

```rust
let service = app
    .router
    .into_make_service_with_connect_info::<SocketAddr>();
axum::serve(listener, service).await?;
```

### The status route and the eviction

`routes` serves the totals at `/_/rate-limit`, beside the built-in
`/_/health`:

```rust
fn routes(&self) -> Option<(String, Router<Arc<AppState>>)> {
    let limits = self.limits.clone();
    let status = move || async move { Json(status(&limits)) };
    Some((
        "/_/rate-limit".to_string(),
        Router::new().route("/", get(status)),
    ))
}
```

From a run with a limit of 3 for each caller and 30 for each address, every 20
seconds:

```json
{
  "addresses": {"allowed": 17, "clients": 1, "limit": 30, "refused": 0},
  "callers": {"allowed": 9, "clients": 3, "limit": 3, "refused": 4},
  "window_seconds": 20
}
```

Anybody who can reach the API can read it, so it reports totals and nothing
about any one client.

`background` evicts the windows that have ended:

```rust
fn background(&self, _ctx: PluginContext) -> Option<BackgroundTask> {
    let Limits { callers, addresses } = self.limits.clone();
    Some(Box::pin(async move {
        let mut ticks = tokio::time::interval(callers.window());
        loop {
            ticks.tick().await;
            let now = Instant::now();
            let evicted = callers.evict_stale(now) + addresses.evict_stale(now);
            tracing::debug!("Rate limit: evicted {evicted} stale client(s)");
        }
    }))
}
```

Without it a limiter would reach its cap and stay there, with every new
client sharing one window. So `requires_background` returns `true`, and the
plugin is refused on a host that would never run the task.

### Testing it

`Limiter::check` and `Limiter::evict_stale` are given the time rather than
reading the clock, so the tests move it forward by adding to an `Instant` and
nothing sleeps. The layer's tests give a bare `Router` to the plugin's own
`layer`, send it requests with `tower::ServiceExt::oneshot`, and need no
database.

## What a Plugin Is Not

**Not loaded at run time.** There is no plugin directory and no setting that
turns one on. Adding a plugin means building a binary, and the stock `postrust`
binary takes none.

**Not where access to tables is decided.** What a role may see is settled by
the database and where the GraphQL schema is built, from a cache already
reduced to that role. A plugin runs beside that rather than inside it. A binary
built without some plugin must not be one that serves more than it should.

**Not sandboxed.** A plugin holds the pool, as the authenticator. Treat one as
code of your own: written or reviewed by you.

## Not There Yet

- A plugin can add GraphQL root fields ([`graphql`](#graphql)), and that is
  what `crates/postrust-remote-schema` is built on (see its README), a
  field on a table's rows, and a subscription field.
- A plugin cannot ask for the GraphQL schema to be rebuilt. A resolver it adds
  can read the request's headers from `GraphQLContext::client_headers`, and
  those include the caller's credentials: pass on only what was asked for.
- A gate ([`admit`](#refusing-by-the-verified-caller)) can refuse an
  operation by its verified caller and cannot change it: not the role it runs
  as, not its session, not its text.
- There is no shutdown signal, by design for now. See [Stopping](#stopping).

## Next Steps

- See [Custom Routes](./custom-routes.md) for handlers, `User` and `begin_as`
- See [Deployment](./deployment.md) for building and deploying your own binary
- See [Configuration](./configuration.md) for all available options
