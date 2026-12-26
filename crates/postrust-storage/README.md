# postrust-storage

File storage for [Postrust](https://postrust.org/): the bytes in an S3-compatible bucket (AWS S3, MinIO, Cloudflare R2), and who may upload, download and delete decided by the permissions of a table. It does what the core of Nhost Storage (hasura-storage) does; see [What is not here](#what-is-not-here).

It is a plugin for [`postrust-server`](../postrust-server), added to a binary of your own. It is not published yet.

A file is a row of `storage.files`. A caller may

- **upload** if their role may insert the row,
- **download** if it may select the row,
- **delete** if it may delete the row,

by the same permission document, row filters, column presets, grants and row-level security as everything else at `/v1/graphql`.

**Bytes never pass through the server.** It hands out URLs that are good for a short time, and the client sends to and reads from the object store itself.

## Setting it up

### 1. Generate the SQL

The server never creates tables. This crate generates the SQL, and you apply it as a migration, as another role than the server's:

```rust,no_run
use postrust_storage::sql;

fn main() -> anyhow::Result<()> {
    println!("BEGIN;");
    println!("{}", sql::install_sql());
    // The role in PGRST_DB_URI.
    println!("{}", sql::grant_sql("authenticator")?);
    // Each database role callers run as.
    println!("{}", sql::grant_caller_sql("app_user")?);
    println!("COMMIT;");
    Ok(())
}
```

It makes `storage.buckets` and `storage.files`, which are modelled on hasura-storage's, and `postrust.storage_objects`, which is the server's own.

### 2. Serve the schema

Add `storage` to `PGRST_DB_SCHEMAS`, and do not add `postrust`. The server does not start otherwise. Keep your own schema first: the first one's tables have no prefix in GraphQL, and the plugin expects this one to be called `storage_files`. If it is called something else, say so with `Storage::graphql_names`.

**This serves the table over REST too, where a permission document does not apply.** Read [REST and row-level security](#rest-and-row-level-security) before going on.

### 3. Give the permissions

In the document at `PGRST_GRAPHQL_METADATA`, for users who have files of their own and nobody else's:

```json
{"tables": {"storage.files": {"permissions": {
  "user": {
    "insert": {
      "columns": ["id", "bucket_id", "name", "size", "mime_type"],
      "check": {},
      "set": {"uploaded_by_user_id": "X-Hasura-User-Id"}
    },
    "select": {
      "columns": ["id", "bucket_id", "name", "size", "mime_type", "is_uploaded", "created_at"],
      "filter": {"uploaded_by_user_id": {"_eq": "X-Hasura-User-Id"}}
    },
    "delete": {
      "filter": {"uploaded_by_user_id": {"_eq": "X-Hasura-User-Id"}}
    }
  }
}}}}
```

| To | A role needs |
|---|---|
| upload | `insert` with the columns `id`, `name`, `size` and `mime_type`, and `bucket_id` if clients may choose one. No `select` |
| download | `select` with the columns `id` and `name` |
| delete | `delete`, and `select` with the column `id`, which the row is found by |

The `id` is made by the server; the column has to be listed because it is part of the insert. **Do not list `etag`, `is_uploaded` or `uploaded_by_user_id`**: they are the server's and the preset's. A `bucket_id` in `set` keeps a role to one bucket, and a client that names one is then refused.

`uploaded_by_user_id` is a `uuid`, as in hasura-storage. If your user ids are something else, change the type; nothing here depends on it.

Without a permission document everyone has what the database's grants and policies give them, here as at `/v1/graphql`.

### 4. Add the plugin

```rust,no_run
use postrust_server::{Builder, Host};
use postrust_storage::{Storage, S3};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = postrust_core::AppConfig::try_from_env()?;
    let app = Builder::new(config, Host::SERVER)
        .plugin(Storage::new(S3::from_env()?))
        .build()
        .await?;

    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await?;
    axum::serve(listener, app.router).await?;
    Ok(())
}
```

| `S3::from_env` reads | |
|---|---|
| `S3_BUCKET` | Required |
| `S3_ACCESS_KEY` and `S3_SECRET_KEY`, or `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN` | Required. The first pair wins |
| `S3_REGION`, `AWS_REGION`, `AWS_DEFAULT_REGION` | `us-east-1` unless set. R2 wants `auto` |
| `S3_ENDPOINT`, `AWS_ENDPOINT_URL_S3`, `AWS_ENDPOINT_URL` | AWS unless set |
| `S3_PUBLIC_ENDPOINT` | Where clients reach the store, if not at the endpoint: the server may know it as `http://minio:9000` and browsers as `https://files.example.com` |
| `S3_PATH_STYLE` | `/bucket/key` and not `bucket.host/key`. On with an endpoint, off for AWS |

| `Storage` setting | Default | |
|---|---|---|
| `prefix` | `/v1/storage` | |
| `graphql_names` | `storage_files` and the columns' own names | |
| `upload_expires` | 15 minutes | How long a client has to begin its PUT. It has an hour more to end it and to complete the upload |
| `abandoned_after` | 24 hours | When the row of an upload nobody completed is deleted |
| `sweep_every` | 10 minutes | |

If the server enforces an allowlist, list the three documents of `Storage::operations()` in it.

### 5. Set up the bucket

- **Keep it private.** The URLs are the only way in.
- The credentials need `s3:GetObject`, `s3:PutObject` and `s3:DeleteObject` on `bucket/*`, and `s3:ListBucket` on the bucket: without that AWS answers 403 and not 404 for an object that is not there, and an upload completed too early is reported as a failure of the store.
- **For browsers, a CORS rule** that allows `PUT` and `GET` from your origins, with the header `content-type`.
- Recommended: a lifecycle rule that expires what is under `_uploads/` after a day or more. It catches what the sweeper cannot, a PUT that took hours to end.

## The routes

| | |
|---|---|
| `POST /files` | Begin an upload |
| `POST /files/{id}/complete` | Finish it |
| `GET /files/{id}` | 302 to the file |
| `GET /files/{id}/presignedurl` | `{"url", "expiration"}`, the seconds it is good for |
| `DELETE /files/{id}` | 204 |

Callers are whoever they are at `/v1/graphql`: the same tokens, the admin secret, `x-hasura-role`, the auth hook, the role for strangers.

### Uploading

```bash
curl -X POST localhost:3000/v1/storage/files \
  -H "Authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{"name": "cat.png", "size": 48213, "mime_type": "image/png"}'
```

```json
{
  "file": {"id": "0b9f...", "bucket_id": "default", "name": "cat.png", "size": 48213,
           "mime_type": "image/png", "etag": null, "is_uploaded": false},
  "upload": {"method": "PUT", "url": "https://...", "expiration": 900,
             "headers": {"content-type": "image/png", "content-length": "48213"}},
  "upload_token": "5f0c..."
}
```

`bucket_id` may be given, and is otherwise the role's preset or `default`. Then send the bytes to `upload.url` with those headers (a browser sets `content-length` itself), and say that it is done:

```bash
curl -X PUT "$URL" -H 'content-type: image/png' --data-binary @cat.png
curl -X POST localhost:3000/v1/storage/files/$ID/complete \
  -H 'content-type: application/json' -d '{"upload_token": "5f0c..."}'
```

**Whoever has the `upload_token` may complete the upload, and nobody else.** It is not a permission question: a role may be let add files and see none, and then there is nothing to ask. Completing twice is answered like the first time, for as long as the upload is remembered.

Completing copies the object, in the store, to where it will stay. So a file takes a moment longer for being large, and there is a limit of 5 GiB, which is S3's for one PUT and for one copy.

### Downloading

`GET /files/{id}` works as a link. For `fetch` with an `Authorization` header use `/presignedurl` and then fetch that URL without the header: S3 refuses a request that has both, and not every client drops the header on a redirect.

The store answers with the bucket's `cache_control`, and with a `Content-Disposition` that has the file's name. It is `inline` for images, video, audio, PDF and plain text. Everything else, HTML and SVG among it, is `attachment`, so that an uploaded page does not run in a browser.

### When it is refused

`{"code": "...", "message": "..."}`:

| | |
|---|---|
| 400 | The request makes no sense, `file-too-small`, or there is no such bucket |
| 401 | Credentials that are wrong, or missing where there is no role for strangers |
| 403 | The role may not do this at all, the permission document does not name it, another plugin refused the operation, or `presigned-urls-disabled` |
| 404 | No such file, **or none the caller may see** |
| 409 | `not-uploaded`: there is a row and no file yet. `upload-changed`: try again |
| 410 | `upload-expired` |
| 413 | `file-too-large` |
| 422 | `size-mismatch`: what was sent is not what was promised. The row and the object are gone |
| 502 | `store-failed`. The server's log says more |

## Buckets

A row of `storage.buckets` is a set of rules and the first part of a key, not a bucket of the object store.

| Column | Default | |
|---|---|---|
| `id` | | Letters, digits, `-` and `_` |
| `min_upload_file_size`, `max_upload_file_size` | 1, 50,000,000 | Bytes, inclusive |
| `presigned_urls_enabled` | `true` | Off, nothing can be uploaded or downloaded, there being no other way here |
| `download_expiration` | 30 | Seconds a download URL is good for |
| `cache_control` | `max-age=3600` | |

They hold for everyone, the holder of the admin secret included. Permissions on `storage.buckets` have no bearing on files.

## Deleting, and what is left behind

`DELETE /files/{id}` deletes the row, as the caller, and then the object. If the second fails the answer is still 204: nobody can reach the file any more, and the sweeper deletes the object later. The other order could leave a file that is listed and cannot be read.

The sweeper looks every ten minutes for

- **rows whose upload was never completed**, after `abandoned_after`;
- **objects no row is left for**, however the row went: here, over GraphQL or REST, by SQL, or with its bucket;
- what was sent to an upload URL and is no longer needed, once the URL has expired.

It goes by `postrust.storage_objects`, where an object is noted before it can exist, and never lists the bucket. An object that got there some other way is not found. Several servers can sweep at once. On AWS Lambda nothing runs in the background; call `Storage::sweep` from something scheduled.

A URL that was given out goes on working until it expires, or the object is deleted, whatever happens to the caller's permissions. Keep `download_expiration` short.

## Security

- **Permissions are asked about, not re-implemented.** Row filters, presets and checks of a permission document are applied by the GraphQL layer. PostgreSQL does not know of them, so SQL run "as the caller" would ignore them. Each route therefore sends `/v1/graphql` an operation in the process with the caller's own headers, and goes on only if that succeeds. Layers of other plugins apply to that operation: an audit log has it, and a gate on it can refuse it. One added *before* this plugin sees two requests, the client's and that one.
- **Only the server says where a file is**, in `postrust.storage_objects`. Callers have no rights on it. A row of `storage.files` with a made-up `id` or with `is_uploaded` set leads nowhere.
- **Keys are random** and have nothing of the client's in them. The name is bounded, has no control characters, and is encoded in the one header it is used in.
- **An upload URL is for one object, one size and one type**, all of which are signed. The size is looked at again before the file is complete, for stores that do not enforce it.
- **A completed file cannot be changed.** The upload URL writes to a place of its own, and the file is a copy no client ever had a URL to write to.
- **Nothing in a request decides where the server connects.** The endpoint and the bucket are configuration, and redirects are not followed. With `PGRST_OUTBOUND_DENY_PRIVATE=true` the server refuses an endpoint at a private address, `http://minio:9000` included. `S3_PUBLIC_ENDPOINT` is not checked, since the server does not connect to it.
- **Credentials are not logged**, nor shown by `Debug` or in errors. URLs are not logged either: one is as good as a key until it expires. `upload_token` is stored as a hash.
- **Types are what the client says they are.** A file called `image/png` may be anything. Scan files yourself if others will open them.
- **Serve files from a domain of their own**, not from your application's.
- There is no limit on how many uploads a role may begin, or on how much a user may store.

### REST and row-level security

**The row filters of a permission document apply to GraphQL and to the routes here, not to REST.** With the grants above a caller can, over REST, list and delete every row, and add rows in anybody's name. That is names and sizes and never the bytes, but a deleted row takes its file with it. The server warns about this when it starts.

If callers can reach REST, have the database apply the rule too:

```sql
ALTER TABLE storage.files ENABLE ROW LEVEL SECURITY;

-- The server completes uploads and tidies up, in files of everybody.
CREATE POLICY storage_server ON storage.files TO authenticator
    USING (true) WITH CHECK (true);

-- The same rule as in the permission document.
CREATE POLICY storage_own ON storage.files TO app_user
    USING (uploaded_by_user_id = (current_setting('request.jwt.claims', true)::jsonb
        #>> '{https://hasura.io/jwt/claims,x-hasura-user-id}')::uuid);
```

This holds for GraphQL as well, on top of its permissions, so a role that sees more files needs a policy that says so -- and so does the admin secret, whose requests run as the anonymous database role unless a token says otherwise.

Without the first policy the server does not see the rows it inserted, and every upload fails.

## What is not here

Of what Nhost Storage has:

- **Bytes through the server**: multipart uploads, several files in one request, streamed and ranged downloads, conditional requests. The object store does ranges and `ETag` itself, at the URL.
- **Image transformations** (`?w=`, `?h=`, `?q=`, `?f=`).
- **Replacing a file** in place (`PUT /files/{id}`). Upload another and delete the first.
- **Antivirus** and the `virus` table.
- **The `metadata` column**, and choosing the `id` of a file.
- **The admin's upkeep routes** (`/ops/list-orphans`, `/ops/delete-broken-metadata` and so on). The sweeper does the two that arise here.
- **Its client library.** The routes are not the same, so `nhost-js` does not work with this.

And of what an object store can do: uploads in parts, and so files over 5 GiB; credentials that renew themselves (instance roles, SSO); server-side encryption with keys of yours; more than one bucket of the store.

## Tests

```bash
DATABASE_URL=postgres://postgres:postgres@localhost:5432/postrust_test \
STORAGE_TEST_S3_ENDPOINT=http://localhost:9000 \
STORAGE_TEST_S3_ACCESS_KEY=... STORAGE_TEST_S3_SECRET_KEY=... \
  cargo test -p postrust-storage -- --include-ignored --test-threads=1
```

`DATABASE_URL` must name a superuser. **The tests drop the schema `storage`** and make roles and a bucket that they leave behind, so give them a database and a store of their own.
