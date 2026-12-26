//! Deleting rows that are old enough.
//!
//! In batches, each a statement and so a transaction of its own, with a pause
//! in between, so that no lock is held for long.

use sqlx::PgPool;
use std::time::Duration;
use tracing::{debug, error, info};

/// How often old rows are looked for, and so how late one can be deleted.
const EVERY: Duration = Duration::from_secs(10 * 60);

const BATCH: i64 = 1000;

/// Between two batches, for whoever else is using the database.
const PAUSE: Duration = Duration::from_millis(100);

/// A century. Only so that `Duration::MAX`, for "forever", is that and not an
/// error from date arithmetic.
const MAX: Duration = Duration::from_secs(100 * 365 * 24 * 60 * 60);

/// Clean up now and then until the pool is closed or the future is dropped.
pub(crate) async fn run(pool: PgPool, keep: Duration) {
    let keep = keep.min(MAX).as_secs_f64();
    loop {
        match pass(&pool, keep).await {
            Ok(0) => debug!("No old rows to delete from the audit log"),
            Ok(deleted) => info!(deleted, "Deleted old rows from the audit log"),
            Err(sqlx::Error::PoolClosed) => return,
            Err(e) => error!("Could not delete old rows from the audit log: {e}"),
        }
        tokio::time::sleep(EVERY).await;
    }
}

async fn pass(pool: &PgPool, keep: f64) -> Result<u64, sqlx::Error> {
    let mut total = 0;
    loop {
        // Reads `id` and `at` only, which is all the server's role may.
        let deleted = sqlx::query(
            "DELETE FROM postrust.audit_log
             WHERE id = ANY(ARRAY(
                 SELECT id FROM postrust.audit_log
                 WHERE at < now() - make_interval(secs => $1)
                 ORDER BY at
                 LIMIT $2))",
        )
        .bind(keep)
        .bind(BATCH)
        .execute(pool)
        .await?
        .rows_affected();
        total += deleted;
        // None, and not fewer than a batch: another server may be deleting the
        // same rows, and leaves this one short.
        if deleted == 0 {
            return Ok(total);
        }
        tokio::time::sleep(PAUSE).await;
    }
}
