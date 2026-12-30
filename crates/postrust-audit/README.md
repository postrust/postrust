# postrust-audit

An audit log for [Postrust](https://postrust.org/): a row in `postrust.audit_log` for every write the API was asked for, saying when, by whom, what, and how it ended.

It is a plugin for [`postrust-server`](../postrust-server), added to a binary of your own. It is not published yet.

**It is a best-effort record of requests, not proof of every change.** Rows are written after the answer, and some can be lost: see [What is promised](#what-is-promised). Changes made without the API are not in it at all.

## Setting it up

### 1. Generate the SQL

The server never creates tables. This crate generates the SQL, and you apply it as a migration:

```rust,no_run
use postrust_audit::sql;

fn main() -> anyhow::Result<()> {
    println!("BEGIN;");
    println!("{}", sql::install_sql());
    // The role in PGRST_DB_URI. It may add rows, and nothing else.
    println!("{}", sql::grant_sql("authenticator")?);
    // Only with `keep_for`. See "Retention".
    println!("{}", sql::grant_retention_sql("authenticator")?);
    println!("COMMIT;");
    Ok(())
}
```

Apply it **as another role than the server's**. Whoever creates the table owns it, and an owner may change and delete rows. All of it can be applied more than once.

### 2. Add the plugin

```rust,no_run
use postrust_audit::AuditLog;
use postrust_server::{Builder, Host};
use std::net::SocketAddr;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = postrust_core::AppConfig::try_from_env()?;
    let app = Builder::new(config, Host::SERVER)
        .plugin(AuditLog::new())
        .build()
        .await?;

    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await?;
    // `with_connect_info` is what gives the log the client's address.
    let service = app
        .router
        .into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, service).await?;
    Ok(())
}
```

| Setting | Default | |
|---|---|---|
| `reads(true)` | off | Also log REST reads, GraphQL queries and subscriptions, and GraphQL documents that could not be read |
| `keep_for(duration)` | for ever | Delete older rows |
| `queue_capacity(rows)` | 10,000 | Rows that can wait to be written |
| `stats()` | | A handle with `written()` and `dropped()`. Take it before giving the plugin to the builder |

The server does not start when the table is missing, is not the one expected or may not be written to, and the error names the SQL to apply. A host without background work (AWS Lambda) is refused: a function is frozen once it has answered, with its rows still unwritten.

## The table

| Column | |
|---|---|
| `id`, `at` | When the operation began, by the server's clock |
| `transport` | `rest`, `graphql` or `graphql-ws` |
| `kind` | `write`; with `reads(true)` also `read`, `subscription` and `unknown` |
| `method`, `path` | Of the request, without the query string. For `graphql-ws`, of the request that opened the connection |
| `operation_name`, `root_fields` | Of GraphQL: `insert_users_one`, by their names in the schema and not their aliases |
| `database_role`, `hasura_role` | What it ran as. REST has no Hasura role |
| `user_id`, `subject` | `x-hasura-user-id`, and the token's `sub` |
| `admin_secret` | Whether the admin secret was given. `hasura_role` and `user_id` are then what the holder of the secret said they were |
| `outcome` | `succeeded`, `failed` or `unanswered` |
| `status` | The HTTP status. GraphQL mostly answers 200 whatever happened, so go by `outcome` |
| `duration_ms` | |
| `client_addr` | The peer's address. Behind a reverse proxy that is the proxy's; `X-Forwarded-For` is not read |
| `request_id`, `trace_id` | As in the server's own log lines |

```sql
-- What one user changed today
SELECT at, method, path, root_fields, outcome
FROM postrust.audit_log
WHERE user_id = '42' AND at > current_date
ORDER BY at;
```

There is an index on `at` only. Add those your questions need.

`unanswered` is a request whose client went away first. Its write was usually rolled back, but may have been kept if it was being committed at that moment.

## What is and is not logged

**Logged**

- REST: every `POST`, `PATCH`, `PUT` and `DELETE`, whether it succeeded or not. A `POST` to `/rpc/...` too, unless every function of that name is declared `STABLE` or `IMMUTABLE`.
- GraphQL mutations, over HTTP and over a WebSocket, whether they succeeded or not. **Each operation of a batch has a row of its own.** A mutation with several root fields is one row that lists them. Actions and remote schemas are root fields like any other.
- A write whose caller was refused -- an invalid token, a wrong admin secret -- with its status and nobody's name.

**Never logged**

- Request and response bodies, GraphQL variables and the text of the query.
- The query string. **So `DELETE /api/users?id=eq.7` is logged as `DELETE /api/users`**: which rows were changed is not in the log.
- Tokens, the admin secret, cookies and other headers. Of a token's claims only the roles, `sub` and `x-hasura-user-id`.

**Gaps to know about**

- **SQL that does not go through the API**: `psql`, migrations, other applications, and the work of background tasks.
- **The routes of plugins and of `Builder::nest`**, the admin routes of `postrust-events` included.
- **A WebSocket that is refused when it connects**, for a bad token say. No operation was asked for. Those on a connection that was accepted are all logged.
- What was refused before the API had it: a GraphQL body that is not a GraphQL request, one that is too large, or whatever a layer in front turned away, such as a rate limit added after this plugin.
- A function declared `STABLE` that calls one that writes, and a `GET` of a function, which runs in a read-only transaction. Use `reads(true)` to have them.
- What a trigger or a function changed on behalf of a request, beyond the request itself.

## What is promised

- **Logging does not slow or fail a request.** A row goes into a queue in memory, and a background task writes what has gathered about ten times a second.
- **At most once.** A row is never written twice. It is lost
  - when the server is stopped or dies, for what was still in the queue: about a tenth of a second of rows while the database keeps up, and everything since while it does not;
  - when the queue is full. That is counted by `stats().dropped()` and logged at error, so watch for it.
- While the database cannot be reached, or the server's role may not write, the rows wait and are tried again.

There is no strict mode that refuses a request it cannot log. A write is committed before its outcome is known here, so such a mode could only record what was intended, and would claim more than it does. Where the record has to be as durable as the change, make it with a trigger on the table, in the same transaction.

## Security

- **Callers cannot reach the log.** They have no rights on it, and it is in the schema `postrust`, which the API does not serve. The server refuses to start if `PGRST_DB_SCHEMAS` lists that schema. Do not grant rights on the table to a role that callers are given, and do not put a view of it or a `SECURITY DEFINER` function that reads it in a schema that is served. A role with such rights is warned about at start-up.
- **The server's role can only add rows**: not read, change or delete them. A server that is taken over can still add false ones, and with `grant_retention_sql` it can delete.
- **Do not connect the server as a superuser** or as the owner of the table. Either can do as it likes with the log.
- **What a client sends is text a client chose**: the path, the operation name, the request id. Each is cut to a length, in the middle and marked `...`, and rid of control characters. Escape it before showing it on a page. A client that puts a secret in its operation name has put it in the log.
- **Anybody can add rows**, by sending writes that are refused, and enough of them at once fill the queue, so that the rows of others are dropped with theirs. Put a rate limit in front of a server that is open to the world -- a plugin added *after* this one -- and have somebody told when `stats().dropped()` goes up.
- The log is personal data: who did what, when and from where. Decide how long to keep it.

## Retention

`keep_for(duration)` deletes older rows, looked for every ten minutes, a thousand at a time. The server's role needs `sql::grant_retention_sql`, and with it could empty the log. Where that matters, leave it out and delete from a scheduled job that connects as another role. Several servers share one table, and the shortest limit among them counts.

There is no route to read the log over HTTP: the server's role would need the right to read it. Query the table.

## Tests

```bash
DATABASE_URL=postgres://postgres:postgres@localhost:5432/postrust_test \
  cargo test -p postrust-audit -- --include-ignored
```

`DATABASE_URL` must name a superuser. The tests create roles and `postrust.audit_log`, and drop them again.
