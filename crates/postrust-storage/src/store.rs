//! What the server reads and writes as itself.
//!
//! Only after the caller has been let do the thing in question, by
//! [`crate::caller`] or by the token of their own upload.

use crate::file::Limits;
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

/// How long after an upload URL has expired its object is left alone. A PUT
/// that began in time may take as long as this to end, and to be completed.
const GRACE: Duration = Duration::from_secs(60 * 60);

/// How long a copy may be under way before its object counts as left behind.
const COPYING: Duration = Duration::from_secs(60 * 60);

/// A file as the routes answer with it.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub(crate) struct File {
    pub(crate) id: Uuid,
    pub(crate) bucket_id: String,
    pub(crate) name: String,
    pub(crate) size: i64,
    pub(crate) mime_type: String,
    pub(crate) etag: Option<String>,
    pub(crate) is_uploaded: bool,
}

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct Bucket {
    min: i64,
    max: i64,
    pub(crate) enabled: bool,
}

impl Bucket {
    pub(crate) fn limits(&self) -> Limits {
        Limits {
            min: self.min,
            max: self.max,
        }
    }
}

/// The row as it was inserted, which a preset or a default may have had a say
/// in, and its bucket.
pub(crate) async fn inserted(pool: &PgPool, id: Uuid) -> sqlx::Result<Option<(File, Bucket)>> {
    let file: Option<File> = sqlx::query_as(
        "SELECT id, bucket_id, name, size::bigint AS size, mime_type, etag, is_uploaded
         FROM storage.files WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let Some(file) = file else { return Ok(None) };
    let bucket = bucket(pool, &file.bucket_id).await?;
    Ok(bucket.map(|bucket| (file, bucket)))
}

async fn bucket(pool: &PgPool, id: &str) -> sqlx::Result<Option<Bucket>> {
    sqlx::query_as(
        "SELECT min_upload_file_size::bigint AS min, max_upload_file_size::bigint AS max,
                presigned_urls_enabled AS enabled
         FROM storage.buckets WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

/// What proves that whoever completes an upload is who began it. 244 random
/// bits; what is stored is their hash.
pub(crate) fn new_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

fn hashed(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

pub(crate) async fn begin_upload(
    pool: &PgPool,
    file: &File,
    key: &str,
    token: &str,
    expires: Duration,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO postrust.storage_objects
             (object_key, kind, file_id, token_hash, size, mime_type, delete_after)
         VALUES ($1, 'upload', $2, $3, $4, $5, now() + make_interval(secs => $6))",
    )
    .bind(key)
    .bind(file.id)
    .bind(hashed(token))
    .bind(file.size)
    .bind(&file.mime_type)
    .bind((expires + GRACE).as_secs_f64())
    .execute(pool)
    .await?;
    Ok(())
}

/// An upload somebody has the token of.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct Upload {
    pub(crate) object_key: String,
    pub(crate) size: i64,
    pub(crate) mime_type: String,
    pub(crate) bucket_id: String,
    /// Whether it can still be completed.
    pub(crate) open: bool,
    /// Whether it already was.
    pub(crate) done: bool,
}

pub(crate) async fn upload(
    pool: &PgPool,
    file: Uuid,
    token: &str,
) -> sqlx::Result<Option<(Upload, Bucket)>> {
    let upload: Option<Upload> = sqlx::query_as(
        "SELECT o.object_key, o.size, o.mime_type, f.bucket_id,
                o.condemned_until IS NULL AND o.delete_after > now() AS open,
                EXISTS (SELECT FROM postrust.storage_objects s
                        WHERE s.file_id = f.id AND s.kind = 'stored') AS done
         FROM postrust.storage_objects o JOIN storage.files f ON f.id = o.file_id
         WHERE o.kind = 'upload' AND o.file_id = $1 AND o.token_hash = $2",
    )
    .bind(file)
    .bind(hashed(token))
    .fetch_optional(pool)
    .await?;
    let Some(upload) = upload else {
        return Ok(None);
    };
    let bucket = bucket(pool, &upload.bucket_id).await?;
    Ok(bucket.map(|bucket| (upload, bucket)))
}

/// Note an object that is about to be made, so that it is not lost if nothing
/// comes of it.
pub(crate) async fn expect_object(pool: &PgPool, key: &str, mime: &str) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO postrust.storage_objects (object_key, kind, mime_type, delete_after)
         VALUES ($1, 'stored', $2, now() + make_interval(secs => $3))",
    )
    .bind(key)
    .bind(mime)
    .bind(COPYING.as_secs_f64())
    .execute(pool)
    .await?;
    Ok(())
}

/// Make the object at `key` the file's, and the file uploaded.
///
/// `None` if the file has gone, or if it has an object by now. One file has
/// one object, ever: of two that complete it at once, the second finds the
/// first's.
pub(crate) async fn finish(
    pool: &PgPool,
    file: Uuid,
    key: &str,
    size: i64,
    etag: &str,
) -> sqlx::Result<Option<File>> {
    let mut tx = pool.begin().await?;
    // Holds off a second completion, and a delete, until this is over.
    let there: Option<bool> =
        sqlx::query_scalar("SELECT true FROM storage.files WHERE id = $1 FOR UPDATE")
            .bind(file)
            .fetch_optional(&mut *tx)
            .await?;
    if there.is_none() {
        return Ok(None);
    }
    // A statement of its own, after the lock: it sees what the holder before
    // this one committed.
    let given = sqlx::query(
        "UPDATE postrust.storage_objects SET file_id = $1, delete_after = NULL
         WHERE object_key = $2 AND kind = 'stored' AND file_id IS NULL
           AND condemned_until IS NULL
           AND NOT EXISTS (SELECT FROM postrust.storage_objects
                           WHERE file_id = $1 AND kind = 'stored')",
    )
    .bind(file)
    .bind(key)
    .execute(&mut *tx)
    .await?;
    if given.rows_affected() != 1 {
        return Ok(None);
    }
    let done = sqlx::query_as(
        "UPDATE storage.files
         SET is_uploaded = true, size = $2, etag = $3, updated_at = now()
         WHERE id = $1
         RETURNING id, bucket_id, name, size::bigint AS size, mime_type, etag, is_uploaded",
    )
    .bind(file)
    .bind(size)
    .bind(etag)
    .fetch_optional(&mut *tx)
    .await?;
    if done.is_some() {
        tx.commit().await?;
    }
    Ok(done)
}

pub(crate) async fn file(pool: &PgPool, id: Uuid) -> sqlx::Result<Option<File>> {
    Ok(inserted(pool, id).await?.map(|(file, _)| file))
}

/// Take back the row of an upload that was refused.
pub(crate) async fn discard(pool: &PgPool, file: Uuid) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM storage.files WHERE id = $1 AND NOT is_uploaded")
        .bind(file)
        .execute(pool)
        .await?;
    Ok(())
}

/// Where a file is and how it is handed out.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct Download {
    pub(crate) object_key: Option<String>,
    pub(crate) mime_type: Option<String>,
    pub(crate) enabled: bool,
    pub(crate) expiration: i64,
    pub(crate) cache_control: Option<String>,
}

/// Whether a file is uploaded is asked of the server's own table and not of
/// `is_uploaded`, which a role may have been let write.
pub(crate) async fn download(pool: &PgPool, file: Uuid) -> sqlx::Result<Option<Download>> {
    sqlx::query_as(
        "SELECT o.object_key, o.mime_type, b.presigned_urls_enabled AS enabled,
                b.download_expiration::bigint AS expiration, b.cache_control
         FROM storage.files f
         JOIN storage.buckets b ON b.id = f.bucket_id
         LEFT JOIN postrust.storage_objects o ON o.file_id = f.id AND o.kind = 'stored'
         WHERE f.id = $1",
    )
    .bind(file)
    .fetch_optional(pool)
    .await
}

/// The objects of a file, to be asked for before its row goes: afterwards
/// nothing says that they were its.
pub(crate) async fn objects_of(pool: &PgPool, file: Uuid) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar("SELECT object_key FROM postrust.storage_objects WHERE file_id = $1")
        .bind(file)
        .fetch_all(pool)
        .await
}

/// Forget an object that has been deleted.
///
/// Not one that a URL to upload to may still be good for: it could be there
/// again, and is looked for once more when its time is up.
pub(crate) async fn forget(pool: &PgPool, key: &str) -> sqlx::Result<()> {
    sqlx::query(
        "DELETE FROM postrust.storage_objects
         WHERE object_key = $1
           AND (delete_after < now() OR kind = 'stored' AND file_id IS NULL)",
    )
    .bind(key)
    .execute(pool)
    .await?;
    Ok(())
}
