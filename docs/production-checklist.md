# Production checklist

Work through this before real traffic. Each item names the setting or command
that does it.

## Access

- [ ] **Every exposed table has row-level security**, or is meant to be public.
  Run the [audit queries](./securing-your-api.md#audit-what-is-exposed).
- [ ] **Postrust connects as a `NOINHERIT` role with no privileges of its own**,
  not as a superuser or the tables' owner. See
  [The role Postrust connects as](./authentication.md#the-role-postrust-connects-as).
- [ ] **Functions are not executable by everyone.** See
  [Functions](./securing-your-api.md#functions).
- [ ] **The JWT secret is random and not in version control.** Generate one with
  `openssl rand -hex 32`. If an identity provider signs your tokens, use its
  public keys instead, with
  [`PGRST_JWT_JWKS_URL`](./authentication.md#keys-from-a-jwks-url).
- [ ] **Tokens are checked for audience and issuer**: `PGRST_JWT_AUD` and
  `PGRST_JWT_ISS`. Unset, neither is checked.
- [ ] **Tokens expire.** A token with no `exp` claim is valid for ever.

## Network

- [ ] **TLS ends in front of the server**, at a load balancer, a
  [reverse proxy](./deployment.md#reverse-proxy) or
  [postrust-proxy](./proxy.md).
- [ ] **TLS is used to the database**, with `sslmode=verify-full` in the
  connection string.
- [ ] **CORS names your origins.** `PGRST_SERVER_CORS_ORIGINS` allows every origin
  until you set it.
- [ ] **`/admin` is not public.** It asks for no credentials. Block it at the
  proxy.
- [ ] **The admin port stays private.** `PGRST_ADMIN_SERVER_PORT` serves health
  checks and metrics, for your cluster only.
- [ ] **If anyone but you writes webhook, action or remote schema URLs**,
  `PGRST_OUTBOUND_DENY_PRIVATE=true`, and a firewall that keeps the server from
  what it has no business reaching. See
  [Outbound Requests](./configuration.md#outbound-requests).

## Limits

- [ ] **Rows are capped** with `PGRST_MAX_ROWS`. Unset, a request with no `limit`
  returns the whole table.
- [ ] **Slow queries are stopped**, with a `statement_timeout` for each role in
  [`PGRST_ROLE_SETTINGS`](./configuration.md#role-settings).
- [ ] **Aggregates stay off** unless you need them. They are off by default.
- [ ] **Requests are rate limited** at the proxy. Postrust itself does not do it.
- [ ] **The connection pool fits the database.** `PGRST_DB_POOL_SIZE` is per
  instance: instances times pool size, plus everything else that connects, has to
  stay under PostgreSQL's `max_connections`.
- [ ] **Behind PgBouncer in transaction mode**, `PGRST_DB_PREPARED_STATEMENTS=false`,
  and `PGRST_DB_DIRECT_URI` names PostgreSQL itself. Without the second, schema
  reloads never arrive and subscriptions are late. See
  [Behind a connection pooler](./configuration.md#behind-a-connection-pooler).

## Speed

- [ ] **Columns used in policies and filters have indexes.**
- [ ] **Large tables are not counted on every page.** `Prefer: count=exact` reads
  every matching row. `count=planned` and `count=estimated` do not.

## Operation

- [ ] **The image is pinned to a version**, not `latest`.
- [ ] **Liveness is `/_/health` and readiness is `/_/ready`.** The second also
  checks the database.
- [ ] **Migrations reload the schema cache.** Set `PGRST_DB_CHANNEL_ENABLED=true`
  and end each migration with `NOTIFY pgrst, 'reload schema'`, or restart.
- [ ] **Logs are structured**, with `PGRST_LOG_FORMAT=json`. Each line carries the
  request's `x-request-id`.
- [ ] **`PGRST_DEBUG` is off.** It puts the database's own error details in
  responses.
- [ ] **Metrics and traces are collected.** See
  [Observability](./observability.md).
- [ ] **The database is backed up, and a restore has been tried.**

## Before an upgrade

- [ ] Read [the release notes](https://postrust.org/releases/) for every version in
  between.
- [ ] Run the new version against a copy of the database, and send it your clients'
  own requests.
- [ ] Know [what a version number promises](./stability.md).
