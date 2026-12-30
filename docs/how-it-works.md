# How it works

Postrust sits between clients and PostgreSQL and holds no application data. It
reads the database's schema to learn what to serve, turns each request into one
SQL statement, and lets PostgreSQL decide what the caller may see.

```
            REST  /api/...        ┌──────────────────────────┐
 client ─────────────────────────▶│ 1. verify the token      │
            GraphQL /v1/graphql   │ 2. plan against the      │        ┌────────────┐
                                  │    schema cache          │───────▶│ PostgreSQL │
 client ◀─────────────────────────│ 3. run as the token's    │◀───────│ grants, RLS│
               JSON               │    role                  │        └────────────┘
                                  └──────────────────────────┘
```

## What happens to a request

1. **The token is verified.** Its signature, expiry, audience and issuer are
   checked, and its `role` claim names a database role. With no token the
   request runs as `PGRST_DB_ANON_ROLE`, or is refused if there is none. See
   [Authentication](./authentication.md).
2. **The request is planned.** The path, filters and embeds, or the GraphQL
   document, are checked against the schema cache. A table or relationship that
   is not there is refused here, before the database is asked.
3. **A transaction begins as that role.** The equivalent of this runs first:

   ```sql
   BEGIN;
   SET LOCAL ROLE web_user;
   SELECT set_config('request.jwt.claims', '{"role":"web_user","sub":"alice"}', true);
   ```

4. **The query runs.** Grants decide which tables and columns the role may use,
   and row-level security decides which rows. Policies read the claims set
   above.
5. **The transaction commits**, and the answer goes back as JSON. The role and
   claims end with the transaction, so the next request on that pooled
   connection starts clean.

A GraphQL mutation that names several root fields runs them all in one such
transaction. A subscription runs a new one each time it reads the query again.

## Three kinds of role

| Role | Example | What it is for |
|---|---|---|
| The login role | `authenticator` | What Postrust connects as. `LOGIN NOINHERIT`, with no privileges of its own |
| The anonymous role | `web_anon` | Requests with no token. `NOLOGIN` |
| User roles | `web_user`, `web_admin` | Named by a token's `role` claim. `NOLOGIN` |

The login role must be granted each of the others, since it can only switch to a
role it is a member of. That grant is also the outer limit: a token naming any
other role gets nowhere.

## The schema cache

Postrust reads tables, columns, keys and functions once, at start-up. It keeps
those that a role the login role can become may use.

So after a migration, or a new `GRANT` on a table nobody could use before, the
server has to be told:

- set `PGRST_DB_CHANNEL_ENABLED=true`, and run this at the end of each migration:

  ```sql
  NOTIFY pgrst, 'reload schema';
  ```

- or restart it.

Until then a new table is a `404` with `PGRST205`. A change to a policy, or to
data, needs no reload.

## Where to put things

| You want to | Use |
|---|---|
| Hide a table | Keep it in a schema that is not in `PGRST_DB_SCHEMAS` |
| Limit who may use a table or column | `GRANT` |
| Limit which rows | [Row-level security](./securing-your-api.md) |
| Validate a value | `CHECK` constraints and triggers |
| Do several things at once | A function, called at `/api/rpc/<name>` |
| Check every REST request | A function named by [`PGRST_DB_PRE_REQUEST`](./configuration.md#database-settings) |
| Call another service, or receive webhooks | [Custom routes](./custom-routes.md), in Rust |
| Tell clients about changes | [Subscriptions](./realtime.md) |

## Where it runs

The same request pipeline runs as a server, in AWS Lambda and in Cloudflare
Workers. They do not all serve the same things:

| | REST | GraphQL | Subscriptions |
|---|---|---|---|
| Server, Docker, Kubernetes | Yes | Yes | Yes |
| [AWS Lambda](./deployment.md#aws-lambda) | Yes | Yes | No |
| [Cloudflare Workers](./workers.md) | Yes | No | No |
