# GraphQL permissions

A permission document says, for each role, which columns and rows of a table it
may read and write over GraphQL. It is Hasura's permission model, and it is
optional: without one, database grants and row-level security decide, as they
do for REST.

**Choose row-level security when a rule must hold everywhere**: over REST, over
GraphQL, and for anything else that connects to the database. Use this document
when you are [moving from Hasura](./migrate-from-hasura.md), or when roles need
different GraphQL schemas from one database role. The two work together, and a
row has to pass both.

Set `PGRST_GRAPHQL_METADATA` to the document, or to a path that holds it:

```bash
PGRST_GRAPHQL_METADATA=/etc/postrust/graphql-metadata.json
```

A document that cannot be read or parsed stops the server. The names the same
document can carry are in [GraphQL Names](./configuration.md#graphql-names).

## A permission document

```json
{
  "public.article": {
    "permissions": {
      "user": {
        "select": {
          "columns": ["id", "title", "content"],
          "filter": { "$or": [{ "author_id": "X-Hasura-User-Id" },
                              { "is_published": true }] },
          "limit": 10,
          "allow_aggregations": true,
          "computed_fields": ["get_articles"]
        },
        "insert": {
          "columns": "*",
          "check": { "author_id": "X-Hasura-User-Id" },
          "set": { "author_id": "X-Hasura-User-Id" },
          "backend_only": false
        },
        "update": { "columns": ["title"], "filter": {}, "check": {} },
        "delete": { "filter": { "is_published": false } }
      },
      "anonymous": {
        "select": { "columns": "*", "filter": { "is_published": true } }
      }
    }
  }
}
```

## Permission keys

- **`columns`** is a list, or `"*"` for every column the table has. The two
  differ for a column added later: `"*"` covers it and a list does not. A
  column outside the set is not merely unreadable — it is absent from the type,
  which is what makes a permission a statement about the schema rather than
  about a request.
- **`filter`** and **`check`** are boolean expressions in the same shape a
  `where` argument takes, with one addition: a string like `X-Hasura-User-Id`
  stands for the caller's session variable of that name. `filter` chooses rows
  before the operation; `check` is what a written row must satisfy after it.
- **`set`** fills columns in from the server, overriding whatever the request
  said — which is how `author_id` comes from the caller's identity rather than
  from the caller.
- **`limit`** is a ceiling, not a default: a request asking for more gets this,
  and one asking for fewer gets what it asked for.
- **`allow_aggregations`** is separate from reading rows because counting rows
  you cannot see is a way of seeing them.
  It covers every way of aggregating the table's rows: its own
  `<table>_aggregate` root, a relationship's `<name>_aggregate` field, an
  aggregate predicate in `where`, and the `<function>_aggregate` of a function
  returning its rows. Without it none of those is in the role's schema.
  Ordering by a relationship's aggregate is the exception, as it is in Hasura:
  it says which parent has more, not how many.
- **`query_root_fields`** and **`subscription_root_fields`** list which of the
  table's root fields the role gets on each root: `select`, `select_by_pk` and
  `select_aggregate`, and on the subscription root `select_stream`, which
  decides whether the role gets the `<table>_stream` root (5.0; earlier versions
  accept the name and expose nothing). Left
  out (or `null`) means all of them; `[]` means none, which leaves the table
  reachable only through a relationship from another one. A field left out is
  absent from the role's schema, as a table it cannot read is. The lists only
  take away: `select_aggregate` still needs `allow_aggregations`. They cover a
  table's own root fields, not a function that returns its rows or the
  aggregate of a relationship to it. With Apollo Federation on, a role without
  `select_by_pk` on the query root cannot resolve the table through `_entities`
  either, which is stricter than Hasura. Any other name in a list is an error.
- **`backend_only`** on an `insert`, `update` or `delete` permission hides the
  mutation from anything but a caller that proved it holds the admin secret
  (see [Hasura Authentication](./configuration.md#hasura-authentication)), whatever role it then
  claims.
- **`validate_input`** on an `insert`, `update` or `delete` permission names a
  webhook that is asked before the write is made, in Hasura's shape:

  ```json
  "validate_input": {"type": "http", "definition": {
    "url": "{{CHECKS_URL}}/article",
    "headers": [{"name": "X-Check-Key", "value_from_env": "CHECK_KEY"}],
    "forward_client_headers": false,
    "timeout": 10
  }}
  ```

  The server POSTs `{"version": 1, "role", "session_variables", "data":
  {"input": [...]}}`: the rows as the client wrote them for an insert, and the
  mutation's arguments (`_set` and the other operators, with `where` or
  `pk_columns`) for an update or a delete. A success status lets the write go
  ahead. `400` with `{"message": "..."}` refuses it with that message and the
  code `validation-failed`. Anything else (another status, a timeout, a
  redirect, an unreadable answer) refuses the write too, with `unexpected` and
  no detail; the reason is in the server log. Rows nested in an insert are
  sent to their own table's webhook as well, and every webhook of one root
  field is asked before that field writes anything. An administrator is not
  asked. What differs from Hasura:

  - A mutation with several root fields asks each field's webhook when that
    field is reached, so an earlier field's writes are already made (and are
    rolled back on a refusal) and a slow webhook holds the transaction open.
    Hasura asks every webhook before starting the transaction.
  - `x-hasura-admin-secret` is never forwarded, even with
    `forward_client_headers`.
  - `timeout` is in seconds and is capped at 120.
  - `{{NAME}}` in the URL and `value_from_env` are read from the environment
    when the document is loaded, and a missing variable stops the document
    being read rather than failing the first write.
  - The URL may be any `http` or `https` address the server can reach,
    internal ones included; it comes from the operator's metadata.

There is no `allow_upsert`. Hasura has no such setting either and discards the
key: whether an insert's `on_conflict` may overwrite a row is decided by the
role's `update` permission. A role without one can still insert with
`update_columns: []`, which leaves the existing row alone.

## What an absent entry means

Absent entries mean different things at different levels, and the difference
matters:

| | meaning |
|---|---|
| no `permissions` key on any table and no `roles` on any function | no permission layer at all — database roles and RLS, as before |
| a `permissions` key, even an empty one, or a function's `roles` | the layer is on, for every table |
| a role absent from a table's `permissions` | that role cannot touch that table |
| `select` absent for a role that has `insert` | it may write rows it cannot read |
| `columns` absent from a write permission | every column, which is Hasura's own default |

The third column of that table is why one permission anywhere turns the layer
on for every table: a document granting `user` a filtered view of `article` and
saying nothing about `author` is saying `user` cannot read `author` — not that
`author` is open to everyone. The same goes for a document whose only
permission is a function's `roles`, or a table's empty `permissions: {}`: it is
a permission layer that grants no table to anyone, so every role but the
administrator is answered from a schema with no tables in it. Grant the tables
those roles should read alongside it.

> [!WARNING]
> **The document governs GraphQL only.** REST does not read it. A table
> restricted in the document alone is not restricted over REST.

Over REST, what a caller may do is its database role's grants and the row-level security policies
on the tables. Grant the database roles no more
than they need, and use row-level security for rules that must hold on both.

An administrator (see [Hasura Authentication](./configuration.md#hasura-authentication)) is
answered from the whole schema, which includes `backend_only` mutations and
`VOLATILE` functions nobody was granted.

`scripts/hasura-names.py` converts these from Hasura's own metadata alongside
the names, from a running engine, a metadata directory, an export, or a list of
migration commands. A tracked table with no permissions in Hasura is written with
`"permissions": {}`, because in Hasura only an administrator reaches it. A
document converted from metadata with no permissions at all therefore refuses
every other role; remove the `permissions` keys to leave access to PostgreSQL's
own grants instead.

## Where a function is exposed

A function that answers with rows of a table is a root field, and which root it
goes on follows from what PostgreSQL says it does: `VOLATILE` may write, so it
is a mutation; `STABLE` and `IMMUTABLE` may not, so they are queries. Hasura
lets metadata override that, and a `VOLATILE` function tracked with
`exposed_as: query` is a decision a person made that no catalogue remembers.

Written down, the document grows a second section — and the table names move
into one of their own, which is the only shape change. The flat document above
is still read:

```json
{
  "tables": {
    "public.author": { "name": "Authors" }
  },
  "functions": {
    "public.volatile_func1": { "exposed_as": "query" },
    "public.my_tasks": { "session_argument": "claims" },
    "public.search_articles": {}
  }
}
```

Keys are `schema.function`. `exposed_as` is `query` or `mutation`; a function
absent from the section is placed by its volatility as before.

`session_argument` names the `json` or `jsonb` argument the server fills with
the caller's session. The client is not offered it and cannot write it. An
argument called `hasura_session` is known without being named; one called
anything else is an argument like any other until it is named here, and a client
that may write the session a function trusts is whoever it says it is. It is
read for the function behind a computed field too, under the same key.

An empty entry says only that the function is there to be served, which matters
under the setting below.

### Which functions are served

**Without `PGRST_GRAPHQL_TRACKED_ONLY=true`, a function does not have to be named
to be served.** Every query function in an exposed schema that returns rows of a
table a role can read is a root field for that role, whether or not the document
mentions it. This differs from Hasura, which serves a function only once it is
tracked: a function nobody tracked there is a field here. The rows it returns
are still held to the role's select permission on their table; what the
function does on the way is not. A mutation function is not
inferred this way where there is a permission layer: a role calls one only where
the function's `roles` names it.

With `PGRST_GRAPHQL_TRACKED_ONLY=true` a function is a root field, for a role and
for an administrator alike, only if `functions` has an entry for it, and `{}` is
enough. Set it for a project moved from Hasura: the converted document has an
entry for every function Hasura tracks. A document converted by an earlier
version left out those it had nothing else to say about, so convert it again
before turning the setting on. Computed fields do not need an entry.

Set the variable to the document itself, or to a path:

```bash
PGRST_GRAPHQL_METADATA='{"public.author": {"name": "Author"}}'
PGRST_GRAPHQL_METADATA="/etc/postrust/graphql-metadata.json"
```
