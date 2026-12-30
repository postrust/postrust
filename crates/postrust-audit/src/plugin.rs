//! The plugin a binary adds.

use crate::entry::{is_logged, Entry, Origin};
use crate::writer::{self, Counters, Recorder};
use crate::{preflight, retention};
use axum::extract::{Request, State};
use axum::middleware::{from_fn_with_state, Next};
use axum::response::Response;
use axum::Router;
use postrust_server::observe::observe;
use postrust_server::plugin::{BackgroundTask, Init, Plugin, PluginContext};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::mpsc::{self, Receiver, Sender};

/// Rows that can wait to be written, unless told otherwise.
const CAPACITY: usize = 10_000;

/// The most that can be asked for, which is far more than is of use.
const MAX_CAPACITY: usize = 1_000_000;

/// The audit log, as a [`Plugin`].
///
/// ```no_run
/// # async fn run() -> anyhow::Result<()> {
/// use postrust_audit::AuditLog;
/// use postrust_server::{Builder, Host};
/// use std::time::Duration;
///
/// let config = postrust_core::AppConfig::try_from_env()?;
/// let audit = AuditLog::new()
///     // Without this, rows are kept for ever.
///     .keep_for(Duration::from_secs(90 * 24 * 60 * 60));
/// let app = Builder::new(config, Host::SERVER)
///     .plugin(audit)
///     .build()
///     .await?;
/// # let _ = app;
/// # Ok(())
/// # }
/// ```
///
/// Building the application fails when `postrust.audit_log` is not in the
/// database, is not the table expected, or may not be written to by the role
/// the server connects as, with an error naming the SQL to apply; and when the
/// API serves the schema the table is in.
///
/// Rows are written by a background task, so a host without background work
/// (AWS Lambda) is refused. There a function is frozen once it has answered,
/// with the rows still in its queue.
///
/// See the [crate documentation](crate) for what can be lost.
pub struct AuditLog {
    queue: Sender<Entry>,
    /// Taken by the background task when it starts.
    queued: Mutex<Option<Receiver<Entry>>>,
    counters: Arc<Counters>,
    reads: bool,
    keep: Option<Duration>,
}

impl AuditLog {
    /// Log writes, and keep every row.
    pub fn new() -> Self {
        let (queue, queued) = mpsc::channel(CAPACITY);
        AuditLog {
            queue,
            queued: Mutex::new(Some(queued)),
            counters: Arc::default(),
            reads: false,
            keep: None,
        }
    }

    /// Whether to log what does not write too: REST reads, GraphQL queries and
    /// subscriptions, and GraphQL documents that could not be read. Off unless
    /// asked for, as it makes a row for every request.
    pub fn reads(mut self, reads: bool) -> Self {
        self.reads = reads;
        self
    }

    /// Delete a row once it is this old. Looked for every ten minutes, in
    /// small batches.
    ///
    /// Without this nothing is deleted. That is the default because deleting
    /// is the surprise that cannot be taken back.
    ///
    /// The server's role needs [`crate::sql::grant_retention_sql`], without
    /// which building the application fails. Every server deletes by its own
    /// limit from the one table, so the shortest of them counts.
    pub fn keep_for(mut self, keep: Duration) -> Self {
        self.keep = Some(keep);
        self
    }

    /// How many rows can wait to be written before further ones are dropped:
    /// 10,000 unless given, and between 1 and 1,000,000. A row is usually well
    /// below a kilobyte, and at most some 60 of them if a client sees to it.
    pub fn queue_capacity(mut self, rows: usize) -> Self {
        let (queue, queued) = mpsc::channel(rows.clamp(1, MAX_CAPACITY));
        self.queue = queue;
        self.queued = Mutex::new(Some(queued));
        self
    }

    /// How many rows were written and dropped, to be read at any time. Take it
    /// before the plugin is given to the builder.
    pub fn stats(&self) -> AuditStats {
        AuditStats(Arc::clone(&self.counters))
    }
}

impl Default for AuditLog {
    fn default() -> Self {
        Self::new()
    }
}

/// How an [`AuditLog`] is doing. Cheap to clone. Counts from when the server
/// started, and only what this process did.
#[derive(Clone, Debug)]
pub struct AuditStats(Arc<Counters>);

impl AuditStats {
    /// Rows written to the table.
    pub fn written(&self) -> u64 {
        self.0.written.load(Ordering::Relaxed)
    }

    /// Rows that were lost, because the queue was full or the database refused
    /// the row. Anything but 0 means that the log is incomplete. It is logged
    /// too, at error, within seconds of going up.
    pub fn dropped(&self) -> u64 {
        self.0.dropped.load(Ordering::Relaxed)
    }
}

impl Plugin for AuditLog {
    fn name(&self) -> &'static str {
        "audit"
    }

    /// Without the task nothing is written, and the queue only fills.
    fn requires_background(&self) -> bool {
        true
    }

    fn layer(&self, router: Router) -> Router {
        let settings = Settings {
            recorder: Recorder::new(self.queue.clone(), Arc::clone(&self.counters)),
            reads: self.reads,
        };
        router.layer(from_fn_with_state(settings, watch))
    }

    fn init<'a>(&'a self, ctx: &'a PluginContext) -> Init<'a> {
        Box::pin(preflight::check(&ctx.state, self.keep.is_some()))
    }

    fn background(&self, ctx: PluginContext) -> Option<BackgroundTask> {
        let queued = self
            .queued
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()?;
        let pool = ctx.state.pool.clone();
        let write = writer::run(pool.clone(), queued, Arc::clone(&self.counters));
        let report = writer::report(Arc::clone(&self.counters));
        let keep = self.keep;
        Some(Box::pin(async move {
            let clean = async {
                match keep {
                    Some(keep) => retention::run(pool, keep).await,
                    None => std::future::pending().await,
                }
            };
            // Over when there is nothing left to write to or from.
            tokio::select! {
                () = write => {}
                () = report => {}
                () = clean => {}
            }
        }))
    }
}

#[derive(Clone)]
struct Settings {
    recorder: Recorder,
    reads: bool,
}

/// Ask to be told of what the request turns out to be, and pass it on.
async fn watch(State(settings): State<Settings>, mut request: Request, next: Next) -> Response {
    let origin = Origin::of(&request);
    observe(request.extensions_mut(), move |operation| {
        if is_logged(operation.kind, settings.reads) {
            settings.recorder.record(Entry::new(&origin, operation));
        }
    });
    next.run(request).await
}
