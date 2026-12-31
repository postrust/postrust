# Configuration

Postrust is configured entirely through environment variables, which is what containers and serverless platforms expect. A setting marked *New in 5.0* does nothing on 4.x.

## Required Variables

| Variable | Description | Example |
|----------|-------------|---------|
| `DATABASE_URL` | PostgreSQL connection string | `postgres://user:pass@host:5432/db` |

## Database Settings

| Variable | Description | Default |
|----------|-------------|---------|
| `PGRST_DB_URI` | Connection URI. `DATABASE_URL` is accepted too and wins where both are set | `postgresql://localhost/postgres` |
| `PGRST_DB_DIRECT_URI` | *New in 5.0.* A second URI to the same database, past any pooler, for the connections that have to stay the same one. See [Behind a connection pooler](#behind-a-connection-pooler) | (none) |
| `PGRST_DB_SCHEMAS` | Comma-separated list of schemas to expose | `public` |
| `PGRST_DB_ANON_ROLE` | Role for unauthenticated requests | (none) |
| `PGRST_DB_POOL_SIZE` | Connection pool size. `PGRST_DB_POOL` is accepted as PostgREST spells it | `10` |
| `PGRST_DB_POOL_TIMEOUT` | Seconds to wait for a pool connection before giving up | `10` |
| `PGRST_DB_TX_ISOLATION` | Isolation level of the transaction every request runs in: `read committed`, `repeatable read` or `serializable` | `read committed` |
| `PGRST_DB_EXTRA_SEARCH_PATH` | Comma-separated schemas appended to each request's `search_path`. Not exposed as endpoints — this is where a function or type that an exposed schema references is allowed to live | `public` |
| `PGRST_DB_AGGREGATES_ENABLED` | Allow aggregate functions in `select`. Off by default, as in PostgREST: an aggregate over a large table costs far more than the request looks like it asks for | `false` |
| `PGRST_DB_PREPARED_STATEMENTS` | Use prepared statements. Set `false` behind a connection pooler in transaction mode (PgBouncer), where the connection a statement was prepared on is not the one the next query lands on | `true` |
| `PGRST_DB_PRE_REQUEST` | Function called on the request's transaction before its own query, after every setting is applied. Anything it raises aborts the request. Schema-qualify it as `auth.check`. REST only; GraphQL does not call it | (none) |
| `PGRST_DB_CHANNEL` | LISTEN channel for schema cache reloads | `pgrst` |
| `PGRST_DB_CHANNEL_ENABLED` | Reload the schema cache on `NOTIFY <channel>` instead of on a restart, and rebuild the GraphQL schema from it | `false` |

`PGRST_DB_MAX_ROWS` is under [Request Limits](#request-limits).

### Database URL Format

```
postgres://[user[:password]@][host][:port][/database][?options]
```

Examples:
```bash
# Local development
DATABASE_URL="postgres://postgres:postgres@localhost:5432/mydb"

# With SSL
DATABASE_URL="postgres://user:pass@host:5432/db?sslmode=require"

# AWS RDS
DATABASE_URL="postgres://user:pass@mydb.xxx.us-east-1.rds.amazonaws.com:5432/mydb"
```

#### TLS

`sslmode` is honoured. Where the mode asks for verification, the chain is
checked against the host's trust store -- the same roots `curl` uses, which is
why both published images install `ca-certificates`. A database behind a
private or organisation-issued CA works as long as that CA is installed in the
image; point `sslrootcert` at a PEM file to trust one without installing it
system-wide.

| `sslmode` | |
|---|---|
| `disable` | never encrypts |
| `prefer` | encrypts if the server offers it, silently connects in cleartext if not. **The default** |
| `require` | encrypts, but does not verify the certificate |
| `verify-ca` | encrypts and verifies the chain |
| `verify-full` | encrypts, verifies the chain, and checks the hostname |

The default is worth reading twice: `prefer` downgrades without saying so, so a
misconfigured server is indistinguishable from a working one. Set
`verify-full` for anything reachable over a network you do not control --
`require` on its own stops a passive listener but not someone who can answer in
the server's place.

Before 1.0.1 the server was built without TLS support at all: `sslmode=require`
failed with "SQLx was built without TLS support enabled", and the default
`prefer` always connected in cleartext. If you are on 1.0.0 and talking to a
hosted database, you are not encrypted.

### Behind a connection pooler

A pooler in transaction mode, such as PgBouncer with `pool_mode = transaction`,
gives each transaction whichever PostgreSQL connection is free. Queries work that
way, with prepared statements off. `LISTEN` does not: it is accepted, and the
notifications go to a connection nobody is reading. Nothing fails, and nothing
arrives. So give the server a way past the pooler as well:

```bash
PGRST_DB_URI="postgres://authenticator:pass@pgbouncer:6432/mydb"
PGRST_DB_DIRECT_URI="postgres://authenticator:pass@postgres:5432/mydb"
PGRST_DB_PREPARED_STATEMENTS=false
```

PgBouncer also needs `ignore_startup_parameters = extra_float_digits`, a
parameter the server's driver sends when it connects.

What listens uses the direct URI, and everything else the main one:

| What listens | Without it, behind a pooler |
|---|---|
| Schema reloads (`PGRST_DB_CHANNEL_ENABLED`) | never happen |
| [GraphQL subscriptions](./realtime.md) | are answered by the periodic refresh, up to 30 seconds late |
| Event triggers (`postrust-events`) | are found by the poll, up to 5 seconds late |

- **It costs one connection for each of those**, for as long as something
  listens, and at most five for an instance. A schema that grows does not take
  more.
- **It must be the same database.** That is not checked. Its role needs `CONNECT`
  and no privilege on any table.
- **It is tried when the server starts.** One that does not parse, or does not
  connect, stops the start. Errors and logs show it without its password.
- **Unset, or empty, nothing changes**: the main URI is used for everything.
- **On AWS Lambda** nothing listens, so it is checked for its form and never
  connected to, unless a plugin asks for it. **A Cloudflare Worker** ignores it.

### Schema Configuration

Expose multiple schemas:

```bash
# Expose public and api schemas
PGRST_DB_SCHEMAS="public,api"
```

Access different schemas via the `Accept-Profile` header:

```bash
curl http://localhost:3000/users \
  -H "Accept-Profile: api"
```

## Authentication Settings

| Variable | Description | Default |
|----------|-------------|---------|
| `PGRST_JWT_SECRET` | HMAC secret (HS256), or a JWK / JWK Set of verification keys (RS\*, PS\*, ES256/384, EdDSA, HS\*) | (none) |
| `PGRST_JWT_SECRET_IS_BASE64` | Is secret base64 encoded? | `false` |
| `PGRST_JWT_JWKS_URL` | Fetch the verification keys from this JWKS URL (an identity provider's `jwks_uri`) and keep them current. `https`, or `http` to a loopback host. With `PGRST_JWT_SECRET` too, a token either verifies is accepted | (none) |
| `PGRST_JWT_JWKS_REFRESH` | Seconds between fetches of `PGRST_JWT_JWKS_URL` when its response has no `Cache-Control: max-age` (a `max-age` is honoured between 60 s and a day) | `300` |
| `PGRST_JWT_AUD` | The audience a token's `aud` must include, or a JSON array of several (`["a", "b"]`), any of which will do. As in PostgREST, a token whose `aud` is absent, `null` or `[]` is accepted too: this refuses tokens meant for someone else, not tokens meant for nobody in particular | (none) |
| `PGRST_JWT_ISS` | Required issuer: a token's `iss` must equal it, and must be present | (none) |
| `PGRST_JWT_ALLOWED_SKEW` | *New in 5.0.* Seconds `exp`, `nbf` and `iat` may each be off by. Unset: `exp` is exact, the other two may be 30 s ahead | (none) |
| `PGRST_JWT_TYP` | *New in 5.0.* The `typ` headers to accept, separated by commas. Unset, `typ` is not checked | (none) |
| `PGRST_JWT_ROLE_CLAIM_KEY` | Which claim names the database role: its name, or a path such as `.app.roles[0]`. See [Authentication](./authentication.md#the-role-claim) | `role` |
| `PGRST_JWT_ROLE_MAP` | *New in 6.1.* The database role each role in a token stands for, as a JSON object: `{"authenticated": "acme_authenticated"}`. A token naming a role that is not in it is refused. Unset, the name in the token is the database role. See [Authentication](./authentication.md#database-roles-by-another-name) | (none) |
| `HASURA_GRAPHQL_JWT_SECRET` | *New in 5.0.* Hasura's JWT configuration, as JSON, in place of the `PGRST_JWT_*` settings it has counterparts for. One set beside it must agree, or the server does not start. See [Authentication](./authentication.md#hasuras-jwt-secret) | (none) |
| `HASURA_GRAPHQL_JWT_SECRETS` | *New in 5.0.* A JSON list of those, one for each issuer. Used over `HASURA_GRAPHQL_JWT_SECRET` | (none) |
| `PGRST_JWT_CACHE_ENABLED` | Cache validated tokens, so a repeated token is not verified again | `true` |
| `PGRST_JWT_CACHE_MAX_LIFETIME` | How long a cached validation may be reused, in seconds. A token's own `exp` bounds this — the cache never answers with a token past its expiry. `0` turns the cache off | `3600` |

### JWT Secret

```bash
# Plain text secret (min 32 characters for HS256)
PGRST_JWT_SECRET="your-super-secret-key-at-least-32-characters"

# Base64 encoded secret
PGRST_JWT_SECRET_IS_BASE64=true
PGRST_JWT_SECRET="eW91ci1zdXBlci1zZWNyZXQta2V5LWF0LWxlYXN0LTMyLWNoYXJhY3RlcnM="

# A JWK or a JWKS (an identity provider's public keys)
PGRST_JWT_SECRET='{"keys":[{"kid":"k1","kty":"RSA","n":"0vx7agoebGcQ...","e":"AQAB"}]}'
```

A JSON value is parsed once at startup, and a malformed one stops the server
from starting. See [Authentication](authentication.md#asymmetric-keys-jwk-and-jwks)
for how the key and algorithm are chosen.

### JWKS URL

```bash
# Keys fetched from the identity provider, refreshed as it rotates them
PGRST_JWT_JWKS_URL="https://<project>.supabase.co/auth/v1/.well-known/jwks.json"
# How often, when the provider's response does not say (seconds)
PGRST_JWT_JWKS_REFRESH=300
```

A URL that is not `https` (or `http` to `localhost`, `127.0.0.0/8` or `[::1]`)
stops the server from starting. A provider that cannot be reached does not:
the server starts, refuses tokens until the keys load, and reports not ready
on `/_/ready` meanwhile. A `PGRST_JWT_JWKS_REFRESH` that is not a positive
integer is ignored with a warning. See
[Authentication](authentication.md#keys-from-a-jwks-url).

### Custom Role Claim

By default, Postrust looks for the role in the `role` claim. Override this:

```bash
# Use nested claim
PGRST_JWT_ROLE_CLAIM_KEY="user.role"

# JWT payload: {"user": {"role": "admin"}}
```

A key that starts with `.` or `$.` is a path as PostgREST writes one, which can
quote a name that has dots in it and point into a list. One that does not parse
stops the server from starting. See
[Authentication](authentication.md#the-role-claim).

## Hasura Authentication

For the GraphQL surface at `/v1/graphql`. These are what let a client written
against Hasura keep sending the headers it already sends.

| Variable | Description | Default |
|----------|-------------|---------|
| `PGRST_HASURA_ADMIN_SECRET` | Shared secret authenticating an administrator (alias: `HASURA_GRAPHQL_ADMIN_SECRET`) | (none) |
| `PGRST_HASURA_UNAUTHORIZED_ROLE` | Role for a request nothing authenticated (alias: `HASURA_GRAPHQL_UNAUTHORIZED_ROLE`) | (none) |
| `PGRST_HASURA_AUTH_HOOK` | *New in 5.0.* Address asked who each GraphQL caller is, in place of a token; needs the admin secret (alias: `HASURA_GRAPHQL_AUTH_HOOK`) | (none) |
| `PGRST_HASURA_AUTH_HOOK_MODE` | *New in 5.0.* `GET` or `POST` (alias: `HASURA_GRAPHQL_AUTH_HOOK_MODE`) | `GET` |

Both spellings are read, so a deployment migrating from Hasura can keep the
names already in its compose file; the `PGRST_` name wins where both are set.

### What the secret switches on

Set it, and a caller that holds it is an administrator — and an administrator
may ask to be treated as someone else:

```bash
curl localhost:3000/v1/graphql \
  -H 'X-Hasura-Admin-Secret: shh' \
  -H 'X-Hasura-Role: user' \
  -H 'X-Hasura-User-Id: 1' \
  -d '{"query":"{ article { id title } }"}'
```

That request is answered as `user`, and `x-hasura-user-id` becomes a session
variable a row-level policy can read as `current_setting('hasura.user_id')` —
or that a function taking `hasura_session json` (or the argument
[`session_argument`](./graphql-permissions.md#where-a-function-is-exposed) names) receives whole,
alongside `x-hasura-role`. The role is also available on its own as
`current_setting('hasura.role')`.

A Hasura role is not a database role. `Artist` and `anonymous` need not exist
in any catalogue: what the role decides is what `x-hasura-role` reads as, and
(once permissions land) which rules apply. Which database user the transaction
runs as is still `PGRST_DB_ANON_ROLE` or the JWT's role claim.

**`admin` is the exception, however a caller came by it.** As in Hasura, the
role of that name is the administrator: no permission applies to it. That holds
when a verified token names it in `x-hasura-default-role` or
`x-hasura-allowed-roles`, and when `PGRST_HASURA_UNAUTHORIZED_ROLE` is `admin`,
not only when the admin secret was sent. Do not let an identity provider issue
it to anyone who is not one, and do not use it as the name of a role you mean to
restrict: permissions the document gives `admin` are never applied, and the
server warns about them at startup. Being `admin` through a token does not
unlock `backend_only` mutations of another role, which need the secret itself.

A session variable may be given both inside `https://hasura.io/jwt/claims` and
as a top-level claim. The one in the namespace is used.

### Choosing a role with a token

A token that allows more than one identity carries both claims Hasura mints for
it: `x-hasura-default-role`, who the caller is when it asks for nothing, and
`x-hasura-allowed-roles`, the list it may ask for instead.

```json
{
  "https://hasura.io/jwt/claims": {
    "x-hasura-default-role": "user",
    "x-hasura-allowed-roles": ["user", "editor"],
    "x-hasura-user-id": "1"
  }
}
```

The asking is done with a header, and no admin secret is needed for it:

```bash
curl localhost:3000/v1/graphql \
  -H 'Authorization: Bearer <token>' \
  -H 'X-Hasura-Role: editor' \
  -d '{"query":"{ article { id title } }"}'
```

This is the one header read without the secret beside it, and the list is why
it is safe to read: it sits inside the signature, so a caller may choose among
the identities it was issued and cannot add one. Asking for a role the token
does not list is refused:

```json
{"errors":[{"message":"Your requested role is not in allowed roles",
            "extensions":{"path":"$","code":"access-denied"}}]}
```

A token carrying no list allows only the role it already names — an absent list
is not permission to be anyone. Every other `x-hasura-*` header is still
ignored on this path, for the reason below.

### One place this deliberately differs from Hasura

Hasura with no admin secret configured treats every caller as an
administrator — which also means an unsecured deployment lets any caller name
its own role and its own identity. Postrust does not:

```bash
# No PGRST_HASURA_ADMIN_SECRET set. These headers are ignored entirely.
curl localhost:3000/v1/graphql \
  -H 'X-Hasura-Role: user' -H 'X-Hasura-User-Id: 1' ...
```

With no secret configured, `x-hasura-*` headers carry no weight and session
variables come only from a verified token. A policy reading a value the caller
chose is not a policy, and the failure is silent — the query succeeds, against
the wrong rows.

### What a request with no credentials gets

With a secret configured and none offered, the request is refused:

```json
{"errors":[{"message":"\"x-hasura-admin-secret\" required, but not found",
            "extensions":{"path":"$","code":"access-denied"}}]}
```

Set `PGRST_HASURA_UNAUTHORIZED_ROLE` to answer such a request as a named role
instead — with no session variables, since nothing established any. A wrong
secret is always refused rather than falling back to that role: a caller that
tried to be an administrator and failed is not then treated as a stranger.

The variable does nothing without an admin secret, and the server warns at
startup when it is set alone: with no secret there is no gate, and a request
with no token is answered as `PGRST_DB_ANON_ROLE`.

### Webhook authentication

With `PGRST_HASURA_AUTH_HOOK` set, another server says who a GraphQL caller
is, as with Hasura's `HASURA_GRAPHQL_AUTH_HOOK`. It is sent the caller's
headers -- as the headers of a `GET`, or as `{"headers": {...}}` in a `POST`
-- and answers:

- `200` with a JSON object of `X-Hasura-*` strings. `X-Hasura-Role` is
  required; the rest are the session variables.
- `401` to refuse the caller (`access-denied`).
- Anything else, an answer that cannot be read, a redirect, or no answer in
  10 seconds: the request fails with code `unexpected`, and the reason goes to
  the log only.

A request with the admin secret is settled by this server, and the hook is
neither asked nor shown the secret. Every other GraphQL request is the hook's:
a token is not verified on `/v1/graphql` even when `PGRST_JWT_SECRET` is set
(REST still verifies it), and `PGRST_HASURA_UNAUTHORIZED_ROLE` is not used.
The transaction runs as `PGRST_DB_ANON_ROLE`, as it does for the admin secret.
The server does not start with a hook and no admin secret.

Over HTTP the hook is asked at every request, once per operation in a batch;
nothing is cached. Over a WebSocket it is asked once, at `connection_init`,
and a `Cache-Control: max-age` above zero on its answer ends the connection's identity
after that long. An `Expires` header does the same where there is no
`max-age`, at the time it names.

Differences from Hasura: the `POST` body has no `request` member; a reserved name in the answer
(`X-Hasura-Admin-Secret` and the like) is dropped.

### The allowlist

With `PGRST_GRAPHQL_ENABLE_ALLOWLIST=true`, a GraphQL request from any role
but `admin` runs only if its document is one the metadata lists, and is
otherwise answered as Hasura answers it:

```json
{"errors":[{"message":"query is not allowed",
            "extensions":{"path":"$","code":"validation-failed"}}]}
```

The list is the `allowlist` section of the metadata document
(`PGRST_GRAPHQL_METADATA`). An entry is a query, a label, and optionally the
roles it is for; without `roles` it is for every role:

```json
{"tables": {},
 "allowlist": [
   {"name": "my orders", "query": "query Mine($n: Int) { orders(limit: $n) { id } }"},
   {"name": "all orders", "query": "{ orders { id user_id } }", "roles": ["editor"]}]}
```

From Hasura's own metadata (`PGRST_GRAPHQL_HASURA_METADATA`, or a document
`scripts/hasura-names.py` wrote) the list is the queries of every collection in
`query_collections` that `allowlist` names, with the collection's scope as the
roles.

A request matches an entry when the two documents differ only in spacing,
commas, comments, the order of operations and fragments, and `__typename`
selections. Operation and variable names, aliases, arguments written in the
document, default values and directives are all compared; the values of
variables are not, and are the caller's to choose. The whole document is
compared, so one holding several operations matches only an entry holding the
same ones.

- A request with no role is held to the list like any role. Only `admin` is
  exempt.
- With the switch on and no list, nothing but an administrator's requests
  run; the server says so at start-up.
- Introspection queries are queries: a tool that needs one for a role needs it
  listed.
- A listed query that cannot be parsed stops the start.
- Without the switch the list is read and not enforced, as in Hasura.
- REST is not affected.

## Server Settings

| Variable | Description | Default |
|----------|-------------|---------|
| `PGRST_SERVER_HOST` | Server bind address | `127.0.0.1` |
| `PGRST_SERVER_PORT` | Server port | `3000` |
| `PGRST_SERVER_CORS_ORIGINS` | Allowed CORS origins | `*` |
| `PGRST_SERVER_UNIX_SOCKET` | Listen on a Unix domain socket instead of host and port. A stale socket file left by a previous run is removed; anything at the path that is not a socket is refused | (none) |
| `PGRST_ADMIN_SERVER_PORT` | Serve `/live`, `/ready` and `/health` on a second port, so a probe does not need to reach the API. With the `otel` feature (the published images), `/metrics` too; see [Observability](./observability.md) | (none) |

### CORS Configuration

```bash
# Allow specific origins
PGRST_SERVER_CORS_ORIGINS="https://example.com,https://app.example.com"

# Allow all origins (development only)
PGRST_SERVER_CORS_ORIGINS="*"
```

An origin must be given as a scheme and host — `https://example.com`, not
`example.com` — because that is what a browser puts in the `Origin` header and
the comparison is exact. Naming any origin restricts the policy to that list:
a request from anywhere else receives no `Access-Control-Allow-Origin` and the
browser refuses it. The default, and `*`, allow every origin.

## Compatibility Settings

How closely Postrust matches PostgREST is measured against PostgREST itself;
see [PostgREST conformance](postgrest-conformance.md) for what is covered and
where the two differ deliberately.

| Variable | Description | Default |
|----------|-------------|---------|
| `PGRST_COMPAT_MODE` | PostgREST compatibility mode (alias: `POSTRUST_COMPAT_MODE`) | `false` |
| `PGRST_DB_ERRORS_VERBATIM` | Database errors answered in PostgreSQL's own words, without the rest of compatibility mode: `true` for all of them, or a comma-separated list of SQLSTATEs and prefixes ending in `*`, such as `P0001,PT*`. See below | `false` |
| `PGRST_DB_ERROR_STATUS` | The HTTP status of a database error, by SQLSTATE: comma-separated `PATTERN:STATUS`, where PATTERN is a SQLSTATE or a prefix ending in `*` and STATUS is 400 to 599, such as `P0002:404,23*:422` (alias: `POSTRUST_DB_ERROR_STATUS`). See below | (none) |
| `PGRST_RPC_UNWRAP` | `POST /rpc/<fn>` answered as PostgREST does -- a bare object or scalar for a function that returns one row, a top-level array for a set -- instead of `[{"<fn>": ...}]`, without the rest of compatibility mode (alias: `POSTRUST_RPC_UNWRAP`). Compatibility mode implies it | `false` |

Setting `PGRST_COMPAT_MODE=true` makes the API behave like PostgREST. The
main effects:

- **Paths at the root.** The REST API is also served at the root, so
  `POST /rpc/<name>` and `GET /<table>` work beside the `/api`-prefixed paths.
  It is the router's fallback: `/_`, `/admin` and `/api` keep their meaning,
  but `/` itself becomes the REST API's answer rather than this server's
  directory of endpoints. GraphQL stays at `/api/graphql`.
- **PostgREST-shaped RPC responses.** A non-set-returning function returns its
  bare object or scalar (`{...}` / `42`) and a set-returning one a top-level
  array, instead of `[{"<name>": ...}]`. `PGRST_RPC_UNWRAP` gives this alone.
- **Database errors in PostgreSQL's words.** Every database error is
  answered with its own SQLSTATE, message, detail and hint, as
  `PGRST_DB_ERRORS_VERBATIM=true` does.
- **PostgREST's statuses.** `P0002` stays a 500 instead of the default 404.

It changes a few more things -- the OpenAPI paths, preflight handling, a byte
PostgREST puts before a handler's `jsonb` -- and each one is listed, with what
to check when moving a deployment on or off the mode, in
[PostgREST compatibility mode](compat-mode.md).

```bash
# Default mode
curl -X POST http://localhost:3000/api/rpc/get_statistics
# -> [{"get_statistics": {"users": 10}}]

# Compatibility mode (PGRST_COMPAT_MODE=true)
curl -X POST http://localhost:3000/rpc/get_statistics
# -> {"users": 10}
```

### Key ordering: a build-time choice

One difference `PGRST_COMPAT_MODE` cannot switch on is the order of keys within
each object. Postrust returns them alphabetically; PostgREST returns them in the
order of the `select` list, and so does compatibility mode in the reads that
PostgreSQL writes ([What it changes](compat-mode.md#what-it-changes)).

That is decided when the binary is compiled rather than at run time, because it
depends on the map type used to hold a JSON object, so it is a Cargo feature:

```bash
cargo build --release -p postrust-server --features compat-key-order
```

```bash
# Default build
curl 'http://localhost:3000/api/users?select=status,name,id&limit=1'
# -> [{"id":1,"name":"Alice","status":"active"}]

# Built with --features compat-key-order
curl 'http://localhost:3000/api/users?select=status,name,id&limit=1'
# -> [{"status":"active","name":"Alice","id":1}]
```

It is off by default because it is not free. Measured by running both builds as
containers against the same database and alternating between them, a three-column
response cost 1% and an eight-column response 15%: for small objects a few short
string comparisons beat hashing every key, so the sorted map is genuinely the
faster one. Enable it when byte-level compatibility matters more than that.

Running with `PGRST_COMPAT_MODE=true` on a binary built without the feature logs
a warning at startup, so the difference is not left to be discovered by diffing
responses.

See "Differences from PostgREST" in the README for the remaining intentional
differences.

### Database errors in their own words

Outside compatibility mode a database error reaches the client as
`"message": "Database error"`, with a Postrust code, because most of what
PostgreSQL says describes the schema rather than the request: a constraint's
name, a table that is missing. Its `details` and `hint` are passed through
either way. That includes the refusals a function raises on
purpose for the person using the app:

```sql
RAISE EXCEPTION 'the covered area is required' USING ERRCODE = 'P0001';
```

`PGRST_DB_ERRORS_VERBATIM` lists the SQLSTATEs that are answered as
PostgreSQL reported them, the way PostgREST answers every one, and changes
nothing else: paths and RPC response shapes stay as they are.

```bash
PGRST_DB_ERRORS_VERBATIM=P0001,PT*
curl -X POST http://localhost:3000/api/rpc/submit
# -> 400 {"code":"P0001","message":"the covered area is required","details":null,"hint":null}
```

Each entry is a five-character SQLSTATE or a prefix ending in `*`; `*` alone,
or `true`, is every database error. Listing only the codes your functions
raise -- `P0001` is a bare `RAISE EXCEPTION` -- keeps the code and message of
faults such as `42P01` (no such table) or `23505` (naming the unique
constraint) sanitised. Their `details` and `hint` are not: a `23505` still
carries PostgreSQL's `Key (email)=(...) already exists.` A value
that is none of these stops start-up. The status is decided by the SQLSTATE
either way, and a refusal raised with `sqlstate 'PGRST'` is unaffected: it
always answers with the response the function wrote.

### Status of a database error

A database error's status comes from its SQLSTATE, with PostgREST's table.
`PGRST_DB_ERROR_STATUS` changes that table for the SQLSTATEs it lists:

```bash
PGRST_DB_ERROR_STATUS=P0002:404,23*:422
```

A pattern is written as in `PGRST_DB_ERRORS_VERBATIM`, a five-character SQLSTATE
or a prefix ending in `*`, and a status has to be a whole number from 400 to
599; anything else stops start-up. Where several patterns match, the most
specific wins: a whole SQLSTATE over any prefix, a longer prefix over a
shorter one. In a configuration file it is an object,
`"db_error_status": {"P0002": 404}`.

One mapping is on without being asked, outside compatibility mode: `P0002`
(`no_data_found`, which `SELECT ... INTO STRICT` raises when it finds no row)
is a 404, where PostgREST answers 500. A function that looked something up and
found nothing is reporting a missing thing, not a fault of the server's.
`PGRST_COMPAT_MODE=true` keeps PostgREST's 500, and `P0002:500` puts it back
without compatibility mode. An entry in the setting wins over the default in
both modes.

A status the schema asked for is not remapped: `RAISE sqlstate 'PGRST'` and
`PT<nnn>` always answer as the function said. A 401 carries its
`WWW-Authenticate` challenge, so mapping a SQLSTATE to or from 401 adds or
drops it. REST and the routers given to `Builder::nest` answer alike.

## Logging Settings

| Variable | Description | Default |
|----------|-------------|---------|
| `PGRST_LOG_LEVEL` | Log level | `info` |
| `RUST_LOG` | Detailed Rust logging. Wins where both are set | (none) |
| `PGRST_LOG_FORMAT` | `text`, or `json` for one JSON object per line with the fields of every span the line was logged in -- `request_id` and `trace_id` among them | `text` |
| `PGRST_OTEL_DB_STATEMENT` | Record each request's SQL statements on their spans as `db.query.text`: the main one on `db.query`, a count on `db.count`, a separately fetched embed on `db.embed`. Parameterized, so request values are not included, but it does reveal table, column and function names | `false` |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | With the `otel` feature (the published images): export traces and metrics over OTLP/HTTP to this collector, e.g. `http://otel-collector:4318`. The other standard `OTEL_*` variables apply; see [Observability](./observability.md) | (none) |
| `PGRST_DEBUG` | Include the database's own error detail, hint and constraint name in error responses. Off in production: those strings describe the schema | `false` |

### Log Levels

- `crit` - Errors only, as `error` (accepted for PostgREST parity)
- `error` - Only errors
- `warn` - Warnings and errors
- `info` - General information (default). Lines logged while a request is
  served name its `request_id` and `trace_id`
- `debug` - Detailed debugging, including one line per request with its status
  and latency, and the spans of each request's stages

The request id, the trace context and the span fields are described in
[Tracing and logging](deployment.md#tracing-and-logging).

`RUST_LOG` takes a full [tracing filter](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html)
and can name targets and spans individually, so it overrides `PGRST_LOG_LEVEL`
rather than combining with it.

```bash
# Production
PGRST_LOG_LEVEL="warn"

# Development
PGRST_LOG_LEVEL="debug"
RUST_LOG="postrust=debug,sqlx=info"
```

## Request Limits

| Variable | Description | Default |
|----------|-------------|---------|
| `PGRST_MAX_ROWS` | Maximum rows returned by a single request. Caps requests that specify no `limit`, and bounds larger ones. Alias: `PGRST_DB_MAX_ROWS` | unset (unlimited) |
| `PGRST_MAX_BODY_SIZE` | Maximum request body (bytes) | `10485760` |

## Outbound Requests

| Variable | Description | Default |
|----------|-------------|---------|
| `PGRST_OUTBOUND_DENY_PRIVATE` | *New in 5.0.* Refuse to send an HTTP request to an address that is not public | `false` |

The server sends requests to URLs from its configuration and its metadata. Where
you wrote those, an internal service is a normal thing to name, and the default
lets you. **Where somebody else writes them, set this to `true`.** A tenant of a
hosted server could otherwise have it ask a neighbour, a database's HTTP port, or
the cloud's metadata service at `169.254.169.254`, whose answer may hold the
machine's credentials.

With it on, these are refused:

- loopback, private (RFC 1918), link-local, carrier-grade NAT (`100.64.0.0/10`),
  unspecified, multicast, broadcast, documentation, benchmarking and reserved
  IPv4 addresses, and `168.63.129.16`, which is Azure's own;
- every IPv6 address outside `2000::/3`, which includes loopback, unique local
  and link-local ones, and documentation addresses inside it;
- an IPv6 address that carries one of those IPv4 addresses: IPv4-mapped, NAT64
  (`64:ff9b::/96`) or 6to4. Teredo addresses are refused whatever they carry.

A name is checked as it is connected to, so one that resolves to something else
the second time gains nothing. One that resolves to a public address and a
private one is connected to at the public one alone. An address in a URL is
checked however it is spelled: `http://2130706433/` is `127.0.0.1`.

| It covers | An address that is refused, written in the URL | A name that resolves to one |
|---|---|---|
| [Webhook authentication](#webhook-authentication) | the server does not start | the request is answered as when the hook fails |
| `PGRST_JWT_JWKS_URL`, and Hasura's `jwk_url` | the server does not start | the keys are not fetched |
| `validate_input` | the document is refused | the write is refused |
| Event and cron triggers | the server does not start | the attempt fails, and is retried |
| One-off scheduled events | the attempt fails | the attempt fails |
| Actions | the server does not start | the action fails |
| Remote schemas | the server does not start, or starts without the remote if it is optional | the same |
| The storage plugin's `S3_ENDPOINT` | the server does not start | the request fails |

A URL that a request transform makes is checked when it is used. A client is told
that the request failed. The log, and the record of an event's attempts, say that
the address is not public, and not which address it was.

**A proxy is not used while it is on.** `HTTP_PROXY`, `HTTPS_PROXY` and
`ALL_PROXY` are ignored for these requests, with a warning, because a proxy
connects to whatever it is asked to and looks the name up itself. If the only way
out of your network is a proxy, leave this off and have the proxy refuse.

It does not cover:

- **The database.** `PGRST_DB_URI` and `PGRST_DB_DIRECT_URI` may name any address.
  If your users bring their own, check the address yourself.
- **The OpenTelemetry exporter.** Only the environment says where it sends, and
  a collector is usually on the private network.
- **A Cloudflare Worker.** It fetches a JWKS and nothing else, through
  Cloudflare's own `fetch`, where the address cannot be checked.
- **Your other machines on public addresses**, or a NAT64 prefix of your own. A
  firewall says that: this setting goes with one, and does not replace it.

## OpenAPI

| Variable | Description | Default |
|----------|-------------|---------|
| `PGRST_OPENAPI_ROOT` | *New in 5.0.* Serve PostgREST's document at the root of the REST API. Off, the root describes the server and says nothing of the schema | `false` |
| `PGRST_OPENAPI_MODE` | `disabled`, `follow-privileges` or `ignore-privileges` | `follow-privileges` |
| `PGRST_OPENAPI_SERVER_PROXY_URI` | Address to advertise, for when the server sits behind a reverse proxy and its own address is not the one clients use | (none) |
| `PGRST_OPENAPI_SECURITY_ACTIVE` | *New in 5.0.* Say in the document at the root that the API takes a JWT, so that generated clients and Swagger UI ask for one | `false` |

There are two documents, and these settings apply to both, except for
`PGRST_OPENAPI_ROOT` and `PGRST_OPENAPI_SECURITY_ACTIVE`, which are about the
first.

**At the root of the REST API**: the document PostgREST serves there, Swagger
2.0, describing every exposed relation and function. Tools written against
PostgREST read this one. It names tables, columns, defaults and comments to
anyone who asks, the anonymous role included, and of a table the role holds any
privilege on it lists each column that some role of the API may use. So it is
served only with
`PGRST_OPENAPI_ROOT=true`, in either mode; PostgREST serves it unless told not to.

Switched on, it is the answer to `GET /` in
[compatibility mode](compat-mode.md), where every such request then queries the
catalogue: point health checks at `/_/health`, or at `/live` and `/ready` on
`PGRST_ADMIN_SERVER_PORT` as with PostgREST. In default mode, ask for it by its
media type:

```bash
curl http://localhost:3000/api -H "Accept: application/openapi+json"
```

`follow-privileges` lists what the role of the request may use, so two callers
may get two documents; `ignore-privileges` lists what the API serves to any role
it can switch to, whoever asks; `disabled` answers a `GET` with 404 and
`PGRST126`. Comments on the schema, relations, columns and functions become its
titles, summaries and descriptions, as in
[PostgREST](https://postgrest.org/en/stable/references/api/openapi.html).

`PGRST_OPENAPI_SERVER_PROXY_URI` is the address of the server, and has to be an
absolute URL here. In default mode `/api` is added to its path.

It is made from the catalogue on every request, which takes time and memory in
proportion to the schema: several hundred megabytes for one of 5,000 tables. A
relation, column or function appears once the schema cache has it, so reload the
cache after a migration.

**At `/admin/openapi.json`**, with the `admin-ui` feature: OpenAPI 3.0, for the
server as a whole. `disabled` answers that path with 404 too. The other two both
list a path per exposed table: `follow-privileges` gives each table only the
operations it permits, which is what `information_schema.table_privileges` said
when the schema cache was loaded; `ignore-privileges` lists all of them
regardless. Those privileges are the connecting role's, read once at load, and
not the role's in a JWT.

PostgREST also has a `security-definer` mode, where the specification comes from
a user-supplied `SECURITY DEFINER` function. There is no configuration here for
naming that function, so the value is rejected rather than accepted and quietly
treated as one of the others.

## Role Settings

| Variable | Description | Default |
|----------|-------------|---------|
| `PGRST_ROLE_SETTINGS` | JSON object mapping a role to settings applied to its requests | `{}` |

```bash
PGRST_ROLE_SETTINGS='{"web_user":{"isolation_level":"serializable","statement_timeout":5000}}'
```

`isolation_level` takes the same spellings as `PGRST_DB_TX_ISOLATION` and
overrides it for that role. `statement_timeout` is in milliseconds and is
applied as a `SET LOCAL` on the request's transaction. Both apply to GraphQL
operations as they do to REST requests: a GraphQL transaction is set up the
same way, from the token's database role.

`settings` holds any other setting, by the name and in the spelling `SET` takes
it, as strings:

```bash
PGRST_ROLE_SETTINGS='{"anon":{"settings":{"idle_in_transaction_session_timeout":"5s","work_mem":"8MB"}}}'
```

They are set before the role is, so it is the login role that needs the right to
set them. One PostgreSQL refuses fails the role's every request with its error,
which the log has at `debug` for REST. A `statement_timeout` here wins over the
one above.
What `ALTER ROLE ... SET` gives a role is applied when it logs in, and a request
does not: it only takes the role on. List here what should hold for requests.
`default_transaction_*` have no effect, as they come too late for a transaction
that has begun, and `search_path` has one over GraphQL alone: every REST request
sets its own.

JSON rather than one variable per role, because a PostgreSQL role name may hold
characters an environment variable name cannot. A value that does not parse is
rejected whole, with a warning, rather than half-applied.

## App Settings

| Variable | Description |
|----------|-------------|
| `PGRST_APP_SETTINGS_<NAME>` | Exposed to every request as `app.settings.<name>` |

```bash
PGRST_APP_SETTINGS_JWT_LIFETIME=3600
```

Read back in a function or a row-level policy:

```sql
current_setting('app.settings.jwt_lifetime', true)
```

The name is lower-cased, which is the form PostgREST uses and the one a policy
expects.

## GraphQL Subscriptions

| Variable | Description | Default |
|----------|-------------|---------|
| `PGRST_SUBSCRIPTION_REFRESH` | How often a live query re-reads itself with nothing having notified it, in seconds. `0` turns the refresh off and leaves only the notifications. | `30` |

A subscription is a live query: it is woken by the trigger on the table it
reads, which is instant and costs nothing while nothing is written. The refresh
is a floor under what a trigger cannot see — a view has none, an embedded row
may live in a table that carries none, and a predicate written against the
clock changes with no write at all. Every tick costs one query per subscriber,
so raise it, or set it to `0`, where every subscribable table has a trigger and
nothing depends on time. See [Realtime](./realtime.md).

## GraphQL Names

| Variable | Description | Default |
|----------|-------------|---------|
| `PGRST_GRAPHQL_METADATA` | Names for tables, columns, root fields, relationships and computed fields that the schema cannot supply; which root a function is exposed on; what each role may do with each table; and Apollo Federation table metadata. A JSON document, or a path to a file holding one. Also read as `PGRST_GRAPHQL_NAMES`, which is what it was called when names were all it carried. | unset (every name derived, no permission layer) |
| `PGRST_GRAPHQL_HASURA_METADATA` | *New in 5.0.* Hasura's own metadata, translated at start-up into the document above: a path to an export or to a metadata directory, or `database` for `hdb_catalog.hdb_metadata`. Needs a build with the `hasura-metadata` feature, and cannot be set beside `PGRST_GRAPHQL_METADATA`. See [Reading Hasura metadata directly](./migrate-from-hasura.md#reading-hasura-metadata-directly). | unset |
| `PGRST_GRAPHQL_TRACKED_ONLY` | *New in 5.0.* Serve an administrator only the tables the GraphQL metadata names, and every role only the [functions](./graphql-permissions.md#which-functions-are-served) it names, as Hasura serves only what it tracks. Recommended for a project moved from Hasura. Needs a metadata document. | `false` |
| `PGRST_GRAPHQL_ENABLE_ALLOWLIST` | *New in 5.0.* Run only the operations the metadata's `allowlist` names, for every role but `admin` (alias: `HASURA_GRAPHQL_ENABLE_ALLOWLIST`). See [The allowlist](#the-allowlist). | `false` |
| `PGRST_GRAPHQL_HASURA_METADATA_STRICT` | *New in 5.0.* Refuse to start, or to accept a reload, when the Hasura metadata asks for something this server does not enforce. | `false` |
| `PGRST_GRAPHQL_FEDERATION` | Expose this GraphQL API as an Apollo Federation subgraph, adding `_service`, `_entities` and Federation SDL. | `false` |
| `PGRST_GRAPHQL_TYPE_PREFIX` | Prefix generated table types and root fields, useful when several Postrust subgraphs are composed together. Shared Federation entities keep their unprefixed object type. | unset |

Almost everything in the generated GraphQL API is derived: a table's name gives
its root fields, a foreign key gives a relationship, a function gives a
computed field. Hasura derives none of it — every one of those names is written
into metadata by a person, and reflection cannot recover a name nobody wrote
down. This is where those names go when a schema is migrated from one.

```json
{
  "public.author": {
    "name": "Authors",
    "roots": { "select_by_pk": "Author", "select_aggregate": "AuthorAgg" },
    "columns": { "id": "AuthorId" },
    "column_types": { "id": "ID" },
    "relationships": {
      "article_author_id_fkey": "posts",
      "fetch_articles_plain": "get_articles"
    },
    "computed_fields": { "author_upper_name": "upper_name" }
  }
}
```

- **`name`** replaces the base name every root field and type is built from, so
  `Authors`, `Authors_by_pk`, `insert_Authors`, `Authors_bool_exp` and the rest
  all follow from this one entry.
- **`roots`** names a single root field, for the cases a base name cannot
  reach: Hasura names each root independently, and `select_by_pk: Author`
  beside `select: Authors` is not a pair one word derives. The keys are
  Hasura's own — `select`, `select_by_pk`, `select_aggregate`, `insert`,
  `insert_one`, `update`, `update_by_pk`, `delete`, `delete_by_pk`. Only the
  field is renamed; the types keep the base name, which is what a generated
  client reads them as.
- **`columns`** exposes a column under another name, keyed by the column. This
  is the one entry that reaches everywhere: the field is renamed in the rows
  that come back, in `where`, in `order_by`, in `distinct_on`, in the key
  arguments, in `_set` and `objects`, in `on_conflict.update_columns` and
  inside every embed and aggregate. The database keeps its own name throughout.
- **`column_types`** exposes a column using a GraphQL scalar that cannot be
  inferred from PostgreSQL. Currently `ID` is supported. The database column
  retains its PostgreSQL type for reading, binding and casting; the override
  applies to GraphQL fields, comparisons, write inputs and key arguments.
- **`relationships`** is keyed by *constraint* name, by *junction-table* name
  for a many-to-many relationship, or by *function* name for a computed
  relationship. These source names distinguish relationships even where two
  of them point at the same table. The name being replaced would not: that is
  what this is for.
- **`computed_fields`** is keyed by the function behind the field.
- **`comments`** carries the descriptions Hasura keeps in metadata rather than
  in the database, under `table`, `columns`, `roots` and `computed_fields`. A
  description given here replaces the database's own comment; an **empty
  string** removes it, which is how `set_table_customization` says a field has
  no description at all. Nothing said leaves the comment — or the generated
  default — alone.

```json
{
  "public.author": {
    "comments": {
      "table": "Everyone who has written something",
      "columns": { "name": "As it should be printed" },
      "roots": { "select": "Every author" },
      "computed_fields": { "author_upper_name": "Shouted" }
    }
  }
}
```

Keys are `schema.table`, so a table in the default schema is still
`public.author`. A table absent from the document is exposed exactly as before.

### Apollo Federation

`PGRST_GRAPHQL_FEDERATION=true` makes the API an Apollo Federation v2 subgraph,
and `PGRST_GRAPHQL_TYPE_PREFIX` keeps several of them from colliding. See
[Apollo Federation](./graphql.md#apollo-federation).

### What each role may do

The `permissions` of a table in this document decide which columns and rows each
role gets over GraphQL. See [GraphQL permissions](./graphql-permissions.md).

### Where a function is exposed

The `functions` section says which root a function is served on, who may call it
and which argument receives the session. See
[Where a function is exposed](./graphql-permissions.md#where-a-function-is-exposed).

### Converting from Hasura

`scripts/hasura-names.py` writes this document from Hasura's own metadata, and a
build with the `hasura-metadata` feature can read that metadata directly. See
[From Hasura](./migrate-from-hasura.md).

## Example Configurations

### Development

```bash
DATABASE_URL="postgres://postgres:postgres@localhost:5432/dev"
PGRST_DB_ANON_ROLE="anon"
PGRST_LOG_LEVEL="debug"
PGRST_SERVER_HOST="0.0.0.0"
```

### Production

```bash
DATABASE_URL="postgres://user:pass@prod-db:5432/app?sslmode=verify-full"
PGRST_DB_SCHEMAS="api"
PGRST_DB_ANON_ROLE="web_anon"
PGRST_DB_POOL_SIZE="20"
PGRST_JWT_SECRET="${JWT_SECRET}"
PGRST_LOG_LEVEL="warn"
PGRST_SERVER_HOST="0.0.0.0"
PGRST_SERVER_PORT="8080"
PGRST_MAX_ROWS="500"
```

### AWS Lambda

```bash
DATABASE_URL="${DATABASE_URL}"
PGRST_DB_ANON_ROLE="web_anon"
PGRST_JWT_SECRET="${JWT_SECRET}"
PGRST_LOG_LEVEL="info"
# Two per sandbox when unset; a sandbox answers one invocation at a time
# PGRST_DB_POOL_SIZE="2"
```

## There is no configuration file, and no `.env`

Every setting above is read from the process environment, by
`AppConfig::from_env`. Nothing reads a `.env` file — the server has no dotenv
dependency — so a `.env` sitting next to the binary is not picked up. Use the
shell, the unit file, or the container runtime:

```bash
# systemd
Environment=PGRST_DB_ANON_ROLE=web_anon

# docker compose
environment:
  PGRST_DB_ANON_ROLE: web_anon

# a shell, for development, if you want a file
set -a && . ./my.env && set +a && ./postrust
```

## What happens to a value it cannot use

There is no separate validation pass, and no "configuration validated" line.
Two things happen instead.

**A value that cannot be parsed is ignored, with a warning naming it**, and the
default stands:

```
WARN postrust_core::config: Ignoring PGRST_DB_POOL_SIZE="lots": expected a positive integer
```

A rejected value and an unset one are different mistakes, and the operator can
only fix the one they are told about. This is why the log subscriber is
installed before the configuration is read.

Boolean settings are stricter because treating a typo as `false` can silently
reverse a default or disable a requested feature. They accept `true`, `1`,
`yes`, and `on`, or `false`, `0`, `no`, and `off`, without regard to case. Any
other value logs a warning and fails startup.

**Anything that has to be right to start at all fails the start**, and says so
on the way out: a database URI that will not parse, the direct one included, a
database that cannot be reached, a port already bound, a socket path occupied by something that is not a
socket.
