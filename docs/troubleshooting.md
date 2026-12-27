# Errors and troubleshooting

Find an [error code](#error-codes), or a symptom below. The server's log has more
than the response does: a request's `x-request-id` response header appears on
every line logged for it.

## The server does not start

The last line of the log names the cause.

| It says | What to do |
|---|---|
| `password authentication failed` | The user or password in `DATABASE_URL` is wrong. A password with `@`, `/`, `:` or `#` in it has to be percent-encoded |
| A connection refused or timed out | The host is wrong as seen from the server. Inside a container, `localhost` is the container: use the database container's name, or `host.docker.internal` |
| A boolean setting is refused | Use `true` or `false`. A typo stops the server rather than being taken as `false` |
| The port is already in use | Set `PGRST_SERVER_PORT`, or publish another port with `docker run -p` |

A value that cannot be parsed for other settings is ignored with a `WARN` naming
it, and the default is used. See
[What happens to a value it cannot use](./configuration.md#what-happens-to-a-value-it-cannot-use).

## The server runs and nothing can reach it

A binary listens on `127.0.0.1`. Set `PGRST_SERVER_HOST=0.0.0.0`. The published
images already do.

## 404 for a table that exists

An empty body and a `404` mean that the path is not one the server has. Tables
are under `/api`: `/api/todos`, not `/todos`. PostgREST's paths need
[compatibility mode](./compat-mode.md).

A `404` with `PGRST205` means that the path is right and the table is not in the
schema cache. One of these is true:

- **Its schema is not exposed.** Add it to `PGRST_DB_SCHEMAS`.
- **No role has a grant on it.** The cache holds only what a role the server can
  switch to may use. `GRANT` it, and check that the role is itself granted to
  the one Postrust connects as.
- **It is newer than the cache.** Run `NOTIFY pgrst, 'reload schema'` with
  `PGRST_DB_CHANNEL_ENABLED=true`, or restart.

## An empty list where rows were expected

Row-level security hid them, which is not an error. Check that:

- there is a policy for this role and this operation. With row-level security on
  and no policy, no rows are visible;
- the claim the policy reads is in the token, under that name;
- you are not comparing with a superuser's view of the table, which skips
  policies.

[Test it as the caller](./securing-your-api.md#4-test-it-as-the-caller) shows how
to see what the policy sees.

## Every user sees every row

- Row-level security may not be enabled: a policy does nothing until it is.
- The request may be reading a [view](./securing-your-api.md#views), which uses its
  owner's access.
- The role in the token, or the anonymous role, may be a superuser, the table's
  owner or a `BYPASSRLS` role. Policies apply to none of them.

## 401 or 403

| Code | Meaning | Usual cause |
|---|---|---|
| `PGRST300` | No JWT secret is configured (`500`) | Set `PGRST_JWT_SECRET` or `PGRST_JWT_JWKS_URL` |
| `PGRST301` | The token could not be verified | Signed with another secret, or by a key the server does not have |
| `PGRST302` | No token, and no anonymous role | Send a token, or set `PGRST_DB_ANON_ROLE` |
| `PGRST303` | Verified, and refused | Expired, or the wrong audience or issuer. The message says which |
| `PGRST504` | The role lacks a grant, or a policy's `WITH CHECK` refused the row | `401` with no token, `403` with one |

A token whose `role` is not a database role, or not one granted to the login role,
is a `401` too.

## "Database error" says nothing

By default a database error is answered with a general message, because
PostgreSQL's own would describe your schema. The full text is in the log. To send
it to clients:

- `PGRST_DB_ERRORS_VERBATIM=P0001` passes on messages your functions raise with a
  plain `RAISE EXCEPTION`;
- `PGRST_DB_ERRORS_VERBATIM=true` passes on all of them;
- `PGRST_DEBUG=true` adds details while developing.

See [Database errors in their own words](./configuration.md#database-errors-in-their-own-words).

## A subscription answers once and then is slow

The table has no trigger, so changes are found by the periodic refresh, every 30
seconds. See [PostgreSQL setup](./realtime.md#postgresql-setup).

If the trigger is there, a pooler may be in the way: see the next section.

## Errors behind PgBouncer

`prepared statement "..." does not exist` means the pooler is in transaction mode.
Set `PGRST_DB_PREPARED_STATEMENTS=false`.

In that mode notifications are lost without an error: `NOTIFY pgrst, 'reload
schema'` does nothing, and subscriptions and event triggers are late. Set
`PGRST_DB_DIRECT_URI` to a URI that reaches PostgreSQL itself. See
[Behind a connection pooler](./configuration.md#behind-a-connection-pooler).

`unsupported startup parameter: extra_float_digits` is PgBouncer's. Give it
`ignore_startup_parameters = extra_float_digits`.

## "the address is not a public one"

`PGRST_OUTBOUND_DENY_PRIVATE` is on, and a webhook, an action, a remote schema or
another configured URL leads to a private address. See
[Outbound Requests](./configuration.md#outbound-requests).

## A write with tx=rollback was saved

`Prefer: tx=rollback` is not implemented, and the write commits. See
[Prefer](./api-reference.md#prefer).

## Error codes

REST errors have one shape:

```json
{"code": "PGRST205", "message": "...", "details": null, "hint": null}
```

### The request

| Code | Status | Meaning |
|---|---|---|
| `PGRST100` | 400 | The query string could not be parsed. Often a missing operator: `id=5` should be `id=eq.5` |
| `PGRST101` | 405 | Only `GET`, `HEAD` and `POST` call a function, and `GET` only a `STABLE` or `IMMUTABLE` one |
| `PGRST102` | 400 | The body is not valid for its `Content-Type` |
| `PGRST103` | 416 | The range cannot be satisfied |
| `PGRST105` | 405 | A `PUT` has to filter on the whole primary key with `eq`, and nothing else |
| `PGRST106` | 406 | The schema asked for is not exposed. The hint lists those that are |
| `PGRST107` | 406 | No response in the media type `Accept` names |
| `PGRST108` | 400 | A filter names an embedded resource that is not in `select` |
| `PGRST114` | 400 | `PUT` does not take `limit` or `offset` |
| `PGRST115` | 400 | The key in a `PUT` body differs from the one in the address |
| `PGRST116` | 406 | One object was asked for, and there were none or several |
| `PGRST117` | 405 | The method is not supported here |
| `PGRST118` | 400 | Cannot order by a related table that may have many rows |
| `PGRST122` | 400 | An unknown preference, with `handling=strict` |
| `PGRST123` | 400 | Aggregates are off. Set `PGRST_DB_AGGREGATES_ENABLED=true` |
| `PGRST124` | 400 | More rows would change than `max-affected` allows |
| `PGRST125` | 404 | The path is not one the REST API serves |
| `PGRST126` | 404 | The OpenAPI document is turned off |

### The schema

| Code | Status | Meaning |
|---|---|---|
| `PGRST200` | 400 | No foreign key relates the two tables. After adding one, reload the schema cache |
| `PGRST201` | 300 | Several relationships match. Name one, as in `users!orders_customer_id_fkey(*)` |
| `PGRST202` | 404 | No function with that name takes those arguments |
| `PGRST203` | 300 | Several overloads of the function match |
| `PGRST204` | 400 | No such column |
| `PGRST205` | 404 | No such table in the schema cache. See [above](#404-for-a-table-that-exists) |

### Authentication

| Code | Status | Meaning |
|---|---|---|
| `PGRST300` | 500 | The server has no JWT secret |
| `PGRST301` | 401 | The token could not be verified |
| `PGRST302` | 401 | Anonymous access is off |
| `PGRST303` | 401 | The token's claims were refused |

### The database

| Code | Status | Meaning |
|---|---|---|
| `PGRST503` | 409 or 400 | A constraint: `409` for a duplicate or a missing reference, `400` for a null or a failed check |
| `PGRST504` | 401, 403 or 400 | Permission denied, or a column or type the query got wrong |
| `PGRST505` | 401 | The database refused the credential or the role |
| `PGRST500` | Varies | Any other database error, `RAISE EXCEPTION` included |
| `PGRST111`, `PGRST112`, `PGRST121` | 500 | A function set headers, a status or a `PGRST` error in the wrong form |

In [compatibility mode](./compat-mode.md) this last group is replaced by
PostgreSQL's own codes, such as `42501` and `23505`.

GraphQL errors have another shape, and a status of `200`. See
[Errors](./graphql.md#errors).

## Still stuck

Search or open a [GitHub issue](https://github.com/postrust/postrust/issues), or
ask in [Discussions](https://github.com/postrust/postrust/discussions). Give the
version (`curl localhost:3000/_/health`), the request, the response and the log
lines with its request id. Remove tokens and passwords first.
