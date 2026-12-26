//! Tidying up after uploads nobody finished and files that were deleted.
//!
//! Both halves go by rows, never by listing the store. Every object is noted
//! in `postrust.storage_objects` before it can exist, and its row stays until
//! the object has been deleted, so a server that dies in between leaves work
//! for the next pass and not an object nobody knows of.

use crate::s3::S3;
use crate::store;
use sqlx::PgPool;
use std::time::Duration;
use tracing::{error, info, warn};

/// Rows taken by one statement.
const BATCH: i64 = 100;

/// Between two batches, for whoever else is using the database.
const PAUSE: Duration = Duration::from_millis(100);

/// How long a server has to delete the objects it took. If it dies, another
/// takes them after this.
const LEASE_SECS: f64 = 10.0 * 60.0;

/// What one pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Swept {
    /// Rows of `storage.files` deleted because their upload was never
    /// completed.
    pub files: u64,
    /// Objects deleted from the store, whether or not they were still there.
    pub objects: u64,
    /// Objects the store would not delete. They are tried again later.
    pub failed: u64,
}

pub(crate) async fn run(pool: PgPool, s3: S3, abandoned: Duration, every: Duration) {
    let mut ticks = tokio::time::interval(every);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        if pool.is_closed() {
            return;
        }
        match pass(&pool, &s3, abandoned).await {
            Ok(swept) if swept.failed > 0 => warn!(
                "Storage: {} objects could not be deleted, and will be tried again",
                swept.failed
            ),
            Ok(swept) if swept != Swept::default() => info!(
                "Storage: deleted {} unfinished files and {} objects",
                swept.files, swept.objects
            ),
            Ok(_) => {}
            Err(e) => error!("Storage: could not look for what to tidy up: {e}"),
        }
    }
}

pub(crate) async fn pass(pool: &PgPool, s3: &S3, abandoned: Duration) -> sqlx::Result<Swept> {
    let mut swept = Swept::default();
    // First the rows, which gives their objects to the second half.
    loop {
        // Only one that says it is not uploaded, and has nothing stored: a row
        // that says it is, with nothing here to show for it, may have come
        // from another system.
        let deleted = sqlx::query(
            "DELETE FROM storage.files WHERE id IN (
                 SELECT f.id FROM storage.files f
                 WHERE NOT f.is_uploaded
                   AND f.created_at < now() - make_interval(secs => $1)
                   AND NOT EXISTS (SELECT FROM postrust.storage_objects o
                                   WHERE o.file_id = f.id AND o.kind = 'stored')
                 LIMIT $2 FOR UPDATE SKIP LOCKED)",
        )
        .bind(abandoned.as_secs_f64())
        .bind(BATCH)
        .execute(pool)
        .await?
        .rows_affected();
        swept.files += deleted;
        if deleted < BATCH as u64 {
            break;
        }
        tokio::time::sleep(PAUSE).await;
    }
    loop {
        let keys: Vec<String> = sqlx::query_scalar(
            "UPDATE postrust.storage_objects
             SET condemned_until = now() + make_interval(secs => $1)
             WHERE object_key IN (
                 SELECT object_key FROM postrust.storage_objects
                 WHERE (delete_after < now() OR file_id IS NULL AND delete_after IS NULL)
                   AND (condemned_until IS NULL OR condemned_until < now())
                 LIMIT $2 FOR UPDATE SKIP LOCKED)
             RETURNING object_key",
        )
        .bind(LEASE_SECS)
        .bind(BATCH)
        .fetch_all(pool)
        .await?;
        for key in &keys {
            match s3.delete(key).await {
                Ok(()) => {
                    store::forget(pool, key).await?;
                    swept.objects += 1;
                }
                Err(e) => {
                    warn!("Storage: {e}");
                    swept.failed += 1;
                }
            }
        }
        // A store that refuses one is likely to refuse them all.
        if (keys.len() as i64) < BATCH || swept.failed > 0 {
            break;
        }
        tokio::time::sleep(PAUSE).await;
    }
    Ok(swept)
}
