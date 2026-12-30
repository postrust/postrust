//! Asking a remote once for the many rows of a request.
//!
//! The server resolves a relationship once for each row, and each of those
//! waits here for the rest. The first to come for a [`Lookup`] (one field of
//! one operation, written out) opens a group; the others add their row to it
//! and all of them wait for one future, which sends the group when it is
//! complete.
//!
//! **When is it complete?** Nothing says how many rows there are. But the rows
//! of a list are resolved side by side and in one task, so whatever can still
//! reach the group without waiting for something else does so before the task
//! has nothing left to do. The future gives way until that has been the case
//! ([`QUIET`] times over, for rows that are found a level further down) and
//! nothing has joined. There is no timer in it: with nothing else to run, a
//! group of one is sent at once. A row that comes later, because it had
//! something else to wait for, opens another group. So a wrong guess costs a
//! request, and never an answer.
//!
//! **Who drives it?** Any of those waiting. The future is shared, so it goes
//! on if the row that opened the group is dropped, and there is nothing for
//! the last one to wait for that it does not drive itself.
//!
//! **Whose rows?** One operation's of one client, and nobody else's: a request
//! carries its caller's session and headers. A group is found under the
//! operation it belongs to, known by the `Arc` of its transaction. That is
//! held weakly here for as long as it is a key, which keeps the address from
//! being given to another. Nothing is kept once it has been answered, so a
//! subscription asks again each time it is refreshed.

use crate::client::Failure;
use crate::document::Lookup;
use crate::headers;
use crate::plugin::Remote;
use futures::future::{BoxFuture, FutureExt, Shared};
use futures::stream::{self, StreamExt};
use indexmap::IndexMap;
use postrust_server::graphql::context::{GraphQLContext, SharedWrite};
use reqwest::header::HeaderMap;
use serde_json::Value as Json;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll, Wake, Waker};

/// How many times in a row nothing may have joined a group before it is sent.
const QUIET: usize = 2;

/// How many requests of one group are under way at once.
const AT_ONCE: usize = 4;

/// What one row's lookup came to.
pub(crate) enum Outcome {
    Found(Json),
    /// The remote's errors on this one. Never empty.
    Refused(Vec<String>),
    /// The request it was in came to nothing.
    Failed(Arc<Failure>),
}

type Answers = Shared<BoxFuture<'static, Arc<Vec<Outcome>>>>;
type Groups = Mutex<HashMap<Lookup, Group>>;
type Transaction = <SharedWrite as std::ops::Deref>::Target;

/// The groups of one operation, and what it is known by.
type Operation = (Weak<Transaction>, Arc<Groups>);

struct Group {
    /// The arguments of each row, keyed by their own text: rows with the same
    /// ones are looked up once.
    rows: IndexMap<String, Vec<Json>>,
    /// How often a row has joined, those with the arguments of another
    /// included: more like it may be on the way behind one of those too.
    joined: usize,
    answers: Answers,
}

/// The groups of every operation that is running, for one remote.
#[derive(Default)]
pub(crate) struct Lookups {
    operations: Mutex<HashMap<usize, Operation>>,
}

/// Nothing is left half done by a panic while one is held.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Lookups {
    fn of(&self, caller: Option<&GraphQLContext>) -> Arc<Groups> {
        // An operation that cannot be told from another shares with none.
        let Some(caller) = caller else {
            return Arc::default();
        };
        let mut operations = lock(&self.operations);
        let key = Arc::as_ptr(&caller.write) as usize;
        // The address alone is not the operation: one that has ended frees
        // it for the next, and a group it left open was made with its
        // caller's headers. Only an entry whose operation is still this one
        // is a match.
        if let Some((operation, groups)) = operations.get(&key) {
            if operation
                .upgrade()
                .is_some_and(|live| Arc::ptr_eq(&live, &caller.write))
            {
                return Arc::clone(groups);
            }
        }
        operations.retain(|_, (operation, _)| operation.strong_count() > 0);
        let groups = Arc::<Groups>::default();
        operations.insert(key, (Arc::downgrade(&caller.write), Arc::clone(&groups)));
        groups
    }

    #[cfg(test)]
    pub(crate) fn operations(&self) -> usize {
        lock(&self.operations).len()
    }
}

/// Look up one row, with whichever others of the operation there are. Gives
/// back what the group came to, and this row's place in it.
///
/// Fails if nothing may be sent for this caller; see [`headers::outgoing`].
pub(crate) async fn ask(
    remote: &Arc<Remote>,
    caller: Option<&GraphQLContext>,
    lookup: Lookup,
    arguments: Vec<Json>,
) -> Result<(Arc<Vec<Outcome>>, usize), String> {
    let groups = remote.lookups.of(caller);
    let (answers, at) = {
        let mut open = lock(&groups);
        let group = match open.entry(lookup) {
            Entry::Occupied(group) => group.into_mut(),
            Entry::Vacant(place) => {
                let headers = headers::outgoing(&remote.config, remote.endpoint.headers(), caller)?;
                let answers = answer(
                    Arc::clone(remote),
                    // Not the thing itself, which holds this future.
                    Arc::downgrade(&groups),
                    place.key().clone(),
                    headers,
                );
                place.insert(Group {
                    rows: IndexMap::new(),
                    joined: 0,
                    answers: answers.boxed().shared(),
                })
            }
        };
        group.joined += 1;
        let row = group.rows.entry(Json::from(arguments.clone()).to_string());
        let at = row.index();
        row.or_insert(arguments);
        (group.answers.clone(), at)
    };
    Ok((answers.await, at))
}

/// Wait until the group is complete, close it, and look its rows up.
async fn answer(
    remote: Arc<Remote>,
    groups: Weak<Groups>,
    lookup: Lookup,
    headers: HeaderMap,
) -> Arc<Vec<Outcome>> {
    // Whoever waits for this holds the groups, so they are there.
    let joined = || {
        groups.upgrade().map_or(0, |groups| {
            lock(&groups).get(&lookup).map_or(0, |group| group.joined)
        })
    };
    let (mut seen, mut quiet) = (joined(), 0);
    while quiet < QUIET {
        give_way().await;
        let now = joined();
        quiet = if now == seen { quiet + 1 } else { 0 };
        seen = now;
    }
    // Closed before anything is sent: a row that comes from here on opens
    // another.
    let closed = groups.upgrade().and_then(|groups| {
        let group = lock(&groups).remove(&lookup);
        group
    });
    let rows: Vec<Vec<Json>> = closed
        .map(|group| group.rows.into_values().collect())
        .unwrap_or_default();

    let (remote, lookup, headers) = (&remote, &lookup, &headers);
    let requests: Vec<_> = rows
        .chunks(remote.config.batch_size)
        .map(|rows| send(remote, lookup, headers, rows))
        .collect();
    let outcomes: Vec<Vec<Outcome>> = stream::iter(requests).buffered(AT_ONCE).collect().await;
    Arc::new(outcomes.into_iter().flatten().collect())
}

/// Let everything else that is ready to run go first.
///
/// [`tokio::task::yield_now`], but done only once the runtime has woken it.
/// That one is done when it is polled again, and here each row that waits
/// polls it: the rows of one list would run through any number of them before
/// the list next to it had its turn.
async fn give_way() {
    struct Woken {
        done: AtomicBool,
        waker: Waker,
    }
    impl Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.done.store(true, Ordering::Release);
            self.waker.wake_by_ref();
        }
    }

    let mut giving_way = Box::pin(tokio::task::yield_now());
    let mut woken: Option<Arc<Woken>> = None;
    std::future::poll_fn(move |cx| {
        if let Some(woken) = &woken {
            return match woken.done.load(Ordering::Acquire) {
                true => Poll::Ready(()),
                false => Poll::Pending,
            };
        }
        let waker = Arc::new(Woken {
            done: AtomicBool::new(false),
            // The shared future's own, which is the same for whoever polls it
            // and wakes them all.
            waker: cx.waker().clone(),
        });
        woken = Some(Arc::clone(&waker));
        giving_way
            .as_mut()
            .poll(&mut Context::from_waker(&Waker::from(waker)))
    })
    .await;
}

/// Look up `rows` in one request.
async fn send(
    remote: &Remote,
    lookup: &Lookup,
    headers: &HeaderMap,
    rows: &[Vec<Json>],
) -> Vec<Outcome> {
    let outgoing = lookup.write(rows);
    let answered = remote
        .endpoint
        .execute_each(&outgoing.query, outgoing.variables, headers.clone())
        .await;
    let failed = |failure: Failure| {
        // Here and not where it is answered, which would say it for each row.
        tracing::warn!(
            "Remote schema {:?} {failure} {}",
            remote.name(),
            failure.detail()
        );
        Arc::new(failure)
    };
    // An error on something that was not asked for may be about any of them.
    let answered = answered.and_then(|each| {
        let asked: HashSet<String> = (0..rows.len()).map(Lookup::alias).collect();
        match each.errors.keys().all(|field| asked.contains(field)) {
            true => Ok(each),
            false => Err(Failure::Errors(each.messages())),
        }
    });
    let mut each = match answered {
        Ok(each) => each,
        Err(failure) => {
            let failure = failed(failure);
            return rows
                .iter()
                .map(|_| Outcome::Failed(Arc::clone(&failure)))
                .collect();
        }
    };
    // Null altogether, because of the errors on some.
    let nothing = each
        .data
        .is_none()
        .then(|| Arc::new(Failure::Errors(each.messages())));
    (0..rows.len())
        .map(|at| {
            let alias = Lookup::alias(at);
            if let Some(messages) = each.errors.remove(&alias) {
                return Outcome::Refused(messages);
            }
            if let Some(failure) = &nothing {
                return Outcome::Failed(Arc::clone(failure));
            }
            let found = each.data.as_mut().and_then(|data| data.remove(&alias));
            match found
                .ok_or("a field that was asked for is missing")
                .and_then(|found| lookup.read(found))
            {
                Ok(found) => Outcome::Found(found),
                Err(reason) => Outcome::Failed(Arc::new(Failure::Malformed(reason))),
            }
        })
        .collect()
}
