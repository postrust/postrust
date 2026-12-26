# Hasura and Postrust, asked the same things

A comparison of permissions: the same database, the metadata a Hasura exported,
and each operation sent to both servers under the same role and session.
`scripts/hasura-conformance` replays Hasura's own test corpus; this one is
written against what a role must not see.

Needs Python 3.8 or later and nothing else.

| File | What it does |
|---|---|
| `setup.py` | Loads the schema and rows into an empty Hasura, defines the metadata, exports it |
| `corpus.py` | The operations |
| `diff.py` | Sends them to both servers and says where the answers differ |
| `known.py` | What is known about each difference; anything else is printed as `new` |
| `live.py` | A small WebSocket client, for subscriptions |

The schema, the rows and the last export are in
`crates/postrust-hasura-metadata/tests/fixtures/real-hasura/`.

## Running it

Nothing here starts a server. The database must be a throwaway: `setup.py`
drops its `public` and `crm` schemas.

```bash
export SECRET=anything
docker network create hasuradiff
docker run -d --name hasuradiff-pg --network hasuradiff -p 127.0.0.1:55600:5432 \
    -e POSTGRES_PASSWORD=postgres -e POSTGRES_DB=diff postgres:16-alpine
docker run -d --name hasuradiff-hasura --network hasuradiff -p 127.0.0.1:55601:8080 \
    -e HASURA_GRAPHQL_DATABASE_URL=postgres://postgres:postgres@hasuradiff-pg:5432/diff \
    -e HASURA_GRAPHQL_ADMIN_SECRET="$SECRET" hasura/graphql-engine:v2.48.1

python scripts/hasura-diff/setup.py --hasura http://127.0.0.1:55601 \
    --admin-secret "$SECRET" --export metadata.json

cargo build -p postrust-server --features admin-ui,hasura-metadata
DATABASE_URL=postgres://postgres:postgres@127.0.0.1:55600/diff \
PGRST_DB_SCHEMAS=public,crm PGRST_DB_ANON_ROLE=postgres \
PGRST_HASURA_ADMIN_SECRET="$SECRET" PGRST_SERVER_PORT=55602 \
PGRST_GRAPHQL_HASURA_METADATA=metadata.json PGRST_GRAPHQL_TRACKED_ONLY=true \
    target/debug/postrust &

python scripts/hasura-diff/diff.py --hasura http://127.0.0.1:55601 \
    --postrust http://127.0.0.1:55602 --admin-secret "$SECRET" --out results.json
```

A run takes some minutes, most of it putting the rows back: once per server for
every write. `--only 'backend|upsert'` asks a part of the corpus.

The allowlist needs a second pair of servers, on the same database, that
enforce it: `HASURA_GRAPHQL_ENABLE_ALLOWLIST=true` on both. Then add
`--allowlist`.

After changing `setup.py` or `schema.sql`, replace the fixture's
`metadata.json` with the new export and the expected document with
`scripts/hasura-names.py`'s, as `tests/agreement.rs` says.

## What is compared

- **Data** exactly, but for how a number is spelt (`1000.10` and `1000.1`), and
  for the order of rows where the operation asked for none.
- **The tables** after every write, so that an answer that agrees about a write
  that did not happen, or that went too far, still differs.
- **Refusals** by there being one, then `extensions.code`, `extensions.path`
  and the message. The first that differs is what is reported.
- **Each role's schema**, by introspection: types, fields, arguments and
  nullability, not descriptions. The whole list is under `schemas` in `--out`.

The order of keys in an object is not compared. Hasura keeps the order they
were asked in and Postrust sorts them.

## The last run

2026-12-25, `hasura/graphql-engine:v2.48.1`, Postrust at `486c954` with
`PGRST_GRAPHQL_TRACKED_ONLY=true` and the export read at start-up:

| | Before the fixes, at `a712833` (2,085 operations) | The same 2,085 | With the 123 added |
|---|---|---|---|
| Identical | 1,758 | 1,812 | 1,862 |
| Postrust answers what Hasura refuses | 75 | 50 | 91 |
| Postrust refuses what Hasura answers | 126 | 105 | 121 |
| Other data, or other tables afterwards | 4 | 2 | 17 |
| A refusal said otherwise | 118 | 112 | 113 |
| The last digits of a number | 4 | 4 | 4 |

By class, of the 346 that differ: 171 `bug`, 101 `noise`, 40 `missing`,
34 `deliberate`, none `new`. The allowlist's 35 operations: 33 identical, one
`deliberate`, one `noise`. All 23 roles' schemas differ somewhere.

Run again the same day on the working tree after `96dfc9e`, all 2,208
operations: 1,904 identical, 101 refused that Hasura answers, 36 answered that
Hasura refuses, 11 with other data or tables, 152 where a refusal said
otherwise, 4 on a number's digits. By class: 134 `noise`, 90 `bug`, 40
`missing`, 34 `deliberate`, and 6 `new` -- `where: null` on a read, refused
since nulls inside an expression were, and since read as no `where`.

And once more after `9daa1a9`, with a null compared with refused and one
expression read as a list of one: 1,916 identical; 163 `noise`, 46 `bug`,
43 `deliberate`, 40 `missing`, none `new`.

Then with Hasura's names for types read in a variable, fractional numbers in
variables and `args` optional where nothing is required: 1,919 identical;
169 `noise`, 43 `deliberate`, 40 `missing`, 37 `bug`, none `new`.

Then with array columns compared with arrays and a delete's `returning` read
after the delete: 1,940 identical; 169 `noise`, 43 `deliberate`, 36 `bug`,
20 `missing`, none `new`.

Then with functions returning one row, subscriptions to functions and
`@cached` read: 1,956 identical; 169 `noise`, 43 `deliberate`, 36 `bug`,
4 `missing` (`_stream`), none `new`.

Then with `_stream` subscriptions and a subscription to an absent row
answered `null`: 1,971 identical; 169 `noise`, 43 `deliberate`, 25 `bug`,
nothing `missing`, none `new`.

Then with those 25 answered as Hasura answers them (a `numeric`'s digits, an
array as text, the codes of refusals, a null for a column that takes none, a
view's `_by_pk`): 1,997 identical; 168 `noise`, 43 `deliberate`, no `bug`,
nothing `missing`, none `new`.

The 123 are the shapes next to what had been fixed, and conditions that are no
condition: `where: {owner: null}`, which Hasura refuses, was every row.
