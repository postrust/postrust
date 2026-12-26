# Moving from Hasura

Postrust answers the queries a Hasura client already sends, at the address it
already sends them to. What has to move is the metadata: Hasura keeps names,
permissions and tracked functions there, and none of them can be recovered from
the database.

## Before you begin

- **Check that what you use is covered.** Queries, mutations, subscriptions,
  permissions and inherited roles are. Actions, remote schemas and event triggers
  are not converted. [Hasura conformance](./hasura-conformance.md) lists the
  known differences.
- **Export the metadata**: `hasura metadata export`, or keep the engine running
  for the script to ask.
- **Run Postrust beside Hasura first**, against the same database, and compare
  answers before moving a client.

## The steps

1. Convert the metadata, as [below](#converting-the-metadata).
2. Start Postrust with it, and with the settings Hasura had. Hasura's own
   spelling of these is read too:

   ```bash
   DATABASE_URL=postgres://authenticator:...@db/app
   PGRST_DB_SCHEMAS=public
   PGRST_DB_ANON_ROLE=web_anon
   PGRST_GRAPHQL_METADATA=/etc/postrust/graphql-metadata.json
   PGRST_GRAPHQL_TRACKED_ONLY=true
   HASURA_GRAPHQL_ADMIN_SECRET=...
   HASURA_GRAPHQL_UNAUTHORIZED_ROLE=anonymous
   ```

3. Read the start-up log. What did not carry over is named there or in the
   converter's output.
4. Send the same operations to both servers, as each role you have, and compare.
5. Point clients at Postrust's `/v1/graphql`.

> [!WARNING]
> **Permissions do not reach REST.** Hasura's permissions become GraphQL
> permissions only. The same tables are served over REST by the database role's
> grants and row-level security. Before exposing `/api`, read
> [Securing your API](./securing-your-api.md).

> [!NOTE]
> With no admin secret set, Hasura treats every caller as an administrator.
> Postrust ignores `x-hasura-*` headers instead. A setup that relied on that has
> to send the secret. See
> [Hasura Authentication](./configuration.md#hasura-authentication).

`PGRST_GRAPHQL_TRACKED_ONLY`, the allowlist, the auth webhook,
`HASURA_GRAPHQL_JWT_SECRET` and reading metadata directly are new in 5.0. On 4.x,
give the JWT settings as [`PGRST_JWT_*`](./configuration.md#authentication-settings).

## Converting the metadata

Hasura already holds every name and permission the document needs, and
`scripts/hasura-names.py` reads them out:

```bash
scripts/hasura-names.py --url http://localhost:8080 --admin-secret "$SECRET" > graphql-metadata.json
scripts/hasura-names.py --metadata-dir ./metadata > graphql-metadata.json
scripts/hasura-names.py --file metadata.json > graphql-metadata.json
```

It emits only the names that differ from what this server derives on its own,
so the document is the exceptions rather than the whole schema — usually a
short file. Where a table's custom root fields all follow from one word, that
word is carried as `name`, because it names the generated *types* as well and a
client reads those too; whatever the word cannot account for is written down
root by root.

It converts names, descriptions, function placement and session arguments,
[permissions](./graphql-permissions.md), inherited roles and
[the allowlist](./configuration.md#the-allowlist), which is taken from `query_collections` and
`allowlist` in an export and from `query_collections.yaml` and `allow_list.yaml`
in a metadata directory, and from the commands that make collections and
allow them (`create_query_collection`, `add_collection_to_allowlist` and the
rest). The script refuses a file that is not metadata, as the crate does. Actions,
remote schemas and event triggers are not converted, and neither is the
tracked-table list as such: a tracked table is written down only as something
that has permissions. Every tracked function is written down, as `{}` where
there is nothing else to say about it, and is held to that list only with
[`PGRST_GRAPHQL_TRACKED_ONLY=true`](./graphql-permissions.md#which-functions-are-served).

Relationships can be keyed by constraint name, by the foreign key column, or by
`table.column` on the far side. That is what lets the converter work from the
metadata alone: Hasura names a relationship by its column, and turning a column
into the constraint that carries it would otherwise need a database connection.

A document that cannot be read or parsed stops the server rather than being
ignored — serving derived names instead would answer every request under a
name the client does not send, and serving without its permissions would answer
with rows a rule was written to withhold.

## Reading Hasura metadata directly

A server built from this repository with the `hasura-metadata` feature, which the
published crate does not have, can skip the conversion step
and read Hasura's metadata where it already is:

```bash
# An export: `hasura metadata export -o json`, or an export_metadata reply
PGRST_GRAPHQL_HASURA_METADATA=./metadata.json
# A metadata directory, as the Hasura CLI lays it out
PGRST_GRAPHQL_HASURA_METADATA=./metadata
# The row Hasura keeps in hdb_catalog.hdb_metadata, in the connected database
PGRST_GRAPHQL_HASURA_METADATA=database
```

It is translated at start-up into the same document, by the same rules as the
script, and everything on this page about that document then applies. Set it
or `PGRST_GRAPHQL_METADATA`, not both: each says what a role may see, and the
server refuses to start rather than pick one.

Five things to know:

- **What does not carry over is logged, once, at start-up.** A permission key
  this server does not read, actions, remote schemas and
  triggers each produce a warning naming where it was. A
  role may be allowed more here than in Hasura for exactly those reasons, so
  read the warnings before serving traffic.
- **Or refused.** `PGRST_GRAPHQL_HASURA_METADATA_STRICT=true` makes any such
  warning a reason not to start, and lists them. For a deployment that would
  rather not serve than serve more than Hasura did.
- **An administrator still sees every table**, tracked or not, unless
  `PGRST_GRAPHQL_TRACKED_ONLY=true`. With it, the schema an administrator is
  answered from (and everyone, where the metadata has no permissions) holds
  only the tables the metadata names, with whichever document it came from.
  A relationship to a table left out goes with it, and so does a function
  returning its rows. It is about GraphQL only: REST serves what the
  database's grants allow. The server does not start with the setting on and
  no table named.
- **Every role is served functions Hasura never tracked**, where they return
  rows of a table the role can read, unless `PGRST_GRAPHQL_TRACKED_ONLY=true`.
  Set it for a project moved from Hasura; see
  [Which functions are served](./graphql-permissions.md#which-functions-are-served).
- **It is read again on a reload.** `NOTIFY pgrst, 'reload schema'` re-reads
  the metadata along with the schema, so a permission changed in it takes a
  notification and not a restart; that needs `PGRST_DB_CHANNEL_ENABLED`, and a
  host that runs background work, as a schema reload does. The same goes for
  `PGRST_GRAPHQL_METADATA` when it names a file. Metadata that can no longer
  be read, or that now tracks nothing, is logged and leaves the last readable
  one in force: a reload never ends with no permission layer. When the
  metadata did change, every operation still running over a WebSocket ends
  with one last `access-denied` message saying the permissions changed. A
  subscription is a query read again from the schema it started on, so it is
  ended rather than left answering under a permission that was taken away;
  a client that subscribes again is answered under the new ones.
- **A build without the feature refuses the variable** instead of ignoring it.
  Ignoring it would start a server with no permission layer.

In a metadata directory, only the files `tables.yaml` includes are read. A
table file left behind after its include was removed is reported and skipped,
where the script reads it.

Inherited roles are resolved into ordinary permissions, here and by the script.
A role gets the rows of all its parents, a write only where the parents
that have one have the same one, and its own permission in place of an
inherited one, all as in Hasura. One thing is stricter: where Hasura shows a
column in the rows of one parent and answers null in those of another, the
document cannot say so, and the column is left out of every row. That, and a
write whose parents' permissions are written differently but may mean the same,
is logged with the table, the role and what is missing, and so stops a server
in strict mode; give the inherited role a permission of its own to settle it.
Roles that inherit from each other in a cycle are an error. The script prints
the same warnings as notes, and has no strict mode.
