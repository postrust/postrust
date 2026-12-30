# REST API

The REST API speaks PostgREST's dialect. Every table, view and function in an
exposed schema has an address, and what a request may do there is what its
database role may do.

- New here? Start with the [Quickstart](./getting-started.md).
- Looking for GraphQL? It has [its own page](./graphql.md).
- Got an error code? See [Errors and troubleshooting](./troubleshooting.md).

> **Note on paths.** By default the REST API is served under `/api` (e.g.
> `GET /api/users`, `POST /api/rpc/my_func`) and GraphQL under `/v1/graphql`.
> The REST endpoints below are shown as root-level paths — these work as-is
> when [compatibility mode](compat-mode.md)
> (`PGRST_COMPAT_MODE=true`) is enabled; otherwise prefix them with `/api`.
> GraphQL is served at `/v1/graphql` either way.

## Endpoints

### Tables and Views (REST)

| Method | Endpoint | Description |
|--------|----------|-------------|
| `GET` | `/{table}` | Read rows |
| `POST` | `/{table}` | Create row(s) |
| `PATCH` | `/{table}` | Update rows |
| `PUT` | `/{table}` | Upsert row |
| `DELETE` | `/{table}` | Delete rows |
| `HEAD` | `/{table}` | Get headers only |
| `OPTIONS` | `/{table}` | The methods this table allows, in `Allow` |

### RPC Functions

| Method | Endpoint | Description |
|--------|----------|-------------|
| `GET` | `/rpc/{function}` | Call read-only function |
| `POST` | `/rpc/{function}` | Call any function |
| `HEAD` | `/rpc/{function}` | Get function headers |
| `OPTIONS` | `/rpc/{function}` | The methods this function allows, in `Allow` |

Arguments are matched by name. `POST` takes them as a JSON object, and `GET`,
for a `STABLE` or `IMMUTABLE` function, as query parameters:

```sql
CREATE FUNCTION add(a int, b int) RETURNS int
LANGUAGE sql IMMUTABLE AS 'SELECT a + b';

CREATE FUNCTION cheaper_than(max_price numeric) RETURNS SETOF products
LANGUAGE sql STABLE AS 'SELECT * FROM products WHERE price <= max_price';
```

```bash
curl "http://localhost:3000/api/rpc/add?a=1&b=2"
# [{"add":3}]

curl http://localhost:3000/api/rpc/add \
  -H "Content-Type: application/json" -d '{"a": 1, "b": 2}'
# [{"add":3}]

# A function returning rows can be filtered, ordered and paged like a table
curl "http://localhost:3000/api/rpc/cheaper_than?max_price=25&select=name"
# [{"name":"Gizmo"}]
```

A function can limit its own call. `statement_timeout`,
`plan_filter.statement_cost_limit` and `default_transaction_isolation`, given to
it with `SET`, are set before it is called over REST and win over the role's:

```sql
CREATE FUNCTION report() RETURNS SETOF totals
  LANGUAGE sql STABLE SET statement_timeout = '5s'
  AS $$ SELECT * FROM totals $$;
```

One that returns plain values, `SETOF int` say, has rows of one column with the
name of the function: `/api/rpc/numbers?numbers=gt.3&order=numbers.desc&limit=2`.

> [!WARNING]
> PostgreSQL lets every role execute a new function. One created in an exposed
> schema can be called by anonymous callers until you `REVOKE` it. See
> [Functions](./securing-your-api.md#functions).

By default, RPC results are array-wrapped and keyed by function name
(`[{"my_func": ...}]`). In [compatibility mode](compat-mode.md)
they match PostgREST: a bare object/scalar for non-set-returning functions and a
top-level array for set-returning ones.

### OPTIONS and Allow

`OPTIONS` reports what a resource actually answers, in the `Allow` header. It
is derived from the schema rather than fixed, so it is worth reading before
assuming a `405`.

For a table or view:

- `OPTIONS, GET, HEAD` always.
- `POST` where the relation is insertable, `PATCH` where it is updatable,
  `DELETE` where it is deletable.
- `PUT` only where the relation is both insertable and updatable **and** has a
  primary key. `PUT` replaces one row named by its key, so a keyless view that
  is otherwise fully writable offers `POST`, `PATCH` and `DELETE` and not
  `PUT`.

A view's writability is what PostgreSQL can actually do with it — whether it
is simple enough to write through automatically, or carries an `INSTEAD OF`
trigger that says how. Being granted `INSERT` on a view does not make it
insertable, and Postrust no longer reports it as such.

For a function:

- `OPTIONS, POST` for a `VOLATILE` function, which may change data.
- `OPTIONS, GET, HEAD, POST` for a `STABLE` or `IMMUTABLE` one. An overloaded
  name is readable when any of its overloads is.

```bash
curl -i -X OPTIONS http://localhost:3000/api/users
# Allow: OPTIONS,GET,HEAD,POST,PUT,PATCH,DELETE
```

This works under `/api` and, in compatibility mode, at the root as well. A
CORS preflight to either keeps its `Access-Control-*` headers; naming a table
that does not exist is a `404`, the same answer as asking for the table.

### GraphQL

| Method | Endpoint | Description |
|--------|----------|-------------|
| `POST` | `/v1/graphql` | Execute a query or mutation |
| `GET` | `/v1/graphql` | GraphQL Playground |
| `GET` | `/v1/graphql/ws` | Subscriptions over WebSocket |
| `POST` | `/api/graphql` | The same surface, under the REST prefix |

GraphQL is served at both addresses whether or not compatibility mode is on.
`/v1/graphql` is the one a Hasura client can be told about. See
[GraphQL API](./graphql.md) for the schema it serves.

### Schema

| Method | Endpoint | Description |
|--------|----------|-------------|
| `GET` | `/api` | A few words about the server; with `PGRST_OPENAPI_ROOT=true`, and `Accept: application/openapi+json` or [compatibility mode](compat-mode.md), the [OpenAPI document](configuration.md#openapi) PostgREST serves at its root |

### Admin UI (in the published images)

| Method | Endpoint | Description |
|--------|----------|-------------|
| `GET` | `/admin` | Admin dashboard |
| `GET` | `/admin/openapi.json` | OpenAPI 3.0 specification |
| `GET` | `/admin/swagger` | Swagger UI |
| `GET` | `/admin/scalar` | Scalar API documentation |
| `GET` | `/admin/graphql` | GraphQL Playground |

## Query Parameters

### select

Choose which columns to return:

```bash
# Specific columns
GET /users?select=id,name,email

# All columns (default)
GET /users?select=*

# Rename columns
GET /users?select=user_id:id,user_name:name

# Cast types
GET /users?select=id::text,created_at::date

# JSON columns
GET /users?select=id,metadata->preferences
```

### Filtering

Filter rows using column operators:

```bash
# Basic equality
GET /users?status=eq.active

# Comparison
GET /products?price=gt.100
GET /products?price=gte.100
GET /products?price=lt.50
GET /products?price=lte.50

# Not equal
GET /users?role=neq.admin

# Pattern matching
GET /users?name=like.John*
GET /users?email=ilike.*@gmail.com

# In list
GET /users?id=in.(1,2,3)

# Is null / not null
GET /users?deleted_at=is.null
GET /users?email=not.is.null

# Range
GET /products?price=gte.10&price=lte.50
```

### Filter Operators

| Operator | Description | Example |
|----------|-------------|---------|
| `eq` | Equal | `?id=eq.5` |
| `neq` | Not equal | `?status=neq.deleted` |
| `gt` | Greater than | `?age=gt.18` |
| `gte` | Greater than or equal | `?price=gte.100` |
| `lt` | Less than | `?stock=lt.10` |
| `lte` | Less than or equal | `?rating=lte.3` |
| `like` | LIKE pattern (case-sensitive) | `?name=like.J*` |
| `ilike` | ILIKE pattern (case-insensitive) | `?email=ilike.*@GMAIL.COM` |
| `in` | In list | `?id=in.(1,2,3)` |
| `is` | Is null/true/false | `?active=is.true` |
| `not` | Negate operator | `?status=not.eq.deleted` |
| `cs` | Contains (arrays/JSON) | `?tags=cs.{rust,api}` |
| `cd` | Contained by | `?tags=cd.{rust,api,web}` |
| `ov` | Overlaps | `?tags=ov.{rust,go}` |
| `sl` | Strictly left of (ranges) | `?range=sl.[5,10]` |
| `sr` | Strictly right of | `?range=sr.[0,5]` |
| `nxr` | Not extends right | `?range=nxr.[5,10]` |
| `nxl` | Not extends left | `?range=nxl.[0,5]` |
| `adj` | Adjacent to | `?range=adj.[5,10]` |

### Combining filters

Filters given side by side must all hold. `or=()` and `and=()` say otherwise, and
nest. Inside them a filter is written `column.operator.value`:

```bash
# Cheap, or called Widget
GET /products?or=(price.lt.20,name.eq.Widget)

# In stock, and either cheap or called Widget
GET /products?in_stock=is.true&or=(price.lt.20,name.eq.Widget)

# Nested
GET /products?or=(price.lt.10,and(price.gt.40,in_stock.is.true))

# Negated
GET /products?name=not.like.G*
GET /products?not.or=(price.lt.10,price.gt.40)
```

With `curl`, quote the address, and pass `-g` so that `()` and `{}` are left as
they are.

### Full-Text Search

| Operator | Description | Example |
|----------|-------------|---------|
| `fts` | Full-text search | `?title=fts.postgres` |
| `plfts` | Plain text search | `?content=plfts.database` |
| `phfts` | Phrase search | `?content=phfts.rest%20api` |
| `wfts` | Websearch syntax | `?content=wfts.rust%20OR%20go` |

With language:

```bash
# Specify language
GET /articles?content=fts(english).database
GET /articles?content=plfts(german).datenbank
```

### order

Sort results:

```bash
# Ascending (default)
GET /users?order=name

# Descending
GET /users?order=created_at.desc

# Nulls first/last
GET /users?order=email.asc.nullsfirst
GET /users?order=deleted_at.desc.nullslast

# Multiple columns
GET /users?order=role.asc,name.desc
```

### limit and offset

Paginate results:

```bash
# First 10 rows
GET /users?limit=10

# Skip first 20, get next 10
GET /users?limit=10&offset=20
```

### Range Header

Alternative pagination using the HTTP `Range` header. Rows are counted from
zero and both bounds are inclusive, so `0-9` is the first ten.

```bash
# Rows 0-9 (first 10)
GET /users
Range: 0-9

# Rows 100-149
GET /users
Range: 100-149

# Row 100 to the end
GET /users
Range: 100-

# The unit may be named, for a client that follows RFC 9110
GET /users
Range: items=100-149
```

A range whose end precedes its start names no rows, and is refused rather
than widened into all of them:

```
HTTP/1.1 416 Range Not Satisfiable
{"code":"PGRST103","message":"Requested range not satisfiable", ...}
```

The response reports the window it actually returned, and `206` rather than
`200` when that window is a part of the whole:

```
HTTP/1.1 206 Partial Content
Content-Range: 100-149/1000
```

`?limit=` and `?offset=` take precedence over the header where both are
given, which is also PostgREST's rule. Note that `?offset=0` is an offset:
it starts at the first row and overrides a `Range` that would have started
later.

## Aggregates

`count()`, `sum()`, `avg()`, `min()` and `max()` go in `select`, and rows are
grouped by whatever else is selected:

```bash
GET /products?select=count()
# [{"count":3}]

GET /products?select=in_stock,total:price.sum(),count()
# [{"in_stock":true,"total":99.97,"count":3}]
```

They are off by default, as in PostgREST: a small request can make the database
read a whole table. Set
[`PGRST_DB_AGGREGATES_ENABLED=true`](configuration.md#database-settings) to allow
them. Until then the answer is a `400` with `PGRST123`. For the number of rows
alone, `Prefer: count=exact` needs no setting.

## Resource Embedding

Include related resources via foreign keys:

```bash
# Embed customer in orders
GET /orders?select=*,customer(*)

# Embed specific columns
GET /orders?select=id,total,customer(name,email)

# Nested embedding
GET /orders?select=*,items(product(name,price))

# Multiple embeds
GET /posts?select=*,author(*),comments(*)
```

### Embedding Hints

When there are multiple relationships between tables:

```bash
# Use specific foreign key
GET /orders?select=*,users!orders_customer_id_fkey(*)

# Inner join (filter out nulls)
GET /orders?select=*,customer!inner(*)
```

### Filtering on Embedded Resources

```bash
# Filter by embedded resource
GET /orders?select=*,customer!inner(*)&customer.country=eq.US

# Combined with other filters
GET /orders?select=*,customer!inner(*)&status=eq.completed&customer.tier=eq.premium
```

## Request Body

### Creating Records

```bash
# Single record
POST /users
Content-Type: application/json

{"name": "John", "email": "john@example.com"}

# Multiple records
POST /users
Content-Type: application/json

[
  {"name": "John", "email": "john@example.com"},
  {"name": "Jane", "email": "jane@example.com"}
]
```

### Updating Records

```bash
# Update matching rows
PATCH /users?status=eq.pending
Content-Type: application/json

{"status": "active"}
```

### Upsert

```bash
# Insert or update (requires unique constraint)
POST /users
Content-Type: application/json
Prefer: resolution=merge-duplicates

{"id": 1, "name": "Updated Name"}
```

## Request Headers

### Prefer

Control response behavior:

| Prefer Value | Description |
|--------------|-------------|
| `return=minimal` | Don't return body (default for mutations) |
| `return=headers-only` | Return headers only |
| `return=representation` | Return created/updated records |
| `count=exact` | Include exact count in headers |
| `count=planned` | Use EXPLAIN for estimated count |
| `count=estimated` | Use table statistics for count |
| `resolution=merge-duplicates` | Upsert mode |
| `resolution=ignore-duplicates` | Skip duplicates |
| `missing=default` | Use column defaults for missing values |
| `max-affected=N` | With `handling=strict`, refuse a write that would touch more than N rows |
| `handling=strict` | Refuse a request naming a preference the server does not know |
| `timezone=...` | Run the request in this time zone |

Example:

```bash
POST /users
Content-Type: application/json
Prefer: return=representation, count=exact

{"name": "John", "email": "john@example.com"}
```

> [!CAUTION]
> `Prefer: tx=rollback` is **not** implemented: the write is committed. Do not use
> it to try out a change. Test against a copy of the database.

### Accept-Profile and Content-Profile

Where `PGRST_DB_SCHEMAS` names several schemas, the first is the default and
these headers choose another: `Accept-Profile` for a read, `Content-Profile` for
a write or a function call.

```bash
GET /users
Accept-Profile: api

POST /users
Content-Profile: api
Content-Type: application/json
```

A schema that is not exposed is a `406` with `PGRST106`, and the hint lists the
ones that are.

### Accept

Content negotiation:

```bash
# JSON (default)
Accept: application/json

# CSV
Accept: text/csv

# GeoJSON
Accept: application/geo+json

# One object instead of an array; 406 if there is not exactly one row
Accept: application/vnd.pgrst.object+json

# OpenAPI (the API's root only, with PGRST_OPENAPI_ROOT=true)
Accept: application/openapi+json
```

A CSV cell holds what PostgreSQL writes for the value: `t` for true, `{x,y}` for
an array, `2026-01-02 03:04:05+00` for a `timestamptz`. An embedded resource is
its JSON.

The response can be sent back as a `text/csv` body, embeds left out. A `json` or
`jsonb` column is the exception: a CSV body holds text, so `{"k": 1}` is stored
as a JSON string, as in PostgREST. In
[compatibility mode](compat-mode.md) the last line has no end, as in PostgREST: a
last row of one null is lost on the way back. An empty result is refused in
either mode.

## Response Headers

| Header | When | Description |
|--------|------|-------------|
| `Content-Range` | Reads, and writes reporting a count | The window returned and the total: `0-24/100`, or `*/100` where no rows were returned |
| `Range-Unit` | With `Content-Range` | Always `items` |
| `Location` | `POST` with `Prefer: return=headers-only` | The primary key of the created row, as a query string: `/users?id=eq.42` |
| `Preference-Applied` | When a `Prefer` was honoured | The preferences actually applied — see the note below |
| `Allow` | `OPTIONS` | The methods this resource answers; see [OPTIONS and Allow](#options-and-allow) |
| `WWW-Authenticate` | `401` | `Bearer`, and for a token that was read and refused, `error="invalid_token"` with an `error_description` naming what was wrong with it |

**`Location` is sent only for `Prefer: return=headers-only`.** This matches
PostgREST: a caller asking for the row back reads the key out of the body, and
one asking for neither asked for a minimal response and gets one. Earlier
versions of Postrust sent it on every insert.

**`Preference-Applied` never reports `tx=`.** `Prefer: tx=rollback` is not
implemented. Reporting it as applied while committing the write was worse than
not offering it, so it is no longer named in the response.

## HTTP Status Codes

| Code | Description |
|------|-------------|
| `200` | Success (GET, PATCH, DELETE) |
| `201` | Created (POST) |
| `204` | No Content (PATCH or DELETE that was not asked to return rows) |
| `206` | Partial Content (paginated) |
| `300` | Several functions or relationships match; name one |
| `400` | Bad Request |
| `401` | Unauthorized |
| `403` | Forbidden |
| `404` | Not Found |
| `405` | Method Not Allowed |
| `406` | Not Acceptable |
| `409` | Conflict (constraint violation) |
| `416` | Range Not Satisfiable |
| `500` | Internal Server Error |

## Error Response Format

```json
{
  "code": "PGRST200",
  "message": "Could not find a relationship between 'orders' and 'customers' in the schema cache",
  "details": "Searched for a foreign key relationship between 'orders' and 'customers' in the schema 'public', but no matches were found.",
  "hint": null
}
```

Outside [compatibility mode](compat-mode.md) an error from the database itself
has a Postrust code and a general message, because PostgreSQL's own words
describe the schema. [`PGRST_DB_ERRORS_VERBATIM`](configuration.md#database-errors-in-their-own-words)
gives PostgreSQL's. The codes are listed in
[Errors and troubleshooting](./troubleshooting.md#error-codes).

### Errors raised by a function

A function can answer a request with a response of its own by raising the
SQLSTATE `PGRST`, as PostgREST allows. The MESSAGE is a JSON object with
`code` and `message` (and optionally `details` and `hint`), which becomes the
body in the shape above, and the DETAIL is a JSON object with the `status`,
the `headers` and optionally a `status_text`:

```sql
RAISE EXCEPTION '{"code": "123", "message": "Payment Required", "hint": "Upgrade"}'
  USING ERRCODE = 'PGRST',
        DETAIL = '{"status": 402, "headers": {"X-Powered-By": "Nerd Rage"}}';
```

That body is always `{code, message, details, hint}`. A schema that replaces
an API whose errors look different can supply the body itself: a `body` key in
the DETAIL, of any JSON type, is sent as the response body, as written.

```sql
RAISE EXCEPTION 'access required for report 7'
  USING ERRCODE = 'PGRST',
        DETAIL = '{"status": 403,
                   "body": {"detail": {"code": "access_required", "can_request": true}}}';
-- 403 {"detail":{"code":"access_required","can_request":true}}
```

With a `body` the MESSAGE need not be JSON -- it is free text, and is what the
server logs -- and `headers` is optional. A `status` is still required. The
body is serialised as JSON, so a string comes out quoted, and a `Content-Type`
in `headers` replaces `application/json` rather than being sent beside it,
for a body of another type. PostgREST ignores a `body` key, so this works the
same with and without `PGRST_COMPAT_MODE`. The status is the function's alone
and is not changed by `PGRST_DB_ERROR_STATUS`.

## GraphQL API

GraphQL is served at `/v1/graphql` from the same schema, roles and policies. It
has a page of its own: [GraphQL API](./graphql.md).

## Admin UI

The admin UI documents the API and lets you try it. The published images include
it. A binary you build yourself has it with the `admin-ui` feature:

```bash
cargo build --release -p postrust-server --features admin-ui
```

> [!WARNING]
> `/admin` asks for no credentials, and its OpenAPI document describes the exposed
> schema to whoever opens it. In production, block the path at your proxy, or set
> `PGRST_OPENAPI_MODE=disabled` to turn the document off.

### Admin Dashboard

The admin dashboard at `/admin` provides:

- Quick stats: Tables, functions, and relationships in your schema
- Links to all admin tools
- Modern dark-themed interface

### OpenAPI Specification

Access the OpenAPI 3.0 specification at `/admin/openapi.json`:

```bash
curl http://localhost:3000/admin/openapi.json
```

The spec documents:

- All REST endpoints (tables, RPC, GraphQL)
- Request/response schemas
- Filter operators
- Authentication requirements

### Swagger UI

Interactive API documentation at `/admin/swagger`:

- Test API endpoints directly from the browser
- View request/response schemas
- See example payloads
- Powered by Swagger UI 5.x (CDN)

### Scalar

Modern API documentation at `/admin/scalar`:

- Clean, modern interface
- Alternative to Swagger UI
- Same OpenAPI specification
- Powered by Scalar (CDN)

### GraphQL Playground

Interactive GraphQL IDE at `/admin/graphql`:

- Write and test GraphQL queries
- Schema explorer with documentation
- Query history
- Variable editor
- Powered by GraphQL Playground
