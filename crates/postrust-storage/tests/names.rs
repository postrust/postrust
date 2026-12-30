//! A table under other names, and an allowlist: both reach the server through
//! the process environment, so they have a file of their own.
//!
//! See `support` for what the environment has to say.

mod support;

use postrust_storage::{GraphqlNames, Storage};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use support::*;

#[tokio::test]
#[ignore = "requires DATABASE_URL and an S3 store"]
async fn a_renamed_table_and_an_allowlist_are_worked_with() {
    let names = GraphqlNames::new("files")
        .insert("insertFiles")
        .delete("deleteFiles")
        .bucket_id("bucketId")
        .mime_type("mimeType");
    let storage = Storage::new(s3()).graphql_names(names).prefix("/files-api");
    let own = json!({"uploaded_by_user_id": {"_eq": "X-Hasura-User-Id"}});
    let allowed: Vec<Value> = storage
        .operations()
        .iter()
        .map(|query| json!({"query": query}))
        .collect();
    let document = json!({
        "tables": {"storage.files": {
            "name": "files",
            "roots": {"insert": "insertFiles", "delete": "deleteFiles"},
            "columns": {"bucket_id": "bucketId", "mime_type": "mimeType"},
            "permissions": {"user": {
                "insert": {"columns": ["id", "bucket_id", "name", "size", "mime_type"],
                           "check": {}, "set": {"uploaded_by_user_id": "X-Hasura-User-Id"}},
                "select": {"columns": "*", "filter": own},
                "delete": {"filter": own},
            }},
        }},
        "allowlist": allowed,
    });
    std::env::set_var("PGRST_GRAPHQL_METADATA", document.to_string());
    std::env::set_var("PGRST_GRAPHQL_ENABLE_ALLOWLIST", "true");
    let database = Database::new().await;
    let app = build(storage).await;
    let who = [token("user", ALICE)];

    // The allowlist is in force.
    let query = json!({"query": "{ files { id } }"});
    let refused = send(&app, "POST", "/v1/graphql", &who, query).await;
    assert_eq!(refused.body["errors"][0]["message"], "query is not allowed");

    let body = json!({"bucket_id": "public", "name": "x", "size": 3, "mime_type": "text/plain"});
    let begun = Begun::of(&send(&app, "POST", "/files-api/files", &who, body).await);
    assert_eq!(begun.put(b"abc").await, 200);
    let path = format!("/files-api/files/{}", begun.id);
    let token = json!({"upload_token": begun.token});
    assert_eq!(
        status(&app, "POST", &format!("{path}/complete"), &who, token).await,
        200
    );
    let other = [support::token("user", BOB)];
    assert_eq!(status(&app, "GET", &path, &other, Value::Null).await, 404);
    assert_eq!(status(&app, "GET", &path, &who, Value::Null).await, 302);
    assert_eq!(status(&app, "DELETE", &path, &who, Value::Null).await, 204);
    assert_eq!(database.files().await, 0);
}
