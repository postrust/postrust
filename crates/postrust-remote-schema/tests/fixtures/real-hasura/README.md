# An export of a running Hasura

`export.json` is what `export_metadata` (version 2 of the command, version 3 of the document) of `hasura/graphql-engine:v2.50.1` answered, unedited but for its indentation. It has no secret in it: the database's URL, a webhook, a remote's URL and a token are each the name of an environment variable.

What is in it was made through the metadata API of that server, against a PostgreSQL 16 with the tables `customers` and `orders`, and a stub that was the remotes, the handler and the webhooks. Every object was consistent. One relationship, `buyer`, was given by `replace_metadata` in the older form (`hasura_fields`), which Hasura still takes there and exports as it was given.

`postrust-actions`, `postrust-events` and `postrust-remote-schema` have the same file, each for the part it reads.
