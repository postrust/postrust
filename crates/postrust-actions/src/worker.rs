//! The background task that calls the handlers of asynchronous actions.
//!
//! Several servers may each run one: calls are taken with `FOR UPDATE SKIP
//! LOCKED`, so each is made by one of them. No transaction is open while a
//! handler is waited for. Taking a call commits it as `processing` until a
//! lease runs out that outlasts the action's timeout.
//!
//! **A call is made at most once.** Hasura does not retry one either. When a
//! server dies with a call under way, nobody can tell whether the handler did
//! its work, and an action may charge a card. So a lease that runs out makes
//! the call an error that says so, where `postrust-events` delivers again, and
//! whoever asked decides what to do.

use crate::headers;
use crate::log::{self, Claimed, Room};
use crate::metrics::{self, Call};
use crate::plugin::{stored_error, Bound};
use serde_json::{json, Value as Json};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

/// How often new calls are looked for, and so how long one may wait. Hasura's
/// default, and as there a query rather than a notification: it is one a
/// second however many actions there are, and holds no connection.
const POLL: Duration = Duration::from_secs(1);

/// Calls of one action under way at once, in one server. Counted for each, so
/// that a handler that hangs holds up nobody else's.
const CONCURRENCY: usize = 10;

/// What a lease has beyond the action's timeout, for recording the outcome.
const LEASE_SLACK: Duration = Duration::from_secs(30);

/// How often calls whose lease ran out are looked for.
const ABANDON_EVERY: Duration = Duration::from_secs(10);

/// Tries at recording an outcome, and the pause between two. Within the slack:
/// what the handler answered is lost with the last of them.
const RECORD_TRIES: usize = 5;
const RECORD_PAUSE: Duration = Duration::from_secs(3);

/// How often old results are looked for.
const CLEAN_EVERY: Duration = Duration::from_secs(10 * 60);
/// Results deleted by one statement, and the pause between two.
const CLEAN_BATCH: i64 = 1000;
const CLEAN_PAUSE: Duration = Duration::from_millis(100);
/// The longest limit there is, a century, so that `Duration::MAX` is "for
/// ever" and not an error from date arithmetic.
const CLEAN_MAX: Duration = Duration::from_secs(100 * 365 * 24 * 60 * 60);

/// An action, and room for its calls.
struct Queue {
    action: Arc<Bound>,
    slots: Arc<Semaphore>,
}

/// Make the calls of `actions` until the pool is closed or this is dropped.
pub(crate) async fn run(pool: PgPool, actions: Vec<Arc<Bound>>, keep: Option<Duration>) {
    let names: Vec<String> = actions
        .iter()
        .map(|action| action.config.name.clone())
        .collect();
    tokio::join!(
        call_all(&pool, actions),
        clean_up(&pool, &names, keep),
        metrics::watch(&pool, &names)
    );
}

async fn call_all(pool: &PgPool, actions: Vec<Arc<Bound>>) {
    let queues: HashMap<String, Queue> = actions
        .into_iter()
        .map(|action| {
            let slots = Arc::new(Semaphore::new(CONCURRENCY));
            (action.config.name.clone(), Queue { action, slots })
        })
        .collect();
    // Aborts what it holds when it is dropped, so the calls end with this.
    let mut under_way = JoinSet::new();
    let mut abandon_at = Instant::now();
    loop {
        if abandon_at <= Instant::now() {
            abandon_at = Instant::now() + ABANDON_EVERY;
            abandon(pool, &queues).await;
        }
        let room: Vec<Room<'_>> = queues
            .values()
            .map(|queue| Room {
                action: &queue.action.config.name,
                calls: queue.slots.available_permits(),
                lease: queue.action.config.timeout + LEASE_SLACK,
            })
            .filter(|room| room.calls > 0)
            .collect();
        match log::claim(pool, &room).await {
            Ok(claimed) => {
                for claimed in claimed {
                    // Only actions named in the claim come back from it, and
                    // no more than there was room for. The lease sees to the
                    // call if ever that is not so.
                    let Some(queue) = queues.get(&claimed.action_name) else {
                        continue;
                    };
                    let Ok(slot) = Arc::clone(&queue.slots).try_acquire_owned() else {
                        continue;
                    };
                    let (pool, action) = (pool.clone(), Arc::clone(&queue.action));
                    under_way.spawn(async move {
                        make(&pool, &action, claimed).await;
                        drop(slot);
                    });
                }
            }
            Err(sqlx::Error::PoolClosed) => return,
            Err(e) => error!("Could not take calls of asynchronous actions: {e}"),
        }

        // An action with every slot taken may have more waiting, so it is
        // looked at again as soon as one is free.
        let is_full = |queue: &Queue| queue.slots.available_permits() == 0;
        let full = queues.values().any(is_full);
        let poll_at = Instant::now() + POLL;
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(poll_at) => break,
                Some(finished) = under_way.join_next() => {
                    if let Err(e) = finished {
                        error!("A call of an asynchronous action failed: {e}");
                    }
                    if full {
                        break;
                    }
                }
            }
        }
    }
}

/// Make one call and record what became of it.
async fn make(pool: &PgPool, action: &Bound, claimed: Claimed) {
    let (name, id) = (action.config.name.as_str(), claimed.id);
    let outcome = call(action, claimed).await;
    for left in (0..RECORD_TRIES).rev() {
        match log::settle(pool, id, &outcome).await {
            Ok(true) => {
                debug!(action = name, %id, ok = outcome.is_ok(), "Asynchronous action settled");
                return;
            }
            Ok(false) => {
                warn!(action = name, %id, "The call was given up on before its outcome came");
                return;
            }
            Err(sqlx::Error::PoolClosed) => return,
            Err(e) => error!(
                action = name, %id, tries_left = left,
                "Could not record the outcome of an asynchronous action: {e}"
            ),
        }
        if left > 0 {
            tokio::time::sleep(RECORD_PAUSE).await;
        }
    }
}

/// The handler's answer, or the error as it is stored.
async fn call(action: &Bound, claimed: Claimed) -> Result<Json, Json> {
    let config = &action.config;
    let unusable = |e: String| {
        Call::start(config).not_sent();
        error!(action = %config.name, id = %claimed.id, "A stored call cannot be made: {e}");
        let message = format!("action {:?}: its stored call cannot be read", config.name);
        stored_error(&message, None)
    };
    let input: Json = serde_json::from_str(&claimed.input).map_err(|e| unusable(e.to_string()))?;
    let mut outgoing = action.endpoint.headers.clone();
    // As the action is configured now, which may be to send fewer on than when
    // these were stored.
    if let Some(stored) = claimed.headers.as_deref().filter(|_| config.client_headers) {
        let given: Vec<(String, String)> =
            serde_json::from_str(stored).map_err(|e| unusable(e.to_string()))?;
        outgoing =
            headers::with_clients(&outgoing, &config.ignored_headers, &given).map_err(unusable)?;
    }
    let payload = json!({
        "action": {"name": config.name},
        "input": input,
        "session_variables": claimed.session,
        // As in Hasura, which does not keep the query.
        "request_query": null,
    });
    action
        .ask(&payload, outgoing)
        .await
        // Whoever made the call is gone, and its cookies with them.
        .map(|(value, _cookies)| value)
        .map_err(|refusal| stored_error(&refusal.message, refusal.extensions.as_ref()))
}

async fn abandon(pool: &PgPool, queues: &HashMap<String, Queue>) {
    let errors = stored_error(
        "the server stopped while the action's handler was being called: \
         whether the handler did its work is not known",
        None,
    );
    match log::abandon(pool, &errors).await {
        Ok(abandoned) => {
            for (id, action) in abandoned {
                metrics::abandoned(queues.contains_key(&action).then_some(action.as_str()));
                error!(action, %id, "Gave up on a call of an asynchronous action whose server is gone");
            }
        }
        // The claim that follows says it, or ends this.
        Err(sqlx::Error::PoolClosed) => {}
        Err(e) => error!("Could not look for abandoned calls of asynchronous actions: {e}"),
    }
}

async fn clean_up(pool: &PgPool, names: &[String], keep: Option<Duration>) {
    let Some(keep) = keep else { return };
    let keep = keep.min(CLEAN_MAX);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    loop {
        let mut total = 0;
        loop {
            match log::clean(pool, &names, keep, CLEAN_BATCH).await {
                Ok(deleted) => {
                    total += deleted;
                    if deleted < CLEAN_BATCH as u64 {
                        break;
                    }
                }
                Err(sqlx::Error::PoolClosed) => return,
                Err(e) => {
                    error!("Could not delete old results of asynchronous actions: {e}");
                    break;
                }
            }
            tokio::time::sleep(CLEAN_PAUSE).await;
        }
        if total > 0 {
            info!(
                deleted = total,
                "Deleted old results of asynchronous actions"
            );
        }
        tokio::time::sleep(CLEAN_EVERY).await;
    }
}
