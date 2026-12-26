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
| `send_session_variables` | off | Tell the remote who is asking, see [below](#telling-a-remote-who-is-asking) |
| `forward_client_headers` | off | Send the client's own headers on, see [below](#telling-a-remote-who-is-asking) |
| `timeout` | 60 s | For one request, up to its last byte; at most an hour |
| `max_response_bytes` | 16 MiB | A larger answer is dropped and the field fails |
| `type_prefix`, `type_suffix` | none | Put around the name of each of the remote's types |
| `namespace` | none | One field that holds the remote's root fields |
| `roles` | none | Hasura roles that may use all of the remote, beside an administrator |
| `role_schema` | none | Part of the remote for one role, see [below](#part-of-a-remote-for-a-role) |
| `public` | off | Everyone may use all of it, except a role with a `role_schema` |
| `relationship` | none | A field on the rows of a table, see [below](#relationships-from-your-tables) |
| `type_relationship` | none | Rows of a table on one of the remote's types, see [below](#relationships-to-your-tables). One query for the objects of a selection |
| `remote_relationship` | none | A field of a remote on one of this remote's types, see [below](#relationships-between-remotes) |
| `batch_size` | 100 | Rows or objects of a relationship to this remote looked up in one request, at most |
| `start_without_it` | off | Start even if the remote cannot be introspected |

A remote is introspected once, at start-up. A change to its schema is seen on a restart.

### Names

A remote cannot replace anything of yours. If one of its types or root fields has a name your schema already has, the schema is not built, and the error in the log names the remotes and says to use a prefix or a namespace. A clash in the administrator's schema stops the server from starting; if it first appears on a schema reload (a remote that was away at start-up), the previous schema stays in service and the error is in the log. **Look for the error after adding a remote all the same:** a clash in one role's schema leaves that role with nothing. Two remotes that clash with each other are refused at start-up.

The names are Hasura's. The built-in scalars are never renamed. The root types keep their names whatever the prefix, except under a namespace, where `Query` becomes `billingQuery`. `__typename` gives the name a type has here.

### When a remote is down

By default the server does not start, and the error names the remote. With `start_without_it` it starts without the remote's fields and asks again in the background, after 5 seconds at first and then less and less often, up to every 5 minutes. Once the remote has answered, its fields appear at the next reload of the schema cache (`NOTIFY pgrst, 'reload schema'`, with `db_channel_enabled` on). Nothing triggers that reload for you. On a host with no background work (AWS Lambda) it is not asked again.

A remote that goes down later fails the fields that need it, and with them the operation: this server answers an operation that has an error with no data, as Hasura does.

## Telling a remote who is asking

A remote knows nothing of the caller unless you ask for it, since either of these gives something of your users to whoever runs the remote.

```rust,no_run
# use postrust_remote_schema::RemoteSchema;
RemoteSchema::new("orders", "https://orders.internal/graphql")
    .send_session_variables()   // x-hasura-role, x-hasura-user-id, ...
    .forward_client_headers();  // authorization, cookie, ...
```

Where a name is in more than one place, a configured header wins over a session variable, and that over a client's header. `-` and `_` in a name count as the same here.

**`send_session_variables`** sends each session variable the server verified, `x-hasura-role` always among them, as a header of that name. Hasura does this for every remote.

- What a client puts in an `x-hasura-*` header of its own is never sent on, with or without `forward_client_headers`. It counts only where the server made it part of the session, as it does beside the admin secret.
- The admin secret is never sent. One that you configure for the remote is.
- **A variable that cannot be a header refuses the request**, and nothing is sent: a line break or another control character in it, a space at either end (the remote would drop it and read another value), or a name that no header can have. Left out, it could give the caller *more*, since many services take a request with no user in it for an administrator's. Text that is not ASCII is sent as UTF-8.
- A caller with no Hasura role is sent as its database role. If that is called `admin` the request is refused, because it is no administrator here.
- Names are sent in lower case with `-` for `_`, which is how the server keeps them: `x-hasura-org_id` arrives as `x-hasura-org-id`.

**`forward_client_headers`** sends the headers of the client's request, credentials included, except:

- those about the request itself: `Content-Length`, `Content-MD5`, `User-Agent`, `Host`, `Origin`, `Referer`, `Accept`, `Accept-Encoding`, `Accept-Language`, `Accept-Datetime`, `Cache-Control`, `Connection`, `DNT`, `Content-Type`, which is Hasura's list, and `Content-Encoding` and `Expect`;
- the hop-by-hop headers and `Sec-WebSocket-*`;
- every `x-hasura-*` header, the admin secret included.

As in Hasura, `Host`, `User-Agent` and `Origin` go as `X-Forwarded-Host`, `X-Forwarded-User-Agent` and `X-Forwarded-Origin`, unless the request already has those. A header whose value is not ASCII is dropped by the server before it gets here.

**Over a WebSocket** the client's headers are those of the request that opened the connection, with the text fields of the `connection_init` payload over them: those at its top level, and then those under `headers`. They are the same for every operation on the connection. The session is settled then too.

**The introspection query** at start-up has no caller. It is sent the configured headers and nothing else, so a remote that wants a user or a role to be introspected needs them as configured headers. Those are then sent with every request, in place of the caller's.

## Part of a remote for a role

`role_schema(role, sdl)` is Hasura's `add_remote_schema_permissions`: a GraphQL schema that is a subset of the remote's, in the remote's own names whatever the prefix or namespace here.

```rust,no_run
# use postrust_remote_schema::RemoteSchema;
RemoteSchema::new("billing", "https://billing.example.com/graphql")
    .type_prefix("Billing_")
    .role_schema("customer", r#"
        schema { query: Query }
        type Query {
            invoices(customer: ID! @preset(value: "x-hasura-user-id"), status: Status): [Invoice!]!
        }
        type Invoice { id: ID! due: String }
        enum Status { OPEN PAID }
    "#);
```

The role's schema is made of these types, fields, arguments, input fields and enum values and has no others. The query sent to the remote is written from the same subset. An administrator still has everything.

**Who has what.** A role with a `role_schema` has exactly that, even on a `public` remote. Naming the role in `roles` too, giving it two schemas, or giving one to `admin` is refused at start-up. On a server with **no permission document** there is one schema for everybody and it is the whole one, so a role with a `role_schema` is refused there. The document has to name the role.

**A subset that does not fit** never becomes the whole. One that does not parse, or has a directive that is not supported, always stops the start. One that does not match the remote stops the start too, and the error names the remote, the role and the place. With `start_without_it` that role gets nothing from the remote, an error is logged, and other roles are served. It is looked at again on a restart.

What has to hold:

- Every type, field, argument, input field, enum value, union member and implemented interface is the remote's, with exactly the same type (`ID` for `ID!` is refused).
- Every type referred to is declared, custom scalars included. The built-in ones need not be.
- The query root is there. A mutation root, and a query root not called `Query`, has to be named in a `schema { ... }` block. A `type Mutation` without one, which Hasura passes over, is refused.
- A non-null argument or input field is not left out, even if the remote has a default for it. A nullable one may be.
- A default is the remote's own, or not written. (Hasura does not let it be left out.)
- An object has every field and argument that its interfaces in the subset have, with the same presets. Otherwise one could be used to get around the other.

If the remote answers with something outside the subset, an enum value or an object of another type, the field fails, and the error does not say what it was.

### Presets

`@preset(value: ...)` on an argument takes it from the role and always sends the value.

- A string that starts with `x-hasura-`, in any case, is the caller's session variable, also inside an object or a list. It is turned into the type needed: `Int`, `Float`, `Boolean` (`true` or `false`), an enum value, or text for anything else.
- **A caller without the variable is refused**, before anything is sent, and so is one whose variable is not of the type. It is never sent as null.
- `static: true` makes such a string ordinary text.
- The value is checked at start-up against the types in the role's schema, which has to declare them: an enum value the role does not have cannot be preset, nor come from a session variable. A session variable cannot be a whole list, and a scalar of the remote's own cannot be preset to an object or a list.

`@preset` on a field of an **input object** is refused, though Hasura has it: a client that leaves the object out would leave the preset out too. Preset the whole argument instead. Any directive but `@preset`, `@deprecated` and `@specifiedBy` is refused, since it may be a misspelt `@preset`, and so is `extend`.

The rules were checked against the source of Hasura 2.36 (`RemoteSchema/SchemaCache/Permission.hs`). Stricter than it, on purpose: presets on input objects, the directives and `extend`, the checks between an object and its interfaces, `type Mutation` without a `schema` block, and the errors for an answer outside the subset.

## Relationships from your tables

`relationship` puts one of the remote's root query fields on the rows of a table, with columns of the row for arguments: Hasura's remote relationship from a table to a remote schema.

```rust,no_run
use postrust_remote_schema::{RemoteRelationship, RemoteSchema};
use serde_json::json;

RemoteSchema::new("users", "https://users.example.com/graphql")
    .type_prefix("Users_")
    // orders { customer { name } }, by user(id: <orders.customer_id>)
    .relationship(
        RemoteRelationship::new("public", "orders", "customer", "user")
            .column("id", "customer_id"),
    )
    // By account { invoices(where: {order: {_eq: <orders.id>}}, state: "open") }
    .relationship(
        RemoteRelationship::new("public", "orders", "invoices", "account")
            .then("invoices")
            .template("where", &json!({"order": {"_eq": "$id"}}))
            .value("state", "open"),
    );
```

- The table, its columns and the remote's fields go by their own names, whatever they are called here.
- The field has the remote field's type, under the name it has here, and may be null.
- An argument the relationship gives is not the client's to give. The remote field's other arguments are on the field, as in Hasura. Those of a field passed through with `then` are not, so a required one of these has to be given.
- What is passed through with `then` has to be an object, not a list, an interface or a union.
- **A row in which any of the columns is null is answered null**, and the remote is not asked, as in Hasura.
- A column's value is turned into what the argument takes: a number to text for `ID` and `String`, text to a number for `Int` and `Float`. One that cannot be is an error on the field, before anything is sent.
- A relationship that does not fit the remote stops the start, and the error names it. With `start_without_it` it is left out and an error is logged. **One on a table or column that the server does not have always stops the start**, and so does a name the table already has.

### How many requests

The rows of a list are looked up together: one request to the remote for a relationship field in the query, however many rows there are, also where they are nested in the rows of another table. Rows with the same arguments are asked for once. More than `batch_size` different ones are split over several requests, four at a time.

The rows of a list are resolved side by side in one task, so the lookup is sent when everything else that could still add to it has had its turn, twice, and nothing has. There is no timer and no delay to set. A row that comes later than that goes in a request of its own: it costs a request, and the answer is the same.

Two operations never share a request, not even two of the same user at the same moment, and nothing is kept for the next one.

### Who has it

A role has the field if it may use the remote's root field *and* read the table and every column the relationship is answered from. A caller is checked again for each request, as for a root field, and session variables, client headers and presets are sent in the same way.

A role with a `role_schema` has the relationship as far as that schema goes: its types, its arguments. If the schema has the root field and lacks something else the relationship needs, the role does not have the field. **The same if it has a `@preset` on an argument that the relationship gives.** The preset is what the role is held to, so a column does not take its place, as it does in Hasura. In both cases a warning is logged that names the role, the relationship and the reason.

### When a lookup fails

An error of the remote's that says which row it is about, by its `path`, is an error on that row's field, and the other rows have their answers. An error that does not say, or no usable answer at all, fails the operation. Over HTTP both come to the same for the client: this server answers an operation that has any error with no data, as Hasura does.

### In mutations and live queries

It works in `returning`. The remote is asked while the write's transaction is open, so its locks are held for as long as the remote takes, and **if the lookup fails the write is rolled back**. Select it in a query after the write if that is not what you want.

It works in a live query. The remote is asked for the first answer, and again each time the rows of the table, the columns the relationship is answered from included, are other than they were. A change at the remote alone is not noticed.

## Relationships to your tables

`type_relationship` puts rows of a table on one of the remote's object types, joined where columns of the table equal fields of the object: Hasura's remote relationship from a remote schema to a database.

```rust,no_run
use postrust_remote_schema::{RemoteSchema, RemoteTypeRelationship};

RemoteSchema::new("users", "https://users.example.com/graphql")
    .type_prefix("Users_")
    // user(id: 1) { account { plan } }: at most one row, or null
    .type_relationship(
        RemoteTypeRelationship::object("User", "account", "public", "accounts")
            .on("id", "user_id"),
    )
    // user(id: 1) { orders(where: {total: {_gt: 10}}, limit: 5) { id } }
    .type_relationship(
        RemoteTypeRelationship::array("User", "orders", "public", "orders")
            .on("id", "customer_id"),
    );
```

> **One query is made to the database for the objects the remote answers with, for each such field selected.** A remote's list of 1000 users with `orders` under each is one query, in which each user has its own rows: a `limit` or an `order_by` holds for each. Objects with the same key are read once, and a statement takes a thousand keys, so a longer list is as many statements as it has thousands. Nothing in this crate limits how long a list the remote gives, so ask for a page at a time.

- **Names.** The type and its fields go by the remote's own names, as in Hasura: `User`, and not `Users_User`. The table and its columns go by the database's.
- **The field** has the type of the table's rows. An `array` takes the arguments of the table's own list field (`where`, `order_by`, `limit`, `offset`, `distinct_on`), and what a client gives narrows the join and cannot widen it.
- **It is wherever the type is**: below any root field, in what a mutation of the remote gives back, behind a fragment on a member of an interface or a union, and below a relationship [from a table](#relationships-from-your-tables) or [from a remote](#relationships-between-remotes). All of them may lead into each other.
- **What it joins on is asked of the remote**, whether or not the client selects it, and a client that did not is not told. It is sent as `postrust__join_<field>`. A client that uses that alias for anything but the field itself is refused. The relationship itself, its arguments and what is selected under it are not sent.
- **What it can join on** is a field that is a scalar or an enum, not a list, and that needs no argument. With several, all have to be equal. Values are compared as the column's type, so an `ID` can be joined to an `integer`; one that is not a value of that type fails the operation. So does a list or an object in a scalar of the remote's own.
- **A null in any of them** joins to nothing: null for an `object`, an empty list for an `array`, and the database is not asked.
- **What does not fit the remote stops the start**, and the error names the relationship: a type that is not there or is not an object, a root type, a field that cannot be joined on, or a name the type has a field of. With `start_without_it` it is left out and an error is logged. One to a table or a column that the server does not have always stops the start.

**Who has it.** A role has the field if it has the type *and* may read the table and every column joined on. The rows are read as the caller, under the role's row filter and row limit. A role with a `role_schema` that leaves out a field the relationship joins on does not have it, nor does one with a `@preset` on such a field: which rows there are would tell the role what is in a field it was not given. A warning is logged that names the role, the relationship and the reason.

**In a write.** The rows are read in the write's transaction. In what `insert_orders` returns, `customer { orders }` has the new order in it.

**In a live query** (below a relationship from a table) a change in the joined rows alone is not noticed, as one at the remote is not.

## Relationships between remotes

`remote_relationship` puts a root query field of a remote on one of the object types of another, or of the same one, with fields of the object for arguments: Hasura's remote relationship from a remote schema to a remote schema. It is given to the remote that has the type.

```rust,no_run
use postrust_remote_schema::{RemoteSchema, RemoteSchemas, RemoteToRemoteRelationship};
use serde_json::json;

# fn run() -> anyhow::Result<()> {
let orders = RemoteSchema::new("orders", "https://orders.example.com/graphql")
    // order(id: 1) { customer { name } }, by user(id: <customer_id of the order>) of "users"
    .remote_relationship(
        RemoteToRemoteRelationship::new("Order", "customer", "users", "user")
            .field("id", "customer_id"),
    )
    // By account { invoices(where: {order: {_eq: <id of the order>}}, state: "open") }
    .remote_relationship(
        RemoteToRemoteRelationship::new("Order", "invoices", "users", "account")
            .then("invoices")
            .template("where", &json!({"order": {"_eq": "$id"}}))
            .value("state", "open"),
    );
let users = RemoteSchema::new("users", "https://users.example.com/graphql")
    .type_prefix("Users_");
RemoteSchemas::new([orders, users])?;
# Ok(())
# }
```

It is made of the two others, and what is said of them holds:

- **On the object's side** it is as a [relationship to a table](#relationships-to-your-tables): the type and its fields go by that remote's own names, the field is wherever the type is, what it joins on is asked for as `postrust__join_<field>` and not shown, and it can join on a scalar or an enum that needs no argument.
- **On the side of the remote that answers** it is as a [relationship from a table](#relationships-from-your-tables): the arguments, `then`, the type of the field and the errors. **The objects are looked up together**, as [rows are](#how-many-requests): one request for each relationship field at each level of the query, up to the `batch_size` of the remote that answers.
- **An object in which any of the fields is null is answered null**, and the other remote is not asked, as in Hasura.
- Each remote is sent its own part of the query and no more: neither the relationship nor its arguments, fragments and variables go to the object's remote.

**Who has it.** A role has the field if

- of the object's remote, it has the type and every field joined on, none of them with a `@preset`; and
- of the remote that answers, it has the root field, the rest of the way to the answer, and every argument the relationship gives, none of them with a `@preset`. A preset on any other argument is sent.

Where a role has the type and the root field and lacks something else, a warning is logged that names the role, the relationship and the reason. A caller is checked against the remote that answers in each request, as for its root fields.

**What the other remote is told** is what the same caller's own query to it would tell it: its configured headers, and session variables and client headers if *it* has those turned on. No header that is configured for the object's remote is sent to it.

**Circles.** A type may lead to another that leads back, or to itself. A query goes round as often as it says, with at least one request each time, and nothing in this crate limits how deep a query may be.

**What does not fit stops the start**, and the error names the relationship and the remote it is given to. One to a remote that is not configured is refused by `RemoteSchemas::new`. With `start_without_it` on the remote it is *given to*, one that does not fit is left out and an error is logged. While the remote that answers is away, the field is not there. It comes with that remote's own fields, at a reload; if it then turns out not to fit, that is logged, since the server is running.

## From Hasura metadata

`RemoteSchema::from_hasura_metadata` reads the `remote_schemas` of an exported metadata document (versions 1 to 3, as `serde_json::Value`), or that list alone, permissions and relationships of its types included, and from a whole document the relationships its tables have to them.

```rust,no_run
# use postrust_remote_schema::{RemoteSchema, RemoteSchemas};
# fn run() -> anyhow::Result<()> {
let metadata = serde_json::from_str(&std::fs::read_to_string("metadata.json")?)?;
let read = RemoteSchema::from_hasura_metadata(&metadata)?;
for ignored in &read.ignored {
    eprintln!("{ignored}");
}
let plugin = RemoteSchemas::new(read.remotes)?;
# let _ = plugin;
# Ok(())
# }
```

What would give a caller more than in Hasura, or a client a wrong answer, is an error that names each remote and the key, and nothing is loaded. What could only give less is listed in `ignored`.

| | |
|---|---|
| Read | `name`, `url`, `url_from_env`, `headers`, `timeout_seconds`, `root_fields_namespace`, `type_names.prefix` and `.suffix`, `forward_client_headers`, `permissions` |
| Refused | `type_names.mapping`, `field_names`, a key that is not known |
| Read, of a table | `remote_relationships` with `to_remote_schema` (`remote_schema`, `lhs_fields`, `remote_field`), and the older `remote_schema`, `hasura_fields`, `remote_field` |
| Read, of a remote | `remote_relationships` with `to_source` (`relationship_type`, `source`, `table`, `field_mapping`), or as of a table |
| Ignored and listed | `remote_relationships` of a remote to a source that is not PostgreSQL or not in the document, to a remote that is not in the document, or that cannot be read; of a table, those with `to_source`, on a computed field, on a source that is not PostgreSQL, to a remote that is not in the document, or that cannot be read. An inherited role made of one that has part of a remote |

- **`{{NAME}}`** in the URL or in a header's value stands for an environment variable, as in Hasura. `RemoteSchemas::new` reads it, and fails if it is not set. Hasura takes spaces around the name for part of it, and sends a `{{` that is never closed as it is; here the first do not count and the second is an error. In code, use `from_env` and `header_from_env`: a URL or a value given there is not a template.
- **An inherited role** has in Hasura what the roles it is made of have. Here it has nothing of a remote until it is given a `role_schema`, and `ignored` lists it.
- **Session variables** are sent to every remote read from metadata, as Hasura does: `send_session_variables` is on for each. A remote that is itself a Hasura, reached with its admin secret, is told the caller's role with it and answers as that role.
- **A remote with no `permissions`** is for administrators only. Hasura gives it to every role unless `HASURA_GRAPHQL_ENABLE_REMOTE_SCHEMA_PERMISSIONS` is on, which the metadata does not say. Call `roles` or `public` on it for that.
- **Tables**: those of every PostgreSQL source are taken to be in this server's database. A relationship on or to one that is not stops the start. **With more than one such source, look at what `to_source` leads to**: a table of another database whose name this one has too is read from this one. A document with no `sources` has the source `default` and no other.
- **An array relationship to a table** has its `<name>_aggregate` beside it, as in Hasura, for a role that may aggregate the table. In code it is a relationship of its own, `RemoteTypeRelationship::aggregate`, there only where it is added.
- **An object given in part** by a relationship (`{"where": {"order": {"_eq": "$id"}}}`) is one a client may add to in Hasura. Here the argument is not the client's at all. The relationship is loaded, and this is listed.

`X-Request-Id` goes on with `forward_client_headers` only if the client sent one, where Hasura makes one up.

Stricter than Hasura, on purpose, in what is sent (checked against the source of 2.48.1, `GraphQL/RemoteServer.hs` and `Authentication/Session.hs`): session variables are off for a remote configured in code; one that cannot be a header refuses the request; a client's `x_hasura_...` header is dropped as its `x-hasura-...` is; and the hop-by-hop headers, `Sec-WebSocket-*`, `Content-Encoding` and `Expect` are not forwarded.

Relationships to tables, against the same version (`RemoteSchema/Metadata/RemoteRelationship.hs`, `RQL/DDL/RemoteRelationship.hs`, `GraphQL/Execute/RemoteJoin/`). Different, on purpose or for now:

| | Hasura | Here |
|---|---|---|
| `<name>_aggregate` beside a list | For a role that may aggregate | The same from metadata; in code, where `RemoteTypeRelationship::aggregate` adds it |
| A null in a field joined on, for a list | The field is null | An empty list |
| A role whose schema lacks a field joined on | Has the relationship | Does not |
| A field with arguments, to join on | Refused | Refused if one is required |
| A list or an object field, to join on | Not checked | Refused at start-up |
| A relationship on a root type | Accepted | Refused, since to ask a mutation root for a field is to run it |
| One that does not fit | Left out, as inconsistent metadata | Stops the start, unless `start_without_it` |

Relationships between remotes, against the same version and files. The last five rows of the table above hold for them too, and beside those:

| | Hasura | Here |
|---|---|---|
| Queries | One for all the objects of a relationship | The same, up to `batch_size` in each |
| A role with a preset on an argument it gives | Has it, and the field's value is sent | Does not have it |
| An object or a list given in part | A client may add to it | Not the client's at all |
| A list of several values, an enum value, or a null, given to an argument | Refused | Accepted where it fits the argument |
| A list on the way to the answer | Not checked | Refused at start-up |

## Security

- **Where requests go** is your configuration and nothing else. No part of a query reaches the URL. Redirects are not followed. A URL that points to a private address is accepted, since an internal service is a normal thing to configure, unless `PGRST_OUTBOUND_DENY_PRIVATE` is `true`.
- **Who may use a remote**: an administrator and the roles you list. Other roles' schemas do not have the fields at all. A listed role can use every query and mutation of the remote, and a role with a `role_schema` what is in that.
- **On a server with no permission document** there is one schema for everybody, so everybody can *see* a remote's fields in introspection. Using one is still refused, before anything is sent, unless the caller is known as an administrator or as a listed role. `public()` lifts that.
- **What a remote is told about the caller**: nothing, unless you turn on [`send_session_variables` or `forward_client_headers`](#telling-a-remote-who-is-asking), or it was read from Hasura metadata, or a preset has a session variable in it. Without them the remote sees every request as this server's, so give it only to roles that may see all of it.
- **What a remote may believe.** The `x-hasura-*` headers it gets from here are the verified session or your configuration, never a client's word. That holds only for requests from here: a remote that anyone else can reach needs a secret to tell them apart, as a configured header.
- **Limits**: the timeout and the size limit above.
- **Logs and errors** never hold a URL or a header's value. What a remote says in its own `errors` is passed to the client as it is.
- **The remote's schema** is checked before it is used: every name has to be a GraphQL name, everything referred to has to exist, and nothing may be declared twice.

## Mutations

A remote mutation is not part of the database transaction. If an operation writes to your tables and calls a remote, and something fails after the remote answered, your rows are rolled back and what the remote did stays done. If the database write came first, or the remote is asked for a [relationship](#in-mutations-and-live-queries) in what the write returns, its transaction, and the locks it holds, stay open while the remote answers, so keep the timeout of such a remote short.

A mutation field selected twice under one name in one operation is refused, because it would be run twice.

## Not supported

- Subscriptions. A remote's subscription root is left out.
- A relationship answered from a computed field.
- An inherited role having what its roles have. It has to be listed, or given a `role_schema`, itself.
- `@preset` on a field of an input object.
- Passing on a remote's `Set-Cookie`.
- Renaming single types or fields (`mapping`, `field_names`).
- Reloading a remote's schema without a restart.
- Sending several root fields of one remote in one request. Each is a request of its own, except under a namespace, which is one request, and the rows of a [relationship](#how-many-requests).
- File uploads, and directives other than `@include` and `@skip`, which are not sent on.

And some things async-graphql, which serves the schema, cannot express:

- A null inside a list of objects, enums or lists fails the field. One inside a list of scalars is fine.
- A fragment on a union (`fragment F on SearchResult`) is refused. Fragments on its members are fine.
- A field of an interface that its objects narrow to different types is left off the interface. It is still on the objects.
- A variable of type `Float` given a number with a fraction is refused by the server before it gets here. A number written in the query is fine. The values of a relationship are sent to the remote as variables, so a remote that is a Postrust, or another async-graphql server with the same limit, refuses a fraction from a column for a `Float`.

## Tests

```bash
docker run --rm -d --name postrust-remote-test -p 55497:5432 -e POSTGRES_PASSWORD=postgres postgres:16-alpine
DATABASE_URL=postgres://postgres:postgres@localhost:55497/postgres \
  cargo test --package postrust-remote-schema -- --include-ignored
```

Most need no database. The remotes are servers the tests start themselves.
