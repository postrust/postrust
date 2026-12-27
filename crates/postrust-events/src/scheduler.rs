//! Scheduled deliveries: writing down when they are due, and claiming them
//! then. How one is delivered is in `delivery`, shared with captured events.
//!
//! # One delivery per slot
//!
//! Every server works out the next occurrences of its cron triggers and inserts
//! them into `postrust.scheduled_event`, where `(trigger_name, scheduled_time)`
//! is unique. However many servers do so, and however often, a slot is one row,
//! and the row is claimed like an event is: by one worker at a time, until it
//! is settled. A settled row stays, so the slot is not inserted again.
//!
//! The time is the database's, in every comparison: servers whose clocks
//! disagree still agree on which slots there are and on when one is due.
//!
//! # A schedule that changed
//!
//! A row remembers the schedule it was written for, and a server delivers only
//! those of the schedule it has. Rows of another one it deletes, being what is
//! left of a configuration that was replaced, with an exception: while a new
//! version is rolled out, servers with either schedule run side by side and
//! would delete each other's. So nothing is deleted that is due within
//! [`GRACE`], which is several times [`EVERY`]: what one server deletes another
//! that still wants it has put back by then. A slot in both schedules is one
//! row, and belongs to whichever server looked last.
//!
//! A row that was attempted is finished under the configuration there is.

use crate::config::{ConfigError, Header, RetryPolicy};
use crate::delivery::{self, Claimed, Endpoint, Kind, Queue, Target, LEASE_SLACK};
use crate::outbound;
use crate::payload::Occurrence;
use crate::schedule::{self, too_late, CronTrigger, Schedule, ScheduledEvent, ONE_OFF};
use chrono::{DateTime, TimeDelta, Utc};
use postrust_server::outbound::Client;
use serde_json::{json, Value};
use sqlx::{PgExecutor, PgPool};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tracing::{debug, error};
use uuid::Uuid;

/// How often the coming occurrences are written down.
const EVERY: Duration = Duration::from_secs(60);

/// And how soon again when that failed.
const AGAIN: Duration = Duration::from_secs(5);

/// How close to its time, before or after, an occurrence of another schedule
/// is left alone. See the module documentation.
const GRACE: TimeDelta = TimeDelta::minutes(5);

/// The first half of the advisory lock held while one trigger's occurrences
/// are written, so that servers doing so at once take turns rather than
/// deadlock. The second is the trigger's name, hashed.
const LOCK: i32 = 0x5072_7363;

/// Runs the cron triggers and one-off events. Cheap to clone.
#[derive(Clone)]
pub(crate) struct Scheduler {
    client: Client,
    cron: Vec<Arc<CronQueue>>,
    one_off: Option<Arc<OneOffQueue>>,
}

/// The occurrences of one cron trigger.
struct CronQueue {
    trigger: CronTrigger,
    schedule: Schedule,
    target: Arc<Target>,
}

/// Every one-off event.
struct OneOffQueue {
    /// The environment variables an event may name.
    variables: BTreeSet<String>,
}

impl Scheduler {
    /// `one_off` is the variables one-off events may name, or `None` to leave
    /// such events alone. The variables of `triggers` are read now.
    pub(crate) fn new(
        triggers: &[CronTrigger],
        one_off: Option<BTreeSet<String>>,
    ) -> Result<Self, ConfigError> {
        schedule::validate(triggers)?;
        let cron = triggers
            .iter()
            .map(|trigger| {
                Ok(Arc::new(CronQueue {
                    schedule: Schedule::parse(&trigger.name, &trigger.schedule)?,
                    target: Arc::new(Target::resolve(trigger, |name| std::env::var(name).ok())?),
                    trigger: trigger.clone(),
                }))
            })
            .collect::<Result<_, _>>()?;
        Ok(Scheduler {
            client: outbound::client()?,
            cron,
            one_off: one_off.map(|variables| Arc::new(OneOffQueue { variables })),
        })
    }

    /// Whether to refuse webhooks at addresses that are not public.
    pub(crate) fn deny_private(&self, deny: bool) {
        self.client.deny_private(deny);
    }

    /// Refuse a cron trigger whose webhook's host is an address deliveries may
    /// not go to.
    pub(crate) fn check(&self) -> Result<(), ConfigError> {
        self.cron
            .iter()
            .try_for_each(|queue| queue.target.check(&queue.trigger.name, &self.client))
    }

    /// Deliver one-off events too, which may name `variables`.
    pub(crate) fn deliver_one_off(&mut self, variables: BTreeSet<String>) {
        self.one_off = Some(Arc::new(OneOffQueue { variables }));
    }

    /// Deliver what is due until the pool is closed or the future is dropped.
    pub(crate) async fn run(self, pool: PgPool) {
        // Nothing announces what is due: the queues are looked at every few
        // seconds, as they are for a retry.
        let wake = Arc::new(Notify::new());
        // Aborts what it holds when it is dropped, so the loops end with this.
        let mut loops = JoinSet::new();
        for queue in &self.cron {
            loops.spawn(delivery::deliver_all(
                pool.clone(),
                self.client.clone(),
                Arc::clone(queue),
                Arc::clone(&wake),
            ));
        }
        if let Some(queue) = self.one_off {
            loops.spawn(delivery::deliver_all(
                pool.clone(),
                self.client.clone(),
                queue,
                Arc::clone(&wake),
            ));
        }
        if !self.cron.is_empty() {
            loops.spawn(plan_all(pool.clone(), self.cron));
        }
        while let Some(ended) = loops.join_next().await {
            if let Err(e) = ended {
                error!("A schedule stopped running: {e}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Writing occurrences down.
// ---------------------------------------------------------------------------

async fn plan_all(pool: PgPool, triggers: Vec<Arc<CronQueue>>) {
    loop {
        let mut wait = EVERY;
        for trigger in &triggers {
            match plan(&pool, &trigger.trigger.name, &trigger.schedule).await {
                Ok(planned) => {
                    debug!(trigger = %trigger.trigger.name, planned, "Occurrences written down")
                }
                Err(sqlx::Error::PoolClosed) => return,
                Err(e) => {
                    error!(
                        trigger = %trigger.trigger.name,
                        "Could not write down when a cron trigger is due: {e}"
                    );
                    wait = AGAIN;
                }
            }
        }
        tokio::time::sleep(wait).await;
    }
}

/// Have the coming occurrences of `trigger` in the table, and none of a
/// schedule it no longer has. How many were not there yet.
///
/// Only occurrences still to come are inserted. One that passed while no
/// server ran is there if it was among those written down before, and is not
/// made up for otherwise; as in Hasura, whose buffer is as long.
async fn plan(pool: &PgPool, trigger: &str, schedule: &Schedule) -> Result<u64, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext($2))")
        .bind(LOCK)
        .bind(trigger)
        .execute(&mut *tx)
        .await?;
    // By the clock and not `now()`, which stood still while the lock was
    // awaited.
    let now: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *tx)
        .await?;
    let slots = schedule.upcoming(now - GRACE, now);
    let coming: Vec<_> = slots.iter().copied().filter(|&at| at > now).collect();

    let planned = sqlx::query(
        "INSERT INTO postrust.scheduled_event
             (trigger_name, schedule, scheduled_time, next_retry_at)
         SELECT $1, $2, slot, slot
         FROM unnest($3::timestamptz[]) AS slot
         ON CONFLICT (trigger_name, scheduled_time) DO NOTHING",
    )
    .bind(trigger)
    .bind(schedule.as_str())
    .bind(coming)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    // A slot this schedule shares with the one before it. One that has just
    // passed too: the server that wrote it down may be gone.
    sqlx::query(
        "UPDATE postrust.scheduled_event
         SET schedule = $2
         WHERE trigger_name = $1
           AND scheduled_time = ANY($3)
           AND schedule <> $2
           AND status = 'pending'
           AND locked_until IS NULL",
    )
    .bind(trigger)
    .bind(schedule.as_str())
    .bind(slots)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "DELETE FROM postrust.scheduled_event
         WHERE trigger_name = $1
           AND schedule <> $2
           AND status = 'pending'
           AND locked_until IS NULL
           AND scheduled_time NOT BETWEEN $3 AND $4",
    )
    .bind(trigger)
    .bind(schedule.as_str())
    .bind(now - GRACE)
    .bind(now + GRACE)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(planned)
}

// ---------------------------------------------------------------------------
// Claiming.
// ---------------------------------------------------------------------------

/// A claimed row. The second half is null for a cron trigger, whose
/// configuration has it. No `Debug`: it holds a webhook and headers.
#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    scheduled_time: DateTime<Utc>,
    created_at: DateTime<Utc>,
    tries: i32,
    locked_until: DateTime<Utc>,
    claimed_at: DateTime<Utc>,
    webhook: Option<String>,
    webhook_from_env: Option<String>,
    headers: Option<Value>,
    payload: Option<Value>,
    comment: Option<String>,
    num_retries: Option<i64>,
    retry_interval_seconds: Option<i64>,
    timeout_seconds: Option<i64>,
    tolerance_seconds: Option<i64>,
}

/// Take due rows of the queue named `trigger`, for as long as each one's own
/// timeout or `timeout` allows. With a `schedule`, only rows written for it,
/// or already taken up once.
async fn claim(
    pool: &PgPool,
    trigger: &str,
    schedule: Option<&str>,
    timeout: u64,
    limit: usize,
) -> Result<Vec<Row>, sqlx::Error> {
    sqlx::query_as(
        "WITH due AS MATERIALIZED (
             SELECT id
             FROM postrust.scheduled_event
             WHERE coalesce(trigger_name, '') = $1
               AND status IN ('pending', 'error')
               AND next_retry_at <= now()
               AND (locked_until IS NULL OR locked_until <= now())
               AND ($2::text IS NULL OR schedule = $2 OR tries > 0
                    OR locked_until IS NOT NULL)
             ORDER BY next_retry_at
             LIMIT $3
             FOR UPDATE SKIP LOCKED
         )
         UPDATE postrust.scheduled_event AS e
         SET locked_until = now() + make_interval(
             secs => coalesce(e.timeout_seconds, $4)::float8 + $5)
         FROM due
         WHERE e.id = due.id
         RETURNING e.id, e.scheduled_time, e.created_at, e.tries, e.locked_until,
                   now() AS claimed_at, e.webhook, e.webhook_from_env, e.headers, e.payload,
                   e.comment, e.num_retries, e.retry_interval_seconds, e.timeout_seconds,
                   e.tolerance_seconds",
    )
    .bind(trigger)
    .bind(schedule)
    .bind(limit as i64)
    .bind(whole(timeout))
    .bind(LEASE_SLACK.as_secs_f64())
    .fetch_all(pool)
    .await
}

/// A figure as the table holds it, and back. Validated to be small.
fn whole(figure: u64) -> i64 {
    i64::try_from(figure).unwrap_or(i64::MAX)
}

fn figure(column: Option<i64>) -> u64 {
    u64::try_from(column.unwrap_or(0)).unwrap_or(0)
}

impl Queue for CronQueue {
    fn name(&self) -> &str {
        &self.trigger.name
    }

    fn kind(&self) -> Kind {
        Kind::Cron
    }

    async fn claim(&self, pool: &PgPool, limit: usize) -> Result<Vec<Claimed>, sqlx::Error> {
        let policy = &self.trigger.retry_conf;
        let rows = claim(
            pool,
            &self.trigger.name,
            Some(self.schedule.as_str()),
            policy.timeout_seconds,
            limit,
        )
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| Claimed {
                id: row.id,
                tries: row.tries.max(0) as u32,
                locked_until: row.locked_until,
                retry: policy.retry(),
                body: Occurrence {
                    id: row.id,
                    name: Some(self.trigger.name.clone()),
                    scheduled_time: row.scheduled_time,
                    payload: self.trigger.payload.clone(),
                    comment: self.trigger.comment.clone(),
                    created_at: None,
                }
                .body(),
                target: Ok(Arc::clone(&self.target)),
                too_late: too_late(row.scheduled_time, row.claimed_at, policy.tolerance_seconds),
            })
            .collect())
    }
}

impl Queue for OneOffQueue {
    fn name(&self) -> &str {
        ONE_OFF
    }

    fn kind(&self) -> Kind {
        Kind::OneOff
    }

    async fn claim(&self, pool: &PgPool, limit: usize) -> Result<Vec<Claimed>, sqlx::Error> {
        let rows = claim(pool, "", None, 0, limit).await?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let retry = RetryPolicy {
                    num_retries: u32::try_from(figure(row.num_retries)).unwrap_or(u32::MAX),
                    interval_sec: figure(row.retry_interval_seconds),
                    timeout_sec: figure(row.timeout_seconds),
                };
                Claimed {
                    id: row.id,
                    tries: row.tries.max(0) as u32,
                    locked_until: row.locked_until,
                    retry,
                    target: self
                        .target(&row, retry)
                        .map(Arc::new)
                        .map_err(|reason| reason.to_string()),
                    body: Occurrence {
                        id: row.id,
                        name: None,
                        scheduled_time: row.scheduled_time,
                        payload: row.payload,
                        comment: row.comment,
                        created_at: Some(row.created_at),
                    }
                    .body(),
                    too_late: too_late(
                        row.scheduled_time,
                        row.claimed_at,
                        figure(row.tolerance_seconds),
                    ),
                }
            })
            .collect())
    }
}

impl OneOffQueue {
    /// Where a row says it goes. The variables it names are checked here as
    /// well as when it is created, which may have been on another server or in
    /// a program that has the table and not this configuration.
    fn target(&self, row: &Row, retry: RetryPolicy) -> Result<Target, ConfigError> {
        let headers: Vec<Header> = match &row.headers {
            None => Vec::new(),
            // What serde says would quote the value.
            Some(headers) => serde_json::from_value(headers.clone()).map_err(|_| {
                ConfigError::InvalidContent {
                    trigger: ONE_OFF.to_string(),
                    what: "the list of headers",
                    reason: "it is malformed".to_string(),
                }
            })?,
        };
        let endpoint = Endpoint {
            trigger: ONE_OFF,
            webhook: &row.webhook,
            webhook_from_env: &row.webhook_from_env,
            headers: &headers,
            retry,
            request_transform: None,
            response_transform: None,
        };
        allowed(endpoint.variables(), &self.variables)?;
        Target::resolve(endpoint, |name| std::env::var(name).ok())
    }
}

/// Refuse a variable the operator did not offer to one-off events.
pub(crate) fn allowed<'a>(
    mut named: impl Iterator<Item = &'a str>,
    variables: &BTreeSet<String>,
) -> Result<(), ConfigError> {
    match named.find(|name| !variables.contains(*name)) {
        None => Ok(()),
        Some(name) => Err(ConfigError::VariableNotAllowed {
            trigger: ONE_OFF.to_string(),
            variable: name.to_string(),
        }),
    }
}

// ---------------------------------------------------------------------------
// One-off events, from outside.
// ---------------------------------------------------------------------------

/// Why an event was not created.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ScheduleError {
    /// It could not be delivered as it is.
    #[error(transparent)]
    Invalid(#[from] ConfigError),
    /// It could not be stored.
    #[error("could not store a scheduled event: {0}")]
    Database(#[from] sqlx::Error),
}

/// What came of [`ScheduledEvent::cancel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Cancellation {
    /// It will not be attempted, or not again.
    Cancelled,
    /// It is being delivered at this moment, so nothing was changed.
    InFlight,
    /// It was delivered, given up on or cancelled before.
    Settled,
    /// There is no one-off event with this id.
    NotFound,
}

impl ScheduledEvent {
    /// Store the event, to be delivered when it is due, and return its id: the
    /// one the webhook will see.
    ///
    /// `executor` may be a transaction, and then the event exists only if that
    /// commits: something can be written and its reminder with it, or neither.
    ///
    /// Whether the variables it names are there, and allowed, is found by the
    /// server that delivers it, and is a failed attempt if not.
    ///
    /// ```no_run
    /// # async fn run(pool: sqlx::PgPool) -> Result<(), postrust_events::ScheduleError> {
    /// use postrust_events::ScheduledEvent;
    ///
    /// let in_an_hour = chrono::Utc::now() + chrono::TimeDelta::hours(1);
    /// let mut event = ScheduledEvent::new(in_an_hour, "https://example.com/remind");
    /// event.payload = Some(serde_json::json!({"order": 7}));
    /// let id = event.create(&pool).await?;
    /// ScheduledEvent::cancel(id, &pool).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn create(&self, executor: impl PgExecutor<'_>) -> Result<Uuid, ScheduleError> {
        self.validate()?;
        let policy = &self.retry_conf;
        Ok(sqlx::query_scalar(
            "INSERT INTO postrust.scheduled_event
                 (scheduled_time, next_retry_at, webhook, webhook_from_env, headers, payload,
                  comment, num_retries, retry_interval_seconds, timeout_seconds,
                  tolerance_seconds)
             VALUES ($1, $1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             RETURNING id",
        )
        .bind(self.schedule_at)
        .bind(&self.webhook)
        .bind(&self.webhook_from_env)
        .bind(json!(self.headers))
        .bind(&self.payload)
        .bind(&self.comment)
        .bind(i64::from(policy.num_retries))
        .bind(whole(policy.retry_interval_seconds))
        .bind(whole(policy.timeout_seconds))
        .bind(whole(policy.tolerance_seconds))
        .fetch_one(executor)
        .await?)
    }

    /// Have the event with this id not delivered. It is kept, as `cancelled`.
    ///
    /// One that failed and is waiting for its next attempt can be cancelled
    /// too. An occurrence of a cron trigger cannot, and is `NotFound`.
    pub async fn cancel(
        id: Uuid,
        executor: impl PgExecutor<'_>,
    ) -> Result<Cancellation, sqlx::Error> {
        // Locked first, so that no worker claims it in between.
        let found: Option<(String, bool)> = sqlx::query_as(
            "WITH found AS MATERIALIZED (
                 SELECT id, status
                 FROM postrust.scheduled_event
                 WHERE id = $1 AND trigger_name IS NULL
                 FOR UPDATE
             ), cancelled AS (
                 UPDATE postrust.scheduled_event AS e
                 SET status = 'cancelled', settled_at = now(), locked_until = NULL
                 FROM found
                 WHERE e.id = found.id
                   AND e.status IN ('pending', 'error')
                   AND (e.locked_until IS NULL OR e.locked_until <= clock_timestamp())
                 RETURNING e.id
             )
             SELECT status, EXISTS (SELECT FROM cancelled) FROM found",
        )
        .bind(id)
        .fetch_optional(executor)
        .await?;
        Ok(match found {
            None => Cancellation::NotFound,
            Some((_, true)) => Cancellation::Cancelled,
            Some((status, false)) if matches!(status.as_str(), "pending" | "error") => {
                Cancellation::InFlight
            }
            Some(_) => Cancellation::Settled,
        })
    }
}

/// Here and not in `tests/`, to write occurrences down without a server around
/// it. Each test has a trigger of its own.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::AHEAD;
    use pretty_assertions::assert_eq;
    use sqlx::AssertSqlSafe;

    async fn pool(trigger: &str) -> PgPool {
        let url = std::env::var("DATABASE_URL").unwrap();
        let pool = PgPool::connect(&url).await.unwrap();
        // The same lock as `tests/delivery.rs`, for the same reason.
        sqlx::raw_sql(AssertSqlSafe(format!(
            "BEGIN; SELECT pg_advisory_xact_lock(8100081); {}
             DELETE FROM postrust.scheduled_event WHERE trigger_name = '{trigger}'; COMMIT;",
            crate::sql::install_sql()
        )))
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    fn schedule(expression: &str) -> Schedule {
        Schedule::parse("a", expression).unwrap()
    }

    /// The slots of `trigger` in minutes from now, rounded up, with the
    /// schedule each is written for.
    async fn slots(pool: &PgPool, trigger: &str) -> Vec<(i32, String)> {
        sqlx::query_as(
            "SELECT ceil(extract(epoch FROM scheduled_time - now()) / 60)::int, schedule
             FROM postrust.scheduled_event WHERE trigger_name = $1 ORDER BY scheduled_time",
        )
        .bind(trigger)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL"]
    async fn servers_writing_at_once_make_one_row_per_slot() {
        let name = "it-plan";
        let pool = pool(name).await;
        let mut servers = JoinSet::new();
        for _ in 0..8 {
            let pool = pool.clone();
            servers.spawn(async move {
                let mut planned = 0;
                for _ in 0..5 {
                    planned += plan(&pool, name, &schedule("* * * * *")).await.unwrap();
                }
                planned
            });
        }
        let planned: u64 = servers.join_all().await.iter().sum();

        let (rows, distinct, whole): (i64, i64, bool) = sqlx::query_as(
            "SELECT count(*), count(DISTINCT scheduled_time),
                    bool_and(scheduled_time = date_trunc('minute', scheduled_time)
                             AND next_retry_at = scheduled_time)
             FROM postrust.scheduled_event WHERE trigger_name = $1",
        )
        .bind(name)
        .fetch_one(&pool)
        .await
        .unwrap();
        // One more if a minute began meanwhile.
        assert!((100..=101).contains(&rows), "{rows}");
        assert_eq!((distinct, planned as i64, whole), (rows, rows, true));
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL"]
    async fn a_slot_that_was_settled_is_not_written_again() {
        let name = "it-plan-settled";
        let pool = pool(name).await;
        let every = schedule("*/30 * * * *");
        plan(&pool, name, &every).await.unwrap();
        // As if the database's clock had been set back since.
        sqlx::query(
            "UPDATE postrust.scheduled_event SET status = 'delivered', settled_at = now()
             WHERE trigger_name = $1",
        )
        .bind(name)
        .execute(&pool)
        .await
        .unwrap();
        assert!(plan(&pool, name, &every).await.unwrap() <= 1);
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL"]
    async fn a_schedule_that_was_replaced_leaves_nothing_far_off() {
        let name = "it-plan-replaced";
        let pool = pool(name).await;
        let (old, new) = (schedule("*/2 * * * *"), schedule("*/3 * * * *"));
        plan(&pool, name, &old).await.unwrap();
        // Off by seconds, to be no slot of the new schedule: long past, just
        // past, and long past with an attempt made.
        sqlx::query(
            "INSERT INTO postrust.scheduled_event
                 (trigger_name, schedule, scheduled_time, next_retry_at, status, tries)
             SELECT $1, $2, date_trunc('minute', now()) + make_interval(secs => at), now(),
                    status, tries
             FROM (VALUES (-3599, 'pending', 0), (-59, 'pending', 0), (-3598, 'error', 1))
                 AS late(at, status, tries)",
        )
        .bind(name)
        .bind(old.as_str())
        .execute(&pool)
        .await
        .unwrap();

        // The new version comes up beside the old one, which goes on planning.
        plan(&pool, name, &new).await.unwrap();
        plan(&pool, name, &old).await.unwrap();
        plan(&pool, name, &new).await.unwrap();

        let slots = slots(&pool, name).await;
        let of = |schedule: &Schedule| -> Vec<i32> {
            slots
                .iter()
                .filter(|slot| slot.1 == schedule.as_str())
                .map(|slot| slot.0)
                .collect()
        };
        let left = of(&old);
        // The attempted one, the one just past, and those about to come due.
        // Every one else is gone.
        assert_eq!(left.iter().filter(|&&at| at < -5).count(), 1, "{left:?}");
        assert!(left.iter().all(|&at| at <= 6), "{left:?}");
        // The new schedule has all of its own, shared slots included.
        let mine = of(&new);
        assert!(mine.len() >= AHEAD, "{mine:?}");
        assert!(mine.windows(2).all(|w| w[1] - w[0] == 3), "{mine:?}");
    }

    /// What one server deletes, another that wants it must have time to put
    /// back.
    #[tokio::test]
    #[ignore = "requires DATABASE_URL"]
    async fn servers_with_different_schedules_spare_what_is_about_to_come_due() {
        let name = "it-plan-overlap";
        let pool = pool(name).await;
        let (odd, even) = (schedule("1-59/2 * * * *"), schedule("*/2 * * * *"));
        plan(&pool, name, &odd).await.unwrap();
        plan(&pool, name, &even).await.unwrap();
        let left: Vec<i32> = slots(&pool, name)
            .await
            .into_iter()
            .filter(|slot| slot.1 == odd.as_str())
            .map(|slot| slot.0)
            .collect();
        // Those of the next five minutes, and no more.
        assert!((2..=3).contains(&left.len()), "{left:?}");
        assert!(left.iter().all(|&at| at <= 6), "{left:?}");
    }

    #[test]
    fn only_variables_that_were_offered_are_allowed() {
        let offered = BTreeSet::from(["HOOK".to_string()]);
        assert_eq!(allowed(["HOOK"].into_iter(), &offered), Ok(()));
        assert_eq!(allowed([].into_iter(), &BTreeSet::new()), Ok(()));
        let refused = allowed(["HOOK", "PGRST_DB_URI"].into_iter(), &offered).unwrap_err();
        assert!(refused.to_string().contains("PGRST_DB_URI"), "{refused}");
    }
}
