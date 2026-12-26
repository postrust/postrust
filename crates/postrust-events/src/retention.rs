//! Deleting events that were settled long enough ago.
//!
//! Off unless a limit is set. Only events of the triggers this plugin was
//! given are deleted: another server may share the outbox, and its events are
//! not this one's to throw away.
//!
//! A pass deletes in batches, each a statement and so a transaction of its
//! own, with a pause in between. No lock is held for longer than one batch
//! takes, and none waits for a row somebody else has: an event being
//! redelivered at that moment is passed over.

use crate::delivery::Kind;
use crate::metrics;
use sqlx::PgPool;
use std::time::Duration;
use tracing::{debug, error, info};

/// How often old events are looked for, and so how late one can be deleted.
const EVERY: Duration = Duration::from_secs(10 * 60);

/// Events deleted by one statement. Their invocations go with them.
const BATCH: i64 = 1000;

/// Between two batches, for whoever else is using the database.
const PAUSE: Duration = Duration::from_millis(100);

/// The longest limit there is, a century. Only so that `Duration::MAX`, for
/// "forever", is that and not an error from date arithmetic.
const MAX: Duration = Duration::from_secs(100 * 365 * 24 * 60 * 60);

/// How long settled events are kept. `None` is for ever.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Retention {
    pub(crate) delivered: Option<Duration>,
    pub(crate) dead: Option<Duration>,
}

impl Retention {
    pub(crate) fn is_limited(&self) -> bool {
        !self.limits().is_empty()
    }

    /// Each status that has a limit, with its limit in seconds.
    fn limits(&self) -> Vec<(&'static str, f64)> {
        [("delivered", self.delivered), ("dead", self.dead)]
            .into_iter()
            .filter_map(|(status, keep)| Some((status, keep?.min(MAX).as_secs_f64())))
            .collect()
    }
}

/// Clean up now and then until the pool is closed or the future is dropped.
///
/// Each queue is a trigger and what its rows are deliveries of. An event that was
/// cancelled counts as one delivered: there is nothing left to do about it.
pub(crate) async fn run(pool: PgPool, queues: Vec<(Kind, String)>, retention: Retention) {
    let mut limits = retention.limits();
    if limits.is_empty() || queues.is_empty() {
        return;
    }
    let delivered = limits.iter().find(|limit| limit.0 == "delivered").copied();
    limits.extend(delivered.map(|(_, keep)| ("cancelled", keep)));
    loop {
        for (kind, trigger) in &queues {
            for &(status, keep) in &limits {
                match pass(&pool, *kind, trigger, status, keep).await {
                    Ok(0) => debug!(%trigger, status, deleted = 0, "No old events to delete"),
                    Ok(deleted) => info!(%trigger, status, deleted, "Deleted old events"),
                    Err(sqlx::Error::PoolClosed) => return,
                    Err(e) => error!(%trigger, status, "Could not delete old events: {e}"),
                }
            }
        }
        tokio::time::sleep(EVERY).await;
    }
}

/// Delete everything due of one trigger and status, a batch at a time.
async fn pass(
    pool: &PgPool,
    kind: Kind,
    trigger: &str,
    status: &'static str,
    keep: f64,
) -> Result<u64, sqlx::Error> {
    let mut total = 0;
    loop {
        let deleted = sqlx::query(kind.statements().clean)
            .bind(trigger)
            .bind(status)
            .bind(keep)
            .bind(BATCH)
            .execute(pool)
            .await?
            .rows_affected();
        metrics::deleted(kind, trigger, status, deleted);
        total += deleted;
        if deleted < BATCH as u64 {
            return Ok(total);
        }
        tokio::time::sleep(PAUSE).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn nothing_is_deleted_unless_asked_for() {
        assert!(!Retention::default().is_limited());
        assert_eq!(Retention::default().limits(), []);
    }

    #[test]
    fn each_status_has_a_limit_of_its_own() {
        let delivered = Retention {
            delivered: Some(Duration::from_secs(60)),
            dead: None,
        };
        assert_eq!(delivered.limits(), [("delivered", 60.0)]);
        let both = Retention {
            dead: Some(Duration::MAX),
            ..delivered
        };
        assert_eq!(
            both.limits(),
            [("delivered", 60.0), ("dead", MAX.as_secs_f64())]
        );
    }
}
