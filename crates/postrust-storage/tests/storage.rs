//! Files, end to end: the generated SQL in a database, bytes in a real store,
//! and the routes in an application that applies a permission document.
//!
//! See `support` for what the environment has to say.
//!
//! ```text
//! cargo test --package postrust-storage -- --include-ignored
//! ```

mod support;

use axum::Router;
use postrust_server::observe::{admit, observe, Refusal};
use postrust_server::{Builder, Host, Plugin};
use postrust_storage::{sql, Credentials, Storage, S3};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use support::*;

const FILES: &str = "/v1/storage/files";

/// One document for every test here: it reaches `build` through the process
/// environment.
fn permissions() {
    static SET: std::sync::Once = std::sync::Once::new();
    let own = json!({"uploaded_by_user_id": {"_eq": "X-Hasura-User-Id"}});
    let columns = json!(["id", "bucket_id", "name", "size", "mime_type"]);
    let document = json!({"tables": {"storage.files": {"permissions": {
        // Files of their own, and nobody else's.
        "user": {
            "insert": {"columns": columns, "check": {},
                       "set": {"uploaded_by_user_id": "X-Hasura-User-Id"}},
            "select": {"columns": "*", "filter": own},
            "delete": {"filter": own},
        },
        // Every file, to look at.
        "reader": {"select": {"columns": "*", "filter": {}}},
        // May drop files in one place, and see none.
        "dropbox": {"insert": {"columns": ["id", "name", "size", "mime_type"],
                               "check": {}, "set": {"bucket_id": "inbox"}}},
        // Whoever has no credentials.
        "stranger": {"select": {"columns": ["id", "name"],
                                "filter": {"bucket_id": {"_eq": "public"}}}},
    }}}});
    SET.call_once(|| std::env::set_var("PGRST_GRAPHQL_METADATA", document.to_string()));
}

async fn start() -> (Database, Router) {
    permissions();
    let database = Database::new().await;
    let app = build(Storage::new(s3())).await;
    (database, app)
}

/// For a test that sweeps by hand and counts what it swept. A server sweeps by
/// itself when it starts, at a moment of its own, and may get there first; one
/// on a host without background work does not.
async fn start_unswept() -> (Database, Router) {
    permissions();
    let database = Database::new().await;
    let app = build_on(Host::LAMBDA, Storage::new(s3())).await;
    (database, app)
}

fn alice() -> [(&'static str, String); 1] {
    [token("user", ALICE)]
}

fn bob() -> [(&'static str, String); 1] {
    [token("user", BOB)]
}

fn admin() -> [(&'static str, String); 1] {
    [("x-hasura-admin-secret", ADMIN_SECRET.to_string())]
}

#[tokio::test]
#[ignore = "requires DATABASE_URL and an S3 store"]
async fn a_file_is_uploaded_completed_and_downloaded() {
    let (database, app) = start().await;
    let who = alice();
    let name = "../r\u{e9}sum\u{e9}\"; x=\"y.txt";
    let begun = begin(
        &app,
        &who,
        json!({"name": name, "size": 5, "mime_type": "text/plain"}),
    )
    .await;

    let row = database.row(&begun.id).await;
    assert_eq!(row["uploaded_by_user_id"], ALICE);
    assert_eq!(row["bucket_id"], "default");
    assert_eq!(row["is_uploaded"], false);
    // Neither before there are bytes nor before they are complete.
    let get_it = |path: String| {
        let (app, who) = (app.clone(), who.clone());
        async move { send(&app, "GET", &path, &who, Value::Null).await }
    };
    assert_eq!(get_it(begun.path()).await.status, 409);
    assert_eq!(begun.complete(&app, &who).await.status, 409);
    assert_eq!(begun.put(b"hello").await, 200);
    assert_eq!(get_it(begun.path()).await.status, 409);

    let done = begun.complete(&app, &who).await;
    assert_eq!(done.status, 200, "{}", done.body);
    assert_eq!(done.body["is_uploaded"], true);
    assert_eq!(done.body["size"], 5);
    let row = database.row(&begun.id).await;
    assert_eq!(row["is_uploaded"], true);
    assert_eq!(row["etag"], "5d41402abc4b2a76b9719d911017c592");
    // Again, for a client that did not hear.
    let again = begun.complete(&app, &who).await;
    assert_eq!((again.status, again.body), (200, done.body));

    let answer = get_it(begun.path()).await;
    assert_eq!(answer.status, 302);
    assert_eq!(answer.headers["cache-control"], "no-store");
    let url = answer.headers["location"].to_str().unwrap();
    assert!(url.contains("X-Amz-Expires=30&"), "{url}");
    let (status, headers, bytes) = get(url).await;
    assert_eq!((status, &bytes[..]), (200, &b"hello"[..]));
    assert_eq!(headers["content-type"], "text/plain");
    assert_eq!(headers["cache-control"], "max-age=3600");
    assert_eq!(
        headers["content-disposition"],
        "inline; filename=\".._r_sum___ x__y.txt\"; \
         filename*=UTF-8''..%2Fr%C3%A9sum%C3%A9%22%3B%20x%3D%22y.txt"
    );

    let answer = get_it(format!("{}/presignedurl", begun.path())).await;
    assert_eq!(
        (answer.status, &answer.body["expiration"]),
        (200, &json!(30))
    );
    assert_eq!(get(answer.body["url"].as_str().unwrap()).await.2, b"hello");

    // One object, under a key with nothing of the client's in it.
    let kept = keys().await;
    assert_eq!(kept.len(), 1, "{kept:?}");
    let (folder, last) = kept[0].split_once('/').unwrap();
    assert_eq!(folder, "default");
    assert!(uuid::Uuid::parse_str(last).is_ok());
    assert_ne!(last, begun.id);
}

#[tokio::test]
#[ignore = "requires DATABASE_URL and an S3 store"]
async fn a_file_is_out_of_reach_of_a_role_its_row_is_hidden_from() {
    let (database, app) = start().await;
    let file = upload(&app, &alice(), "default", b"hers").await;
    let pending = begin(&app, &alice(), json!({"name": "b", "size": 4})).await;
    assert_eq!(pending.put(b"soon").await, 200);

    let bob = bob();
    for path in [file.path(), format!("{}/presignedurl", file.path())] {
        assert_eq!(status(&app, "GET", &path, &bob, Value::Null).await, 404);
    }
    assert_eq!(
        status(&app, "DELETE", &file.path(), &bob, Value::Null).await,
        404
    );
    // Without the token he cannot finish it, whatever he guesses, and nor can
    // someone who may see the row.
    let own = begin(&app, &bob, json!({"name": "c", "size": 4})).await;
    for who in [&bob, &[token("reader", BOB)]] {
        for token in ["", "0", own.token.as_str()] {
            let path = format!("{}/complete", pending.path());
            let body = json!({"upload_token": token});
            assert_eq!(status(&app, "POST", &path, who, body).await, 404);
        }
    }
    assert_eq!(database.row(&pending.id).await["is_uploaded"], false);

    // Seeing is not deleting.
    let reader = [token("reader", BOB)];
    assert_eq!(fetch(&app, &reader, &file).await.2, b"hers");
    let refused = send(&app, "DELETE", &file.path(), &reader, Value::Null).await;
    assert_eq!(refused.status, 403, "{}", refused.body);
    let refused = send(
        &app,
        "POST",
        FILES,
        &reader,
        json!({"name": "x", "size": 1}),
    )
    .await;
    assert_eq!(refused.status, 403, "{}", refused.body);

    // A role the document does not name has nothing.
    let nobody = [token("nobody", ALICE)];
    assert_eq!(
        status(&app, "GET", &file.path(), &nobody, Value::Null).await,
        403
    );
    assert_eq!(fetch(&app, &alice(), &file).await.2, b"hers");
    assert_eq!(pending.complete(&app, &alice()).await.status, 200);
}

#[tokio::test]
#[ignore = "requires DATABASE_URL and an S3 store"]
async fn a_client_cannot_say_more_than_the_file() {
    let (database, app) = start().await;
    let who = alice();
    for body in [
        json!({"name": "x", "size": 1, "uploaded_by_user_id": BOB}),
        json!({"name": "x", "size": 1, "id": BOB}),
        json!({"name": "x", "size": 1, "is_uploaded": true}),
        json!({"name": "x", "size": 1, "key": "default/other"}),
        json!({"name": "x", "size": 1, "bucket_id": "../default"}),
        json!({"name": "x", "size": 1, "bucket_id": "_uploads"}),
        json!({"name": "x", "size": 1, "bucket_id": "no-such-bucket"}),
        json!({"name": "x\ny", "size": 1}),
        json!({"name": "x", "size": 1, "mime_type": "text/plain\r\nx: y"}),
        json!({"name": "x", "size": "1; DROP"}),
        json!({"size": 1}),
        json!([]),
    ] {
        let answer = send(&app, "POST", FILES, &who, body.clone()).await;
        assert!(
            matches!(answer.status, 400 | 422),
            "{body}: {} {}",
            answer.status,
            answer.body
        );
    }
    assert_eq!(database.files().await, 0);
}

#[tokio::test]
#[ignore = "requires DATABASE_URL and an S3 store"]
async fn a_role_that_only_inserts_can_upload_where_its_preset_says() {
    let (database, app) = start().await;
    let who = [token("dropbox", ALICE)];
    // Naming a bucket is not its to do.
    let named = json!({"name": "x", "size": 3, "bucket_id": "default"});
    assert_eq!(status(&app, "POST", FILES, &who, named).await, 403);

    let begun = begin(&app, &who, json!({"name": "x", "size": 3})).await;
    assert_eq!(begun.put(b"abc").await, 200);
    let done = begun.complete(&app, &who).await;
    assert_eq!(done.status, 200, "{}", done.body);
    assert_eq!(database.row(&begun.id).await["bucket_id"], "inbox");
    assert!(keys().await[0].starts_with("inbox/"));
    // The limit is that of the bucket it went to, which the client did not name.
    let big = json!({"name": "x", "size": 1001});
    assert_eq!(status(&app, "POST", FILES, &who, big).await, 413);

    let answer = send(&app, "GET", &begun.path(), &who, Value::Null).await;
    assert_eq!(answer.status, 403, "{}", answer.body);
}

#[tokio::test]
#[ignore = "requires DATABASE_URL and an S3 store"]
async fn strangers_have_what_their_role_has() {
    let (_database, app) = start().await;
    let open = upload(&app, &alice(), "public", b"open").await;
    let hers = upload(&app, &alice(), "default", b"hers").await;

    assert_eq!(fetch(&app, &[], &open).await.2, b"open");
    assert_eq!(
        status(&app, "GET", &hers.path(), &[], Value::Null).await,
        404
    );
    assert_eq!(
        status(&app, "DELETE", &open.path(), &[], Value::Null).await,
        403
    );
    let body = json!({"name": "x", "size": 1, "bucket_id": "public"});
    assert_eq!(status(&app, "POST", FILES, &[], body.clone()).await, 403);

    // Credentials that are wrong are refused, and not read as none; and a
    // header is not an identity.
    for wrong in [
        ("authorization", "Bearer not.a.token".to_string()),
        ("x-hasura-admin-secret", "a guess".to_string()),
    ] {
        let who = [wrong, ("x-hasura-role", "admin".to_string())];
        assert_eq!(
            status(&app, "GET", &open.path(), &who, Value::Null).await,
            401
        );
        assert_eq!(status(&app, "POST", FILES, &who, body.clone()).await, 401);
    }
    let claimed = [
        ("x-hasura-role", "user".to_string()),
        ("x-hasura-user-id", ALICE.to_string()),
    ];
    assert_eq!(
        status(&app, "GET", &hers.path(), &claimed, Value::Null).await,
        404
    );
}

#[tokio::test]
#[ignore = "requires DATABASE_URL and an S3 store"]
async fn the_admin_secret_opens_every_file_and_no_limit() {
    let (_database, app) = start().await;
    let hers = upload(&app, &alice(), "default", b"hers").await;
    assert_eq!(fetch(&app, &admin(), &hers).await.2, b"hers");

    // As somebody else, it is somebody else.
    let mut as_bob = admin().to_vec();
    as_bob.push(("x-hasura-role", "user".into()));
    as_bob.push(("x-hasura-user-id", BOB.into()));
    assert_eq!(
        status(&app, "GET", &hers.path(), &as_bob, Value::Null).await,
        404
    );

    let body = json!({"name": "x", "size": 1001, "bucket_id": "public"});
    assert_eq!(status(&app, "POST", FILES, &admin(), body).await, 413);
    upload(&app, &admin(), "public", b"admin's").await;
    assert_eq!(
        status(&app, "DELETE", &hers.path(), &admin(), Value::Null).await,
        204
    );
}

#[tokio::test]
#[ignore = "requires DATABASE_URL and an S3 store"]
async fn a_buckets_rules_are_applied_when_an_upload_begins() {
    let (database, app) = start().await;
    let who = alice();
    for (bucket, size, expected) in [
        ("public", 1001, (413, "file-too-large")),
        ("public", 0, (400, "file-too-small")),
        ("default", 50_000_001, (413, "file-too-large")),
        ("closed", 1, (403, "presigned-urls-disabled")),
    ] {
        let body = json!({"name": "x", "size": size, "bucket_id": bucket});
        let answer = send(&app, "POST", FILES, &who, body).await;
        let code = answer.body["code"].as_str().unwrap();
        assert_eq!((answer.status, code), expected, "{bucket} {size}");
    }
    // None of them left a row, or an object expected.
    assert_eq!(database.files().await, 0);
    let expected = "SELECT count(*) FROM postrust.storage_objects";
    assert_eq!(database.count(expected).await, 0);

    // A bucket closed later is closed to what is already in it.
    let file = upload(&app, &who, "public", b"open").await;
    database
        .run("UPDATE storage.buckets SET presigned_urls_enabled = false")
        .await;
    assert_eq!(
        status(&app, "GET", &file.path(), &who, Value::Null).await,
        403
    );
}

#[tokio::test]
#[ignore = "requires DATABASE_URL and an S3 store"]
async fn a_put_that_is_not_what_was_promised_comes_to_nothing() {
    let (database, app) = start().await;
    let who = alice();
    let body = json!({"name": "x", "size": 3, "mime_type": "text/plain"});

    // The store refuses it, the size and the type being signed.
    let begun = begin(&app, &who, body.clone()).await;
    assert_eq!(begun.put(b"too long").await, 403);
    assert_eq!(begun.put_as(b"abc", "text/html").await, 403);
    assert_eq!(begun.complete(&app, &who).await.status, 409);

    // A store that did not: the same, seen from here, as a promise that was
    // for another size than what arrived.
    assert_eq!(begun.put(b"abc").await, 200);
    database
        .run("UPDATE postrust.storage_objects SET size = 2")
        .await;
    let refused = begun.complete(&app, &who).await;
    assert_eq!(refused.status, 422, "{}", refused.body);
    assert_eq!(refused.body["code"], "size-mismatch");
    assert_eq!(database.row(&begun.id).await, Value::Null);
    assert_eq!(keys().await, Vec::<String>::new());
    assert_eq!(begun.complete(&app, &who).await.status, 404);

    // A limit lowered while it was under way.
    let begun = begin(&app, &who, body).await;
    assert_eq!(begun.put(b"abc").await, 200);
    database
        .run("UPDATE storage.buckets SET max_upload_file_size = 2")
        .await;
    assert_eq!(begun.complete(&app, &who).await.status, 413);
    assert_eq!(database.files().await, 0);
}

#[tokio::test]
#[ignore = "requires DATABASE_URL and an S3 store"]
async fn an_upload_url_cannot_change_a_file_that_is_complete() {
    let (database, app) = start_unswept().await;
    let storage = Storage::new(s3());
    let who = alice();
    let file = upload(&app, &who, "default", b"first").await;
    // The URL is still good, and what it writes is not the file.
    assert_eq!(file.put(b"other").await, 200);
    assert_eq!(fetch(&app, &who, &file).await.2, b"first");
    // Nor does completing it once more make it so.
    assert_eq!(file.complete(&app, &who).await.status, 200);
    assert_eq!(fetch(&app, &who, &file).await.2, b"first");

    // It is cleared away once the URL has expired, and not before, since it
    // could be written again.
    assert_eq!(storage.sweep(&database.pool).await.unwrap().objects, 0);
    assert_eq!(keys().await.len(), 2);
    database.age("2 hours").await;
    assert_eq!(storage.sweep(&database.pool).await.unwrap().objects, 1);
    assert_eq!(keys().await.len(), 1);
    assert_eq!(fetch(&app, &who, &file).await.2, b"first");
}

#[tokio::test]
#[ignore = "requires DATABASE_URL and an S3 store"]
async fn completing_twice_at_once_makes_one_file() {
    let (database, app) = start().await;
    let who = alice();
    let begun = begin(&app, &who, json!({"name": "x", "size": 3})).await;
    assert_eq!(begun.put(b"abc").await, 200);
    let answers = tokio::join!(
        begun.complete(&app, &who),
        begun.complete(&app, &who),
        begun.complete(&app, &who),
    );
    let statuses = [answers.0.status, answers.1.status, answers.2.status];
    // One that came after the upload was cleared away may be told to look
    // again; none is told it failed for good.
    assert!(statuses.contains(&200), "{statuses:?}");
    assert!(
        statuses.iter().all(|s| matches!(s, 200 | 409)),
        "{statuses:?}"
    );
    assert_eq!(begun.complete(&app, &who).await.status, 200);
    let stored = "SELECT count(*) FROM postrust.storage_objects WHERE kind = 'stored'";
    assert_eq!(database.count(stored).await, 1);
    assert_eq!(fetch(&app, &who, &begun).await.2, b"abc");
    assert_eq!(keys().await.len(), 1);
}

#[tokio::test]
#[ignore = "requires DATABASE_URL and an S3 store"]
async fn deleting_takes_the_row_and_the_object() {
    let (database, app) = start().await;
    let who = alice();
    let file = upload(&app, &who, "default", b"gone").await;
    let (url, status_before, _) = fetch(&app, &who, &file).await;
    assert_eq!(status_before, 200);

    assert_eq!(
        status(&app, "DELETE", &file.path(), &who, Value::Null).await,
        204
    );
    assert_eq!(database.row(&file.id).await, Value::Null);
    assert_eq!(keys().await, Vec::<String>::new());
    // A URL given out before is no use either.
    assert_eq!(get(&url).await.0, 404);
    assert_eq!(
        status(&app, "DELETE", &file.path(), &who, Value::Null).await,
        404
    );
    assert_eq!(
        status(&app, "GET", &file.path(), &who, Value::Null).await,
        404
    );
    assert_eq!(file.complete(&app, &who).await.status, 404);
}

#[tokio::test]
#[ignore = "requires DATABASE_URL and an S3 store"]
async fn an_object_whose_row_went_another_way_is_swept() {
    let (database, app) = start_unswept().await;
    let storage = Storage::new(s3());
    let who = alice();
    let file = upload(&app, &who, "default", b"gone").await;
    let kept = upload(&app, &who, "default", b"kept").await;
    let query = format!(
        "mutation {{ delete_storage_files(where: {{id: {{_eq: \"{}\"}}}}) {{ affected_rows }} }}",
        file.id
    );
    let answer = send(&app, "POST", "/v1/graphql", &who, json!({"query": query})).await;
    assert_eq!(
        answer.body["data"]["delete_storage_files"]["affected_rows"], 1,
        "{}",
        answer.body
    );
    assert_eq!(keys().await.len(), 2);

    // A row that takes the id, and says what it likes, does not get the file.
    database
        .run(&format!(
            "INSERT INTO storage.files (id, name, size, mime_type, is_uploaded, uploaded_by_user_id)
             VALUES ('{}', 'x', 4, 'text/plain', true, '{BOB}')",
            file.id
        ))
        .await;
    assert_eq!(
        status(&app, "GET", &file.path(), &bob(), Value::Null).await,
        409
    );

    // A store that cannot be reached: it stays on the list, and is not taken
    // by another pass while this one may still be at it.
    let down = S3::new(bucket(), Credentials::new("a", "b"))
        .unwrap()
        .endpoint("http://127.0.0.1:1")
        .unwrap();
    let swept = Storage::new(down).sweep(&database.pool).await.unwrap();
    assert_eq!((swept.objects, swept.failed), (0, 1));
    assert_eq!(storage.sweep(&database.pool).await.unwrap().objects, 0);
    database.age("11 minutes").await;
    assert_eq!(storage.sweep(&database.pool).await.unwrap().objects, 1);
    assert_eq!(keys().await.len(), 1);
    assert_eq!(fetch(&app, &who, &kept).await.2, b"kept");
}

#[tokio::test]
#[ignore = "requires DATABASE_URL and an S3 store"]
async fn an_upload_nobody_finished_is_swept() {
    let (database, app) = start_unswept().await;
    let storage = Storage::new(s3());
    let who = alice();
    let done = upload(&app, &who, "default", b"done").await;
    let half = begin(&app, &who, json!({"name": "half", "size": 4})).await;
    assert_eq!(half.put(b"half").await, 200);
    // From another system, by the look of it: not this one's to throw away.
    database
        .run(
            "INSERT INTO storage.files (name, size, mime_type, is_uploaded)
             VALUES ('theirs', 1, 'text/plain', true)",
        )
        .await;
    let none = storage.sweep(&database.pool).await.unwrap();
    assert_eq!((none.files, none.objects), (0, 0));

    database.age("25 hours").await;
    let fresh = begin(&app, &who, json!({"name": "fresh", "size": 4})).await;
    // The plugin's own task, which looks when it starts.
    let _sweeping = build(Storage::new(s3())).await;
    for _ in 0..200 {
        if database.files().await == 3 && keys().await.len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(database.row(&half.id).await, Value::Null);
    assert_eq!(database.files().await, 3);
    assert_eq!(keys().await.len(), 1);
    assert_eq!(half.complete(&app, &who).await.status, 404);
    assert_eq!(fetch(&app, &who, &done).await.2, b"done");
    assert_eq!(fresh.put(b"more").await, 200);
    assert_eq!(fresh.complete(&app, &who).await.status, 200);
}

#[tokio::test]
#[ignore = "requires DATABASE_URL and an S3 store"]
async fn what_has_expired_or_is_no_id_is_refused() {
    let (database, app) = start().await;
    let who = alice();
    for id in [
        "x",
        "1",
        "..%2F..%2Fetc",
        "%00",
        "00000000-0000-0000-0000-000000000000",
        "aaaaaaaa-0000-4000-8000-00000000000'",
    ] {
        let path = format!("{FILES}/{id}");
        let token = json!({"upload_token": "x"});
        for (method, path, body) in [
            ("GET", path.clone(), Value::Null),
            ("GET", format!("{path}/presignedurl"), Value::Null),
            ("DELETE", path.clone(), Value::Null),
            ("POST", format!("{path}/complete"), token),
        ] {
            assert_eq!(
                status(&app, method, &path, &who, body).await,
                404,
                "{method} {path}"
            );
        }
    }

    // An upload whose time is up.
    let late = begin(&app, &who, json!({"name": "x", "size": 3})).await;
    assert_eq!(late.put(b"abc").await, 200);
    database.age("2 hours").await;
    assert_eq!(late.complete(&app, &who).await.status, 410);

    // The URLs, once theirs is.
    database
        .run("UPDATE storage.buckets SET download_expiration = 1")
        .await;
    let file = upload(&app, &who, "default", b"brief").await;
    let (url, at_once, _) = fetch(&app, &who, &file).await;
    assert_eq!(at_once, 200);
    let quick = build(Storage::new(s3()).upload_expires(Duration::from_secs(1))).await;
    let begun = begin(&quick, &who, json!({"name": "x", "size": 3})).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(get(&url).await.0, 403);
    assert_eq!(begun.put(b"abc").await, 403);
}

/// A plugin with a layer that counts and may refuse, on either side of the
/// storage plugin's.
struct Watcher(&'static str, Arc<AtomicUsize>, Option<&'static str>);

impl Plugin for Watcher {
    fn name(&self) -> &'static str {
        self.0
    }
    fn layer(&self, router: Router) -> Router {
        let (seen, refused) = (Arc::clone(&self.1), self.2);
        router.layer(axum::middleware::map_request(
            move |mut request: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                async move {
                    observe(request.extensions_mut(), move |operation| {
                        assert_eq!(operation.fields, ["insert_storage_files"]);
                        seen.fetch_add(1, Ordering::SeqCst);
                    });
                    admit(request.extensions_mut(), move |operation| {
                        let who = operation.identity.as_ref();
                        let user = who.and_then(|who| who.user_id.as_deref());
                        match refused.is_some() && user == refused {
                            true => Err(Refusal::new(429, "slow down").code("too-many")),
                            false => Ok(()),
                        }
                    });
                    request
                }
            },
        ))
    }
}

#[tokio::test]
#[ignore = "requires DATABASE_URL and an S3 store"]
async fn other_plugins_see_and_stop_what_is_done_to_the_row() {
    permissions();
    let _database = Database::new().await;
    let (inner, outer) = (Arc::<AtomicUsize>::default(), Arc::<AtomicUsize>::default());
    let app = Builder::new(config(), Host::SERVER)
        .plugin(Watcher("inner", Arc::clone(&inner), None))
        .plugin(Storage::new(s3()))
        .plugin(Watcher("outer", Arc::clone(&outer), Some(BOB)))
        .build()
        .await
        .unwrap()
        .router;
    let body = json!({"name": "x", "size": 3});
    begin(&app, &alice(), body.clone()).await;
    let seen = || (inner.load(Ordering::SeqCst), outer.load(Ordering::SeqCst));
    // Once each, on whichever side they are.
    assert_eq!(seen(), (1, 1));
    let refused = send(&app, "POST", FILES, &bob(), body).await;
    assert_eq!(
        (refused.status, refused.body["code"].as_str()),
        (403, Some("too-many"))
    );
}

#[tokio::test]
#[ignore = "requires DATABASE_URL and an S3 store"]
async fn row_level_security_holds_rest_to_the_same_rows() {
    let (database, app) = start().await;
    let hers = upload(&app, &alice(), "default", b"hers").await;
    let mut rest = bob().to_vec();
    rest.push(("accept-profile", "storage".into()));
    rest.push(("content-profile", "storage".into()));
    // What the README warns of: the document's filter is not REST's.
    let listed = send(&app, "GET", "/api/files", &rest, Value::Null).await;
    assert_eq!(listed.body.as_array().map(Vec::len), Some(1));

    // And what it says to do about it, from the README itself.
    let readme = include_str!("../README.md");
    let policy = readme
        .split("```sql")
        .find(|block| block.contains("ENABLE ROW LEVEL SECURITY"))
        .and_then(|block| block.split("```").next())
        .unwrap()
        .replace("authenticator", "storage_server")
        .replace("app_user", "storage_user");
    database.run(&policy).await;
    let listed = send(&app, "GET", "/api/files", &rest, Value::Null).await;
    assert_eq!(listed.body, json!([]));
    let path = format!("/api/files?id=eq.{}", hers.id);
    send(&app, "DELETE", &path, &rest, Value::Null).await;

    // The admin secret alone runs as the anonymous database role, which no
    // policy lets see anything.
    assert_eq!(
        status(&app, "GET", &hers.path(), &admin(), Value::Null).await,
        404
    );

    // The routes go on as they were, the server's own part included.
    assert_eq!(fetch(&app, &alice(), &hers).await.2, b"hers");
    assert_eq!(
        status(&app, "GET", &hers.path(), &bob(), Value::Null).await,
        404
    );
    let another = upload(&app, &alice(), "default", b"more").await;
    assert_eq!(
        status(&app, "DELETE", &another.path(), &alice(), Value::Null).await,
        204
    );
}

#[tokio::test]
#[ignore = "requires DATABASE_URL and an S3 store"]
async fn a_server_that_could_not_work_does_not_start() {
    permissions();
    let refusal = |config| async move {
        let builder = Builder::new(config, Host::SERVER).plugin(Storage::new(s3()));
        match builder.build().await {
            Ok(_) => panic!("built, and should have been refused"),
            Err(e) => e.to_string(),
        }
    };
    let database = Database::bare().await;
    let only_public = || {
        let mut config = config();
        config.db_schemas = vec!["public".to_string()];
        config
    };
    let said = refusal(only_public()).await;
    assert!(
        said.contains("does not serve the schema \"storage\""),
        "{said}"
    );

    database.run("CREATE SCHEMA storage").await;
    let said = refusal(config()).await;
    assert!(said.contains("install_sql"), "{said}");

    database.run(&sql::install_sql()).await;
    let said = refusal(config()).await;
    assert!(said.contains("grant_sql(\"storage_server\")"), "{said}");

    database
        .run(&sql::grant_sql("storage_server").unwrap())
        .await;
    database
        .run("REVOKE UPDATE (etag) ON storage.files FROM storage_server")
        .await;
    let said = refusal(config()).await;
    assert!(said.contains("may not complete an upload"), "{said}");

    let mut open = config();
    open.db_schemas.push("postrust".to_string());
    let said = refusal(open).await;
    assert!(said.contains("serves the schema \"postrust\""), "{said}");
}
