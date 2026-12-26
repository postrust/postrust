# GraphQL API

Postrust serves a GraphQL API generated from the database schema, in the dialect
Hasura speaks. A client generated against Hasura (its queries, its codegen
output, its endpoint) points at this server unchanged. How closely the two agree
is [measured](./hasura-conformance.md).

```bash
curl http://localhost:3000/v1/graphql \
  -H "Content-Type: application/json" \
  -d '{"query": "{ todos(where: {done: {_eq: false}}, limit: 5) { id task } }"}'
```

## Endpoints

| Method | Endpoint | Description |
|--------|----------|-------------|
| `POST` | `/v1/graphql` | Execute a query or mutation |
| `GET` | `/v1/graphql` | GraphQL Playground |
| `GET` | `/v1/graphql/ws` | Subscriptions over WebSocket |
| `POST` | `/api/graphql` | The same surface, for anything already pointed here |

`/v1/graphql` is where a Hasura client sends its queries and, for most
generated clients, the only address they can be told about.

## Shape of the schema

For a table `author`, with a to-many relationship `articles`:

| Root field | What it answers |
|---|---|
| `author(where:, order_by:, distinct_on:, limit:, offset:)` | the rows |
| `author_by_pk(id: 1)` | one row, or null |
| `author_aggregate(where: …)` | `aggregate { count sum { … } }` and `nodes { … }` |
| `insert_author(objects:, on_conflict:)` | `affected_rows` and `returning { … }` |
| `insert_author_one(object:, on_conflict:)` | the row written |
| `update_author(where:, _set:, _inc:, …)` | `affected_rows` and `returning { … }` |
| `update_author_by_pk(pk_columns: {id: 1}, _set:)` | the row written |
| `update_author_many(updates: [{where, _set, …}])` | one mutation response per update |
| `delete_author(where:)` | `affected_rows` and `returning { … }` |
| `delete_author_by_pk(id: 1)` | the row removed |

The root types are named `query_root`, `mutation_root` and `subscription_root`
unless Apollo Federation is enabled, where the root types are `Query`,
`Mutation` and `Subscription`. The subscription root mirrors the query root —
`author`, `author_by_pk` and `author_aggregate`, with the same arguments — and
each of its fields is a live query: the answer now, and the answer again
whenever it changes. Functions of the query root are there too.

*New in 5.0.* Beside them,
`author_stream(batch_size: 10, cursor: {initial_value: {id: 0}, ordering:
ASC}, where: {…})` is not a live query but a stream: the rows past the cursor,
a batch at a time, each sent once. See [Realtime](./realtime.md).

## Queries

```graphql
query {
  author(
    where: { name: { _ilike: "%rust%" } }
    order_by: [{ created_at: desc_nulls_last }, { name: asc }]
    limit: 10
    offset: 20
  ) {
    id
    name
    articles(where: { published: { _eq: true } }, limit: 5) {
      id
      title
    }
    articles_aggregate {
      aggregate {
        count
      }
    }
  }
}
```

An embedded list takes the same five arguments the root field does --
`where`, `order_by`, `distinct_on`, `limit` and `offset` -- applied inside the
child's own subselect, so the limit bounds rows per parent and the ordering
happens before it.

A `json` or `jsonb` column takes a `path`, which reads one part of the
document the way `#>` does:

```graphql
{
  events {
    payload
    actor: payload(path: "actor.login")
    first_file: payload(path: "commits[0].files[0]")
    odd_key: payload(path: "['a key with spaces']")
  }
}
```

A leading `$` is the document itself and may be left out; keys are written
bare or after a dot; an index or a quoted key goes in brackets. A step the
document does not have reads null.

### Filtering

`where` takes a generated `<table>_bool_exp`. Every comparison is named for the
type it applies to, so an unknown operator or an ill-typed operand is refused
by validation rather than by the database.

| Group | Operators |
|---|---|
| Any column | `_eq` `_neq` `_gt` `_gte` `_lt` `_lte` `_in` `_nin` `_is_null` |
| Array columns | `_eq` `_neq` `_gt` `_gte` `_lt` `_lte` `_contains` `_contained_in`, each against a list; `_in` `_nin` against a list of lists; `_is_null` |
| Text | `_like` `_nlike` `_ilike` `_nilike` `_similar` `_nsimilar` `_regex` `_iregex` `_nregex` `_niregex` |
| `json`/`jsonb` | `_contains` `_contained_in` `_has_key` `_has_keys_any` `_has_keys_all` `_jsonb_path_exists` `_jsonb_path_match` `_cast: { String: … }` |
| `ltree` | `_ancestor` `_descendant` `_matches` `_matches_fulltext` and their `_any` forms |
| PostGIS | `_st_contains` `_st_crosses` `_st_equals` `_st_intersects` `_st_overlaps` `_st_touches` `_st_within` `_st_d_within` `_st_3d_d_within` `_cast: { geography: … }` |

A question can also be asked about a whole related set rather than about any
one row of it:

```graphql
{
  authors(where: { books_aggregate: { count: { predicate: { _gt: 2 } } } }) {
    name
  }
}
```

`count` takes the same `columns` and `distinct` the aggregate field does, and a
`filter` narrowing what is counted; `bool_and` and `bool_or` fold one boolean
column, named under `arguments`. Each takes a `predicate`, which is an ordinary
comparison against the number or the truth value the aggregate produced. Over no
related rows at all `count` is zero and the folds are null, which is how
"authors with no books" is written.

Combine them with `_and`, `_or` and `_not`, and follow a relationship by naming
it:

```graphql
query {
  article(
    where: {
      _or: [
        { author: { name: { _eq: "Ada" } } }
        { _and: [{ views: { _gt: 100 } }, { published: { _eq: true } }] }
      ]
    }
  ) {
    id
    title
  }
}
```

### Ordering

`order_by` takes a **list** of single-key objects, because ordering is ordered:
`{name: asc, id: desc}` is one object whose two keys have no defined
precedence, and the client that wrote it meant name first.

The direction is an enum: `asc`, `desc`, `asc_nulls_first`, `asc_nulls_last`,
`desc_nulls_first`, `desc_nulls_last`. A direction given as null is no
direction, which is how a client makes an ordering optional.

You can order by a related row's column, or by an aggregate of a row's
children:

```graphql
query {
  author(
    order_by: [
      { articles_aggregate: { count: desc } }
      { contact: { phone: asc } }
    ]
  ) {
    name
  }
}
```

### Aggregates

```graphql
query {
  article_aggregate(where: { author_id: { _eq: 1 } }) {
    aggregate {
      count
      count_distinct: count(columns: [author_id], distinct: true)
      sum { views }
      avg { views }
      max { published_on }
      min { published_on }
      stddev { views }
      variance { views }
    }
    nodes {
      id
      title
      author { name }
    }
  }
}
```

`nodes` is a rows selection like any other: it takes relationships and computed
fields, not only columns.

`count` counts rows. `count(columns: [category])` counts the rows where those
columns are not null, and `distinct: true` counts the distinct values among
them — so a selection may ask for several counts at once, each under its own
name:

```graphql
{
  widgets_aggregate {
    aggregate {
      count
      named: count(columns: [category])
      categories: count(columns: [category], distinct: true)
    }
  }
}
```

## Computed fields

A function of a table's row is a field of that table. Where it takes more than
the row, the rest goes under `args`, so a parameter called `limit` cannot
shadow the one that pages the result:

```graphql
{
  locations {
    location
    distance(args: { from: { type: "Point", coordinates: [0, 0] } })
  }
}
```

The same applies to a function returning rows of another table, which is a
relationship rather than a column: `get_articles(args: {search: "rust"}) { id }`,
and `get_articles_aggregate(args: {search: "rust"})` beside it. A `hasura_session
json` parameter is filled by the server from the caller's verified claims and is
not an argument the client can write. One called anything else has to be named
as the function's `session_argument` in the metadata document; see
[GraphQL permissions](./graphql-permissions.md#where-a-function-is-exposed).

## Mutations

### Insert

```graphql
mutation {
  insert_author(
    objects: [
      { name: "Ada", articles: { data: [{ title: "On the Analytical Engine" }] } }
      { name: "Grace" }
    ]
    on_conflict: { constraint: author_name_key, update_columns: [bio] }
  ) {
    affected_rows
    returning {
      id
      name
      articles { id title }
    }
  }
}
```

A nested object writes the related row in the same transaction, in either
direction, and `affected_rows` counts every row written rather than every row
returned. An empty `update_columns` is `DO NOTHING`.

`insert_author_one(object: {...})` is the same thing spelled for one row, and
answers with the row rather than with a mutation response.

### Update

```graphql
mutation {
  update_article(
    where: { author: { name: { _eq: "Ada" } } }
    _set: { published: true }
    _inc: { views: 1 }
  ) {
    affected_rows
    returning { id title views }
  }
}
```

| Operator | Effect |
|---|---|
| `_set` | replace the column |
| `_inc` | add to a numeric column |
| `_append` / `_prepend` | concatenate onto a `jsonb` column |
| `_delete_key` | remove a key |
| `_delete_elem` | remove an array element by index |
| `_delete_at_path` | remove at a path, given as a list of keys |

Each takes an input object over the table's `jsonb` columns --
`_append: { config: {...} }`, `_delete_key: { config: "stale" }` -- and a
table with no `jsonb` column is not offered them at all.

`update_article_by_pk(pk_columns: {id: 1}, _set: {...})` addresses one row. An
update that changes nothing changes no rows and says so.

`update_article_many(updates: [...])` applies several updates, each with its
own filter, in the order given, and answers with one mutation response per
entry. They share a transaction, so this is not the same as sending them one at
a time:

```graphql
mutation {
  update_article_many(
    updates: [
      { where: { id: { _eq: 1 } }, _set: { title: "First" } }
      { where: { author_id: { _eq: 2 } }, _inc: { views: 1 } }
    ]
  ) {
    affected_rows
  }
}
```

### Delete

```graphql
mutation {
  delete_article(where: { published: { _eq: false } }) {
    affected_rows
    returning {
      id
      title
      author { name }
    }
  }
}
```

`returning` can carry relationships: the delete runs in a CTE and the
projection reads from it, while the rows it points at are still there.

`where` is required. A bulk delete with no predicate is a delete of the whole
table, so the schema says it is not a query that can be written -- a client's
own tooling catches it before the request is sent.

### One mutation is one transaction

A mutation may name several root fields, and they are resolved one after
another inside a single transaction. If any of them fails, none of them
happened.

```graphql
mutation {
  insert_order(objects: { customer_id: 1 }) { affected_rows }
  insert_order_line(objects: { order_id: 1, sku: "X" }) { affected_rows }
}
```

## Validation

A request is validated against the schema before it runs, and a document that
cannot mean what it says is refused rather than answered:

```graphql
query ($limit: String) { author(limit: $limit) { id } }
```

`limit` is an `Int`, so this is refused — `variable 'limit' is declared as
'String', but used where 'Int' is expected` — as is a non-null variable given
an explicit null. A nullable variable may stand where a non-null is expected
when either it or the place has a default, since the default is then what fills
it.

A null written into a comparison is refused too: `where: {id: {_eq: null}}`
reads as `id = NULL`, which is never true, so a client that wrote it meant
something the query cannot mean. A variable standing for a null counts; a
variable that was simply not given does not, since an absent variable makes
the comparison itself absent.

Two deliberate exceptions, both of them things Hasura accepts:

- A variable that is *declared and never used*. The specification says a
  document like that is invalid; Hasura executes it, and a client whose filter
  was edited years ago has been getting answers ever since.
- A value written as a string where a number or a boolean is expected --
  `insert_test_types(objects: [{c1_smallint: "32767", c20_boolean: "true"}])`,
  or `article(offset: "1")`. A column's value is read the way PostgreSQL reads
  a literal, which takes either spelling. `limit` is the exception to the
  exception and stays strict, because that is where Hasura draws the line
  too.

## Batching

A body that is a JSON *array* is several operations in one request, answered
with an array of responses in the order they were sent — the shape Apollo's
batching client sends and Hasura answers:

```json
[
  { "query": "{ author { id } }" },
  { "query": "mutation { insert_author(objects: {name: \"Ada\"}) { affected_rows } }" }
]
```

Each entry is its own operation with its own transaction, and each answers for
itself: one of them failing does not affect the others, and the array comes
back whole. Batching saves round trips; naming several root fields inside one
mutation is what makes several writes atomic.

## Errors

Errors come back in Hasura's envelope, which client code branches on: there is
no `data` key at all on failure, and `extensions.code` is the machine-readable
half.

```json
{
  "errors": [
    {
      "message": "duplicate key value violates unique constraint \"author_name_key\"",
      "extensions": { "path": "$", "code": "constraint-violation" }
    }
  ]
}
```

The status is 200 for all of it. A GraphQL error is a value in the response
body, not a transport failure.

## Names the schema cannot carry

Hasura keeps some names in metadata rather than in the database: what a
relationship is called, what a computed field is called, what a table's type is
called — and which root a function is exposed on, which its volatility would
otherwise decide. Reflection cannot recover a decision nobody wrote down, so
they are given to the server through `PGRST_GRAPHQL_METADATA`, and
`scripts/hasura-names.py` converts them out of an existing Hasura deployment.
See [Configuration](./configuration.md#graphql-names).

## Type Mapping

Scalars keep their PostgreSQL names, because `query ($x: jsonb!)` names a type
and a client that declares one is naming this.

| PostgreSQL | GraphQL |
|------------|---------|
| `integer`, `int4`, `int2`, `smallint` | `Int` |
| `bigint`, `int8` | `bigint` |
| `real`, `float4`, `float8`, `double precision` | `Float` |
| `numeric`, `decimal` | `numeric` |
| `boolean` | `Boolean` |
| `text`, `varchar`, `char` | `String` |
| `citext` | `citext` |
| `json`, `jsonb` | `json`, `jsonb` |
| `uuid` | `uuid` |
| `timestamp`, `timestamptz` | `timestamp`, `timestamptz` |
| `date`, `time`, `timetz` | `date`, `time`, `timetz` |
| `geometry`, `geography` | `geometry`, `geography` -- GeoJSON in both directions |
| `ltree` | `ltree` |
| a type this server knows nothing about | a scalar of that name |
| `_type` (arrays) | `[InnerType]` |

PostgreSQL has no `ID` type. A text-, integer- or UUID-backed identifier can
be exposed as GraphQL `ID` without changing its database type by adding a
`column_types` entry to `PGRST_GRAPHQL_METADATA`:

```json
{
  "tables": {
    "public.author": {
      "column_types": { "id": "ID" }
    }
  }
}
```

A table marked as an enumeration in `PGRST_GRAPHQL_NAMES` becomes a GraphQL
enum built from its rows, and every column with a foreign key to it is typed as
that enum.

## Authentication

GraphQL requests use the same JWT authentication as REST. For the admin secret,
`X-Hasura-Role` and webhook authentication, see
[Hasura Authentication](./configuration.md#hasura-authentication).

```bash
curl -X POST http://localhost:3000/v1/graphql \
  -H "Authorization: Bearer eyJhbGciOiJIUzI1NiIs..." \
  -H "Content-Type: application/json" \
  -d '{"query": "{ author { id name } }"}'
```

The JWT role is used for PostgreSQL row-level security, just as for REST.

A token that does not verify is refused with `invalid-jwt`. One that verifies but
names no role, on a server with no anonymous role, is refused with
`jwt-missing-role-claims`. Neither is answered as the anonymous role; a request
with no `Authorization` header is. With no JWT secret configured there is nothing
to verify a token against, and GraphQL ignores the header, as Hasura does with
JWT mode off. REST refuses it.

The `x-hasura-*` claims of a verified token become `SET LOCAL` settings, so a
policy reading `current_setting('hasura.user_id')` sees what a Hasura
permission rule would have seen. Session variables come from the token, never
from request headers: honouring the header would let any caller name its own
identity.

A Hasura permission document (`PGRST_GRAPHQL_METADATA`) applies to GraphQL only.
REST serves the same tables by database grants and row-level security alone; see
[GraphQL permissions](./graphql-permissions.md).

## Introspection

The schema supports full introspection, which is what a codegen tool reads:

```graphql
query {
  __schema {
    queryType { name }
    types {
      name
      fields { name type { name kind } }
    }
  }
}
```

## Apollo Federation

The GraphQL API can be an Apollo Federation v2 subgraph, so that an Apollo
router composes it with other services. It is opt-in: with
`PGRST_GRAPHQL_FEDERATION` unset or false, Federation metadata is inert and the
generated SDL is unchanged.

```bash
PGRST_GRAPHQL_FEDERATION=true
PGRST_GRAPHQL_TYPE_PREFIX=billing   # optional
```

With it on, the schema gains:

- `_service { sdl }`, the subgraph SDL a router composes from, and
  `_entities(representations:)`, which resolves entities by key.
- The Federation v2 directives. A table's primary key is its `@key`.
- The root type names a router expects, `Query`, `Mutation` and
  `Subscription`, in place of Hasura's `query_root` family.

[PostgreSQL as an Apollo Federation subgraph](https://postrust.org/blog/postgresql-apollo-federation-subgraph/)
walks through two databases, a Postrust subgraph over each and Apollo Router in
front. It runs as [`examples/federation`](../examples/federation).

### Shared entities

When another subgraph owns the same entity, mark the table as shared in
`PGRST_GRAPHQL_METADATA`:

```json
{
  "tables": {
    "public.users": {
      "federation": { "shared": true }
    }
  }
}
```

A shared table keeps its unprefixed object type, so two subgraphs can both
contribute to it. The type is marked `@shareable`
(`type users @key(fields: "id") @shareable`), which covers its columns, computed
fields, relationships and relationship aggregates, so another subgraph may
resolve the same fields.

### Type prefix

`PGRST_GRAPHQL_TYPE_PREFIX` prefixes generated types and root fields, so that
several Postrust subgraphs do not collide when composed. A shared entity is the
exception for its object type only: with the prefix `billing`, the table above
is still `users @key(...)`, while its root fields and helper types are
`billing_users`, `billing_users_bool_exp` and `billing_users_aggregate`.

### How _entities matches

Representations are checked against each key field's GraphQL type before any
query runs. A field exposed as `Int` requires a JSON integer. A field exposed as
`ID` accepts the string or the integer spelling, and is normalised to the
column's integer, text or UUID type. A `bigint` or `numeric` key accepts a number
or the exact decimal string its scalar serialises to. An invalid key is a
GraphQL error, without a trip to the database.

Each type's representations are then resolved in one query, and PostgreSQL
decides what matches. A key it considers equal but spells differently (an
uppercase UUID, a `citext` value in another case, a `timestamptz` with a
different offset) finds its row. A key that matches nothing is a `null` in its
position rather than an error for the whole list. Select permissions apply to
`_entities` exactly as to any other read.

### What Federation does not support yet

Keys other than the primary key, repeatable or nested keys, extended and
external fields, `@requires`, `@provides`, `@override`, `@tag`,
`@inaccessible`, `@composeDirective`, `@interfaceObject` and federated tracing.

[`scripts/apollo-federation`](../scripts/apollo-federation) runs Postrust as the
Products subgraph of Apollo's subgraph compatibility suite. The suite runs in CI,
and a required-capability failure fails the build.

## GraphQL or REST

| Feature | REST | GraphQL |
|---------|------|---------|
| Endpoint | Multiple (`/users`, `/orders`) | Single (`/v1/graphql`) |
| Field selection | `?select=id,name` | Query fields |
| Filtering | `?status=eq.active` | `where: { status: { _eq: "active" } }` |
| Relationships | `?select=*,customer(*)` | Nested fields |
| Pagination | `?limit=10&offset=20` | `limit: 10, offset: 20` |
| Multiple resources | Multiple requests | Single query |
| Multiple writes | Multiple requests | One transaction |
| Response shape | Fixed | Matches query |
