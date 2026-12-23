# postrust-remote-schema

Remote schemas for [Postrust](https://postrust.org/): the root fields of another GraphQL server, served beside the ones generated from your tables, as Hasura's `add_remote_schema` does. A client sends one query to Postrust; the part of it under a remote's field is sent on to that remote, and the answer is put back where it was asked for.

It is a plugin for [`postrust-server`](../postrust-server), added to a binary of your own. It is not published yet.

## Using it

```rust,no_run
use postrust_remote_schema::{RemoteSchema, RemoteSchemas};
use postrust_server::{Builder, Host};
use std::time::Duration;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let remotes = RemoteSchemas::new([
        // Administrators only, since nobody else is named.
        RemoteSchema::new("countries", "https://countries.example.com/graphql")
            .type_prefix("Countries_"),
        // A URL or a token that is a secret is better kept in the environment.
        RemoteSchema::from_env("billing", "BILLING_GRAPHQL_URL")
            .header_from_env("authorization", "BILLING_TOKEN")
            .timeout(Duration::from_secs(10))
            .namespace("billing")
            .type_prefix("Billing_")
            .roles(["accountant"]),
    ])?;

    let config = postrust_core::AppConfig::try_from_env()?;
    let app = Builder::new(config, Host::SERVER)
        .plugin(remotes)
        .build()
        .await?;

    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await?;
    axum::serve(listener, app.router).await?;
    Ok(())
}
```

```graphql
query ($id: ID!) {
  orders { id total }                 # from the database
  country(code: "IN") { name }        # from countries
  billing { invoice(id: $id) { due } } # from billing, under its namespace
}
```

| Setting | Default | |
|---|---|---|
| `header`, `header_from_env` | none | Sent with every request to the remote |
| `timeout` | 60 s | For one request, up to its last byte; at most an hour |
| `max_response_bytes` | 16 MiB | A larger answer is dropped and the field fails |
| `type_prefix`, `type_suffix` | none | Put around the name of each of the remote's types |
| `namespace` | none | One field that holds the remote's root fields |
| `roles` | none | Hasura roles that may use the remote, beside an administrator |
| `public` | off | Everyone may |
| `start_without_it` | off | Start even if the remote cannot be introspected |

A remote is introspected once, at start-up. A change to its schema is seen on a restart.

### Names

A remote cannot replace anything of yours. If one of its types or root fields has a name your schema already has, the schema is not built, and the error in the log names the remotes and says to use a prefix or a namespace. **Look for that error after adding a remote:** a clash in the administrator's schema leaves the server running with no GraphQL at all, and one in a role's schema leaves that role with nothing. Two remotes that clash with each other are refused at start-up.

The names are Hasura's. The built-in scalars are never renamed. The root types keep their names whatever the prefix, except under a namespace, where `Query` becomes `billingQuery`. `__typename` gives the name a type has here.

### When a remote is down

By default the server does not start, and the error names the remote. With `start_without_it` it starts without the remote's fields and asks again in the background, after 5 seconds at first and then less and less often, up to every 5 minutes. Once the remote has answered, its fields appear at the next reload of the schema cache (`NOTIFY pgrst, 'reload schema'`, with `db_channel_enabled` on). Nothing triggers that reload for you. On a host with no background work (AWS Lambda) it is not asked again.

A remote that goes down later fails the fields that need it, and with them the operation: this server answers an operation that has an error with no data, as Hasura does.

## Security

- **Where requests go** is your configuration and nothing else. No part of a query reaches the URL. Redirects are not followed. A URL that points to a private address is accepted, since an internal service is a normal thing to configure.
- **Who may use a remote**: an administrator and the roles you list. Other roles' schemas do not have the fields at all. It is all or nothing: a listed role can use every query and mutation of the remote.
- **On a server with no permission document** there is one schema for everybody, so everybody can *see* a remote's fields in introspection. Using one is still refused, before anything is sent, unless the caller is known as an administrator or as a listed role. `public()` lifts that.
- **What a remote is told about the caller**: nothing. No client header and no session variable is forwarded, so the remote sees every request as this server's, with the headers you configured. If the remote decides anything by who is asking, it cannot do so here; give the remote only to roles that may see all of it.
- **Limits**: the timeout and the size limit above.
- **Logs and errors** never hold a URL or a header's value. What a remote says in its own `errors` is passed to the client as it is.
- **The remote's schema** is checked before it is used: every name has to be a GraphQL name, everything referred to has to exist, and nothing may be declared twice.

## Mutations

A remote mutation is not part of the database transaction. If an operation writes to your tables and calls a remote, and something fails after the remote answered, your rows are rolled back and what the remote did stays done. If the database write came first, its transaction, and the locks it holds, stay open while the remote answers, so keep the timeout of such a remote short.

A mutation field selected twice under one name in one operation is refused, because it would be run twice.

## Not supported

- Subscriptions. A remote's subscription root is left out.
- Remote relationships, in either direction.
- Part of a remote for a role (Hasura's SDL in `add_remote_schema_permissions`), and presets. An inherited role has to be listed itself.
- Forwarding client headers or session variables, and passing on `Set-Cookie`.
- Renaming single types or fields (`mapping`, `field_names`).
- Reading remote schemas from Hasura metadata, and reloading one without a restart.
- Sending several root fields of one remote in one request. Each is a request of its own, except under a namespace, which is one request.
- File uploads, and directives other than `@include` and `@skip`, which are not sent on.

And some things async-graphql, which serves the schema, cannot express:

- A null inside a list of objects, enums or lists fails the field. One inside a list of scalars is fine.
- A fragment on a union (`fragment F on SearchResult`) is refused. Fragments on its members are fine.
- A field of an interface that its objects narrow to different types is left off the interface. It is still on the objects.
- A variable of type `Float` given a number with a fraction is refused by the server before it gets here. A number written in the query is fine.

## Tests

```bash
docker run --rm -d --name postrust-remote-test -p 55497:5432 -e POSTGRES_PASSWORD=postgres postgres:16-alpine
DATABASE_URL=postgres://postgres:postgres@localhost:55497/postgres \
  cargo test --package postrust-remote-schema -- --include-ignored
```

Most need no database. The remotes are servers the tests start themselves.
