//! What the integration tests stand on: a database, a bucket of the store,
//! and an application built with the plugin.
//!
//! Needs `DATABASE_URL`, naming a superuser, and an S3-compatible store:
//!
//! | | |
//! |---|---|
//! | `STORAGE_TEST_S3_ENDPOINT` | `http://localhost:9000` |
//! | `STORAGE_TEST_S3_ACCESS_KEY`, `STORAGE_TEST_S3_SECRET_KEY` | of a user who may create buckets |
#![allow(dead_code)] // Each test binary uses its own part of it.

use axum::body::Body;
use axum::http::{HeaderMap, Request};
use axum::Router;
use hmac::{Hmac, KeyInit, Mac};
use jsonwebtoken::{encode, EncodingKey, Header};
use postrust_core::AppConfig;
use postrust_server::{Builder, Host};
use postrust_storage::{sql, Credentials, Storage, S3};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, PgPool};
use tower::ServiceExt;

pub const ADMIN_SECRET: &str = "the-admin-secret";
pub const JWT_SECRET: &str = "a secret of at least thirty-two characters";
pub const ALICE: &str = "aaaaaaaa-0000-4000-8000-000000000001";
pub const BOB: &str = "bbbbbbbb-0000-4000-8000-000000000002";

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

pub fn endpoint() -> String {
    env("STORAGE_TEST_S3_ENDPOINT")
}

/// Its own bucket for each run, so that nothing left by another is counted.
pub fn bucket() -> &'static str {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| format!("storage-test-{}", uuid::Uuid::new_v4().simple()))
}

pub fn s3() -> S3 {
    let keys = Credentials::new(
        env("STORAGE_TEST_S3_ACCESS_KEY"),
        env("STORAGE_TEST_S3_SECRET_KEY"),
    );
    S3::new(bucket(), keys)
        .unwrap()
        .endpoint(&endpoint())
        .unwrap()
}

/// The store as its administrator, by a signer of its own: header
/// authentication, where the plugin signs query strings.
pub async fn store(method: &str, path: &str, query: &str) -> (u16, String) {
    let url = url::Url::parse(&endpoint()).unwrap();
    let host = match url.port() {
        Some(port) => format!("{}:{port}", url.host_str().unwrap()),
        None => url.host_str().unwrap().to_string(),
    };
    let now = chrono::Utc::now();
    let date = now.format("%Y%m%d").to_string();
    let stamp = now.format("%Y%m%dT%H%M%SZ").to_string();
    let empty = hex::encode(Sha256::digest(b""));
    let signed = "host;x-amz-content-sha256;x-amz-date";
    let canonical = format!(
        "{method}\n{path}\n{query}\nhost:{host}\nx-amz-content-sha256:{empty}\n\
         x-amz-date:{stamp}\n\n{signed}\n{empty}"
    );
    let scope = format!("{date}/us-east-1/s3/aws4_request");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
        hex::encode(Sha256::digest(canonical.as_bytes()))
    );
    let mut key = format!("AWS4{}", env("STORAGE_TEST_S3_SECRET_KEY")).into_bytes();
    for part in [&date, "us-east-1", "s3", "aws4_request", &to_sign] {
        let mut mac = Hmac::<Sha256>::new_from_slice(&key).unwrap();
        mac.update(part.as_bytes());
        key = mac.finalize().into_bytes().to_vec();
    }
    let response = reqwest::Client::new()
        .request(
            method.parse().unwrap(),
            format!("{}://{host}{path}?{query}", url.scheme()),
        )
        .header("x-amz-date", stamp)
        .header("x-amz-content-sha256", empty)
        .header(
            "authorization",
            format!(
                "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={}",
                env("STORAGE_TEST_S3_ACCESS_KEY"),
                hex::encode(key)
            ),
        )
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, response.text().await.unwrap())
}

/// The keys of every object in the bucket.
pub async fn keys() -> Vec<String> {
    let (status, xml) = store("GET", &format!("/{}", bucket()), "list-type=2").await;
    assert_eq!(status, 200, "{xml}");
    xml.split("<Key>")
        .skip(1)
        .map(|rest| rest.split("</Key>").next().unwrap().to_string())
        .collect()
}

/// The database, for one test at a time: there is one table of files in it.
pub struct Database {
    pub pool: PgPool,
    _used: tokio::sync::MutexGuard<'static, ()>,
}

impl Database {
    /// With none of the plugin's tables, an empty bucket, and the roles.
    pub async fn bare() -> Self {
        static USED: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let used = USED.lock().await;
        let made = store("PUT", &format!("/{}", bucket()), "").await;
        assert!(matches!(made.0, 200 | 409), "{made:?}");
        for key in keys().await {
            store("DELETE", &format!("/{}/{key}", bucket()), "").await;
        }
        let pool = PgPool::connect(&env("DATABASE_URL")).await.unwrap();
        let database = Database { pool, _used: used };
        database
            .run(
                "DO $$ BEGIN
                     IF to_regrole('storage_server') IS NULL THEN
                         CREATE ROLE storage_anon NOLOGIN;
                         CREATE ROLE storage_user NOLOGIN;
                         CREATE ROLE storage_server LOGIN NOINHERIT PASSWORD 'server';
                         GRANT storage_anon, storage_user TO storage_server;
                     END IF;
                 END $$;
                 DROP TABLE IF EXISTS postrust.storage_objects;
                 DROP SCHEMA IF EXISTS storage CASCADE;",
            )
            .await;
        database
    }

    pub async fn new() -> Self {
        let database = Self::bare().await;
        // Twice, since it says it can be.
        database.run(&sql::install_sql()).await;
        database.run(&sql::install_sql()).await;
        database
            .run(&sql::grant_sql("storage_server").unwrap())
            .await;
        for role in ["storage_anon", "storage_user"] {
            database.run(&sql::grant_caller_sql(role).unwrap()).await;
        }
        database
            .run(
                "INSERT INTO storage.buckets (id, max_upload_file_size, presigned_urls_enabled)
                 VALUES ('public', 1000, true), ('inbox', 1000, true), ('closed', 1000, false);",
            )
            .await;
        database
    }

    pub async fn run(&self, sql: &str) {
        sqlx::raw_sql(AssertSqlSafe(sql.to_string()))
            .execute(&self.pool)
            .await
            .unwrap();
    }

    /// One number.
    pub async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(AssertSqlSafe(sql.to_string()))
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    pub async fn files(&self) -> i64 {
        self.count("SELECT count(*) FROM storage.files").await
    }

    pub async fn row(&self, id: &str) -> Value {
        sqlx::query_scalar("SELECT to_jsonb(f) FROM storage.files f WHERE id = $1::uuid")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .unwrap()
            .unwrap_or(Value::Null)
    }

    /// As if everything had happened this long ago.
    pub async fn age(&self, interval: &str) {
        self.run(&format!(
            "UPDATE storage.files SET created_at = created_at - interval '{interval}';
             UPDATE postrust.storage_objects SET
                 delete_after = delete_after - interval '{interval}',
                 condemned_until = condemned_until - interval '{interval}';"
        ))
        .await;
    }
}

pub fn config() -> AppConfig {
    let mut url = url::Url::parse(&env("DATABASE_URL")).unwrap();
    url.set_username("storage_server").unwrap();
    url.set_password(Some("server")).unwrap();
    let mut config = AppConfig::default();
    config.db_uri = url.to_string();
    config.db_pool_size = 5;
    config.db_schemas = vec!["public".to_string(), "storage".to_string()];
    config.db_anon_role = Some("storage_anon".to_string());
    config.jwt_secret = Some(JWT_SECRET.to_string());
    config.hasura_admin_secret = Some(ADMIN_SECRET.to_string());
    config.hasura_unauthorized_role = Some("stranger".to_string());
    config
}

pub async fn build(storage: Storage) -> Router {
    build_on(Host::SERVER, storage).await
}

pub async fn build_on(host: Host, storage: Storage) -> Router {
    Builder::new(config(), host)
        .plugin(storage)
        .build()
        .await
        .unwrap()
        .router
}

/// `Authorization` for a user in a Hasura role.
pub fn token(role: &str, user: &str) -> (&'static str, String) {
    let claims = json!({
        "role": "storage_user", "exp": 4_000_000_000_u64,
        "https://hasura.io/jwt/claims": {
            "x-hasura-default-role": role,
            "x-hasura-allowed-roles": [role],
            "x-hasura-user-id": user,
        },
    });
    let key = EncodingKey::from_secret(JWT_SECRET.as_bytes());
    let token = encode(&Header::default(), &claims, &key).unwrap();
    ("authorization", format!("Bearer {token}"))
}

pub type Who<'a> = &'a [(&'static str, String)];

pub struct Answer {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Value,
}

pub async fn send(app: &Router, method: &str, path: &str, who: Who<'_>, body: Value) -> Answer {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    for (name, value) in who {
        request = request.header(*name, value);
    }
    let body = match body {
        Value::Null => Body::empty(),
        body => Body::from(body.to_string()),
    };
    let response = app
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    Answer {
        status: parts.status.as_u16(),
        headers: parts.headers,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

pub async fn status(app: &Router, method: &str, path: &str, who: Who<'_>, body: Value) -> u16 {
    send(app, method, path, who, body).await.status
}

/// An upload that was begun.
pub struct Begun {
    pub id: String,
    pub url: String,
    pub mime: String,
    pub token: String,
}

impl Begun {
    pub fn of(answer: &Answer) -> Self {
        assert_eq!(answer.status, 201, "{}", answer.body);
        let text = |pointer: &str| {
            let found = answer.body.pointer(pointer).and_then(Value::as_str);
            found.unwrap_or_else(|| panic!("no {pointer}")).to_string()
        };
        Begun {
            id: text("/file/id"),
            url: text("/upload/url"),
            mime: text("/upload/headers/content-type"),
            token: text("/upload_token"),
        }
    }

    pub fn path(&self) -> String {
        format!("/v1/storage/files/{}", self.id)
    }

    /// PUT these bytes, as this type, to the URL.
    pub async fn put_as(&self, bytes: &'static [u8], mime: &str) -> u16 {
        reqwest::Client::new()
            .put(&self.url)
            .header("content-type", mime)
            .body(bytes)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    pub async fn put(&self, bytes: &'static [u8]) -> u16 {
        self.put_as(bytes, &self.mime).await
    }

    pub async fn complete(&self, app: &Router, who: Who<'_>) -> Answer {
        let path = format!("{}/complete", self.path());
        let body = json!({"upload_token": self.token});
        send(app, "POST", &path, who, body).await
    }
}

pub async fn begin(app: &Router, who: Who<'_>, body: Value) -> Begun {
    Begun::of(&send(app, "POST", "/v1/storage/files", who, body).await)
}

/// A whole upload of text.
pub async fn upload(app: &Router, who: Who<'_>, bucket: &str, bytes: &'static [u8]) -> Begun {
    let body = json!({"bucket_id": bucket, "name": "a.txt", "size": bytes.len(),
                      "mime_type": "text/plain"});
    let begun = begin(app, who, body).await;
    assert_eq!(begun.put(bytes).await, 200);
    let done = begun.complete(app, who).await;
    assert_eq!(done.status, 200, "{}", done.body);
    begun
}

/// The URL of a download, and what is at it.
pub async fn fetch(app: &Router, who: Who<'_>, file: &Begun) -> (String, u16, Vec<u8>) {
    let answer = send(app, "GET", &file.path(), who, Value::Null).await;
    assert_eq!(answer.status, 302, "{}", answer.body);
    let url = answer.headers["location"].to_str().unwrap().to_string();
    let (status, _, bytes) = get(&url).await;
    (url, status, bytes)
}

pub async fn get(url: &str) -> (u16, HeaderMap, Vec<u8>) {
    let response = reqwest::get(url).await.unwrap();
    let (status, headers) = (response.status().as_u16(), response.headers().clone());
    (status, headers, response.bytes().await.unwrap().to_vec())
}
