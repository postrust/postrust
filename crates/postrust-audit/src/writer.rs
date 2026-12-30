//! From the queue to the table.
//!
//! The requests' side is [`Recorder::record`], which never waits. The other is
//! [`run`], one task that takes what has gathered and inserts it as a batch.

use crate::entry::Entry;
use sqlx::PgPool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::{Receiver, Sender};
use tracing::{debug, error};

/// Rows inserted by one statement.
const BATCH: usize = 500;

/// How long the first row of a batch waits for others, and so about how much
/// is lost of a server that is killed.
const GATHER: Duration = Duration::from_millis(100);

/// Between attempts at a batch, doubled each time up to the second.
const RETRY: (Duration, Duration) = (Duration::from_millis(500), Duration::from_secs(30));

/// How often rows that were dropped are looked for, to say so.
const REPORT: Duration = Duration::from_secs(10);

#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub(crate) written: AtomicU64,
    pub(crate) dropped: AtomicU64,
}

/// Where requests leave their rows. Cheap to clone.
#[derive(Clone)]
pub(crate) struct Recorder {
    queue: Sender<Entry>,
    counters: Arc<Counters>,
}

impl Recorder {
    pub(crate) fn new(queue: Sender<Entry>, counters: Arc<Counters>) -> Self {
        Recorder { queue, counters }
    }

    /// Queue a row, or count it as dropped where there is no room.
    ///
    /// Not logged here: a queue that is full stays so for a while, and that
    /// would be a line for every request of a server already in trouble.
    pub(crate) fn record(&self, entry: Entry) {
        if self.queue.try_send(entry).is_err() {
            self.counters.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Write rows until the pool is closed or nobody is left to queue any.
pub(crate) async fn run(pool: PgPool, mut queue: Receiver<Entry>, counters: Arc<Counters>) {
    while let Some(first) = queue.recv().await {
        if queue.len() < BATCH {
            tokio::time::sleep(GATHER).await;
        }
        let mut batch = vec![first];
        while batch.len() < BATCH {
            match queue.try_recv() {
                Ok(entry) => batch.push(entry),
                Err(_) => break,
            }
        }
        if store(&pool, batch, &counters).await.is_err() {
            return;
        }
    }
}

/// Say when rows were dropped, for as long as the server runs.
///
/// Apart from [`run`], which may be waiting for the database just then.
pub(crate) async fn report(counters: Arc<Counters>) {
    let mut before = 0;
    loop {
        tokio::time::sleep(REPORT).await;
        let total = counters.dropped.load(Ordering::Relaxed);
        if total > before {
            error!(
                dropped = total - before,
                total, "The audit log is incomplete: rows were dropped"
            );
            before = total;
        }
    }
}

/// The pool was closed, and the server is on its way out.
struct Closed;

/// Insert `batch`, however long it takes.
///
/// A database that cannot be reached, or a table that is not there or not
/// open to this role, is tried again: the rows are good, and somebody may be
/// seeing to it. A row that is itself refused is looked for by halving the
/// batch, and dropped alone.
async fn store(pool: &PgPool, batch: Vec<Entry>, counters: &Counters) -> Result<(), Closed> {
    let mut parts = vec![batch];
    let mut wait = RETRY.0;
    while let Some(mut part) = parts.pop() {
        match insert(pool, &part).await {
            Ok(()) => {
                counters
                    .written
                    .fetch_add(part.len() as u64, Ordering::Relaxed);
                debug!(rows = part.len(), "Wrote to the audit log");
                wait = RETRY.0;
            }
            Err(sqlx::Error::PoolClosed) => return Err(Closed),
            Err(e) if !is_of_the_row(&e) => {
                error!(
                    rows = part.len(),
                    "Could not write to the audit log: {e}; trying again in {wait:?}"
                );
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(RETRY.1);
                parts.push(part);
            }
            Err(e) if part.len() < 2 => {
                error!("A row of the audit log was refused, and is dropped: {e}");
                counters.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                let rest = part.split_off(part.len() / 2);
                parts.push(rest);
                parts.push(part);
            }
        }
    }
    Ok(())
}

/// Whether an insert failed for what was in it, so that trying again cannot
/// help. What failed for want of a connection, a right or a table is not.
fn is_of_the_row(error: &sqlx::Error) -> bool {
    let sqlx::Error::Database(error) = error else {
        return false;
    };
    let code = error.code();
    let class = code.as_deref().and_then(|code| code.get(..2));
    !matches!(
        class,
        None | Some(
            "08" | "25" | "28" | "3D" | "3F" | "40" | "42" | "53" | "55" | "57" | "58" | "XX"
        )
    )
}

/// One statement, and so all of the rows or none.
///
/// As one document rather than an array per column, because an array of arrays
/// (`root_fields`) cannot be unnested. `ON CONFLICT` is for a batch sent again
/// after its connection broke: it may have been stored the first time. It
/// names no column, which would take the right to read it.
async fn insert(pool: &PgPool, rows: &[Entry]) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO postrust.audit_log
             (id, at, transport, kind, method, path, operation_name, root_fields, database_role,
              hasura_role, user_id, subject, admin_secret, outcome, status, duration_ms,
              client_addr, request_id, trace_id)
         SELECT id, at, transport, kind, method, path, operation_name, root_fields, database_role,
                hasura_role, user_id, subject, admin_secret, outcome, status, duration_ms,
                client_addr, request_id, trace_id
         FROM jsonb_to_recordset($1) AS row(
             id uuid, at timestamptz, transport text, kind text, method text, path text,
             operation_name text, root_fields text[], database_role text, hasura_role text,
             user_id text, subject text, admin_secret boolean, outcome text, status integer,
             duration_ms double precision, client_addr inet, request_id text, trace_id text)
         ON CONFLICT DO NOTHING",
    )
    .bind(sqlx::types::Json(rows))
    .execute(pool)
    .await?;
    Ok(())
}
