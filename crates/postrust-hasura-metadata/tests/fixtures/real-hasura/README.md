# Metadata a running Hasura exported

`metadata.json` is the answer of `export_metadata` from
`hasura/graphql-engine:v2.48.1`, unedited. It holds no secret: the database is
named by `from_env`.

| File | What it is |
|---|---|
| `schema.sql` | The tables, view and functions it is about |
| `seed.sql` | Rows for them, loaded again before every write that is compared |
| `metadata.json` | The export |
| `../expected/real_hasura.json` | The document both converters make of it |

It was made by `scripts/hasura-diff/setup.py`, which loads the SQL into an
empty Hasura, defines everything through the metadata API, and exports. The
same directory has the comparison of a Hasura and a Postrust on this database.

## The warnings it converts with

`tests/agreement.rs` lists them, and each is something the server does not do:

- **`account`, `project` and `task`, for `emp_boss`, `chief` and
  `user_viewer`**: inherited roles whose parents grant different columns of
  different rows. Hasura answers null where the row's own parent does not grant
  the column; here the column is left out.

What it converts without a warning, and once did not: a session argument called
`claims`, on `claimed_tasks` and on the function of `account`'s computed field
`relation`; `backend_only` on `tenant`'s update and delete; and the functions
Hasura tracks with nothing else to say about them, each an empty entry.

Hasura itself lists one object as inconsistent, on purpose: `emp_boss` would
inherit a delete on `task` that its parents disagree about.
