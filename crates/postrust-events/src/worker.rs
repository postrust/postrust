//! Captured events: claiming them, and being woken for them.
//!
//! What is done with a claimed event is in `delivery`, which scheduled
//! deliveries share. Rows are claimed with `FOR UPDATE SKIP LOCKED`, so several
//! replicas can run a worker each and an event is attempted by one of them at a
//! time. Order across rows is not promised; Hasura makes the same choice.

use crate::config::{self, ConfigError, EventTrigger};
use crate::delivery::{self, lease, Claimed, Kind, Queue, Target};
use crate::metrics;
use crate::outbound;
use crate::payload::Event;
use chrono::{DateTime, Utc};
use postrust_server::outbound::Client;
use serde_json::Value;
use sqlx::postgres::PgListener;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tracing::{error, info};

/// How long to wait before listening again after the connection failed.
const RECONNECT: Duration = Duration::from_secs(5);

/// Delivers events for a set of triggers. Cheap to clone.
#[derive(Clone)]
pub struct Worker {
    client: Client,
    /// Where to listen, if not on the pool the events are in.
    listen_pool: Option<PgPool>,
    queues: Vec<Arc<EventQueue>>,
}

/// The events of one trigger in the outbox.
struct EventQueue {
    name: String,
    target: Arc<Target>,
}

impl Worker {
    /// A worker for `triggers`, with the environment variables they name read
    /// now. Fails when a trigger is not valid or a variable is not set.
    pub fn new(triggers: Vec<EventTrigger>) -> Result<Self, ConfigError> {
        config::validate(&triggers)?;
        let queues = triggers
            .iter()
            .map(|trigger| {
                let target = Target::resolve(trigger, |name| std::env::var(name).ok())?;
                Ok(Arc::new(EventQueue {
                    name: trigger.name.clone(),
                    target: Arc::new(target),
                }))
            })
            .collect::<Result<_, _>>()?;
        Ok(Worker {
            client: outbound::client()?,
            listen_pool: None,
            queues,
        })
    }

    /// Listen for new events on a connection of `pool`, and not of the one
    /// given to [`Self::run`].
    ///
    /// For a worker whose own pool goes through a pooler in transaction mode,
    /// such as PgBouncer, where a `LISTEN` hears nothing and an event waits for
    /// the next poll. The plugin does this where `PGRST_DB_DIRECT_URI` is set.
    pub fn listen_on(mut self, pool: PgPool) -> Self {
        self.listen_pool = Some(pool);
        self
    }

    /// Whether to refuse webhooks at addresses that are not public. The plugin
    /// goes by the application's `outbound_deny_private`; a worker without it
    /// by the environment's `PGRST_OUTBOUND_DENY_PRIVATE`, unless told here.
    pub fn deny_private(self, deny: bool) -> Self {
        self.client.deny_private(deny);
        self
    }

    /// Refuse a webhook whose host is an address deliveries may not go to.
    pub(crate) fn check(&self) -> Result<(), ConfigError> {
        self.queues
            .iter()
            .try_for_each(|queue| queue.target.check(&queue.name, &self.client))
    }

    /// Deliver events until the pool is closed or the future is dropped.
    ///
    /// Woken by `NOTIFY` on [`crate::WAKE_CHANNEL`], and by a slow poll for
    /// what a notification cannot carry: a retry that has come due, and events
    /// captured while this worker was not listening.
    ///
    /// Holds one connection for the listening, of `pool` unless
    /// [`Self::listen_on`] said another. Dropping the future
    /// abandons the deliveries in flight; their events are delivered again
    /// once their leases run out.
    pub async fn run(self, pool: PgPool) {
        if self.queues.is_empty() {
            info!("No event triggers configured, so no events to deliver");
            return;
        }
        // For a worker that runs without the plugin.
        metrics::start();

        let mut wakes = HashMap::with_capacity(self.queues.len());
        // Aborts what it holds when it is dropped, so the loops end with this.
        let mut loops = JoinSet::new();
        for queue in self.queues {
            let wake = Arc::new(Notify::new());
            wakes.insert(queue.name.clone(), Arc::clone(&wake));
            loops.spawn(delivery::deliver_all(
                pool.clone(),
                self.client.clone(),
                queue,
                wake,
            ));
        }
        listen(self.listen_pool.as_ref().unwrap_or(&pool), &wakes).await;
    }
}

/// Turn notifications into wake-ups until the pool is closed.
async fn listen(pool: &PgPool, wakes: &HashMap<String, Arc<Notify>>) {
    let wake_all = || wakes.values().for_each(|wake| wake.notify_one());
    loop {
        let listening = async {
            let mut listener = PgListener::connect_with(pool).await?;
            listener.listen(crate::WAKE_CHANNEL).await?;
            Ok::<_, sqlx::Error>(listener)
        };
        match listening.await {
            Ok(mut listener) => {
                info!("Listening on channel {} for events", crate::WAKE_CHANNEL);
                // For what was captured before this was listening.
                wake_all();
                loop {
                    match listener.try_recv().await {
                        // Another server's trigger, when there is none here.
                        Ok(Some(notification)) => {
                            if let Some(wake) = wakes.get(notification.payload()) {
                                wake.notify_one();
                            }
                        }
                        // The connection was lost and made again. Whatever was
                        // sent in between was not received.
                        Ok(None) => wake_all(),
                        Err(sqlx::Error::PoolClosed) => return,
                        Err(e) => {
                            error!("Event worker lost its connection: {e}; reconnecting");
                            break;
                        }
                    }
                }
            }
            Err(sqlx::Error::PoolClosed) => return,
            Err(e) => error!("Event worker could not listen: {e}; retrying"),
        }
        tokio::time::sleep(RECONNECT).await;
    }
}

type ClaimedRow = (
    uuid::Uuid,
    String,
    String,
    String,
    Option<Value>,
    Option<Value>,
    Option<Value>,
    DateTime<Utc>,
    i32,
    DateTime<Utc>,
);

impl Queue for EventQueue {
    fn name(&self) -> &str {
        &self.name
    }

    fn kind(&self) -> Kind {
        Kind::Event
    }

    async fn claim(&self, pool: &PgPool, limit: usize) -> Result<Vec<Claimed>, sqlx::Error> {
        let retry = self.target.retry;
        let rows: Vec<ClaimedRow> = sqlx::query_as(
            "WITH due AS MATERIALIZED (
                 SELECT id
                 FROM postrust.event_log
                 WHERE trigger_name = $1
                   AND status IN ('pending', 'error')
                   AND next_retry_at <= now()
                   AND (locked_until IS NULL OR locked_until <= now())
                 ORDER BY next_retry_at
                 LIMIT $2
                 FOR UPDATE SKIP LOCKED
             )
             UPDATE postrust.event_log AS e
             SET locked_until = now() + make_interval(secs => $3)
             FROM due
             WHERE e.id = due.id
             RETURNING e.id, e.schema_name, e.table_name, e.op, e.old, e.new,
                       e.session_variables, e.created_at, e.tries, e.locked_until",
        )
        .bind(&self.name)
        .bind(limit as i64)
        .bind(lease(&retry).as_secs_f64())
        .fetch_all(pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|row| {
                let (id, schema, table, op, old, new, session_variables, created_at, ..) = row;
                let (tries, locked_until) = (row.8.max(0) as u32, row.9);
                let event = Event {
                    id,
                    trigger: self.name.clone(),
                    schema,
                    table,
                    op,
                    old,
                    new,
                    session_variables,
                    created_at,
                    tries,
                };
                Claimed {
                    id,
                    tries,
                    locked_until,
                    retry,
                    body: event.body(retry.num_retries),
                    target: Ok(Arc::clone(&self.target)),
                    too_late: false,
                }
            })
            .collect())
    }
}
