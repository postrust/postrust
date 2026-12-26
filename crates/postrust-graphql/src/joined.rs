//! Reading the rows of a table once for the many objects of an operation.
//!
//! A field made by [`SchemaExtender::rows_field`](crate::extension::SchemaExtender::rows_field)
//! is resolved once for each object it is on, and each of those waits here
//! for the rest. The first to come for a field of the operation opens a
//! group; the others add their key to it, and all of them wait for one future
//! that closes the group when it is complete. One of them then reads the rows
//! of every key in a single query, and each takes its own.
//!
//! **When is it complete?** Nothing says how many objects there are. But the
//! objects of a list are resolved side by side and in one task, so whatever
//! can still reach the group without waiting for something else does so
//! before the task has nothing left to do. The future gives way until that
//! has been the case [`QUIET`] times over and nothing has joined. There is no
//! timer in it: with nothing else to run, a group of one is read at once. An
//! object that comes later, because it had something else to wait for, opens
//! another group. So a wrong guess costs a query, and never an answer.
//!
//! **Who reads?** Whichever of those waiting gets there first: the query is
//! made from the request a resolver holds, which cannot leave it. If that
//! one is dropped part way, the next takes over.
//!
//! **Whose rows?** One operation's: the groups hang from its
//! [`GraphQLContext`](crate::context::GraphQLContext), and nothing is kept
//! once a group is closed, so a subscription asks again at each refresh.

use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::IndexMap;
use serde_json::Value;
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll, Wake, Waker};

/// How many times in a row nothing may have joined a group before it is read.
const QUIET: usize = 2;

/// The keys of a closed group, each once, in the order they came.
pub(crate) type Keys = Arc<Vec<Vec<Value>>>;

/// The rows of each key of a group, in the order of its [`Keys`].
pub(crate) type Rows = Result<Arc<Vec<Vec<Value>>>, async_graphql::Error>;

/// Which field of the operation: the field as it was made, and where the
/// operation's text selects it. One selection has one set of arguments, so
/// every object it is resolved on wants the same query but for its key.
pub(crate) type Place = (usize, usize, usize);

struct Group {
    /// By their own text: objects with the same key are read once.
    keys: IndexMap<String, Vec<Value>>,
    /// How often an object has joined, those with the key of another
    /// included: more like it may be on the way behind one of those too.
    joined: usize,
    closed: Shared<BoxFuture<'static, Keys>>,
    rows: Arc<tokio::sync::OnceCell<Rows>>,
}

/// The open groups of one operation.
#[derive(Default)]
pub struct Joins(Mutex<HashMap<Place, Group>>);

impl std::fmt::Debug for Joins {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Joins")
    }
}

/// An object's part in a group.
pub(crate) struct Joined {
    /// Done when the group is closed, with its keys.
    pub(crate) closed: Shared<BoxFuture<'static, Keys>>,
    /// Where the rows are put by whoever reads them.
    pub(crate) rows: Arc<tokio::sync::OnceCell<Rows>>,
    /// Which of the keys is this object's.
    pub(crate) at: usize,
}

/// Nothing is left half done by a panic while one is held.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Joins {
    /// Add an object's key to the group of `place`, opening it if there is
    /// none.
    pub(crate) fn join(self: &Arc<Self>, place: Place, key: Vec<Value>) -> Joined {
        let mut open = lock(&self.0);
        let group = match open.entry(place) {
            Entry::Occupied(group) => group.into_mut(),
            Entry::Vacant(vacant) => vacant.insert(Group {
                keys: IndexMap::new(),
                joined: 0,
                // Not the thing itself, which holds this future.
                closed: close(Arc::downgrade(self), place).boxed().shared(),
                rows: Arc::default(),
            }),
        };
        group.joined += 1;
        let entry = group.keys.entry(Value::from(key.clone()).to_string());
        let at = entry.index();
        entry.or_insert(key);
        Joined {
            closed: group.closed.clone(),
            rows: Arc::clone(&group.rows),
            at,
        }
    }
}

/// Wait until the group is complete, and close it: an object that comes from
/// here on opens another.
async fn close(joins: Weak<Joins>, place: Place) -> Keys {
    // Whoever waits for this holds the groups, so they are there.
    let joined = || {
        joins.upgrade().map_or(0, |joins| {
            lock(&joins.0).get(&place).map_or(0, |group| group.joined)
        })
    };
    let (mut seen, mut quiet) = (joined(), 0);
    while quiet < QUIET {
        give_way().await;
        let now = joined();
        quiet = if now == seen { quiet + 1 } else { 0 };
        seen = now;
    }
    let closed = joins
        .upgrade()
        .and_then(|joins| lock(&joins.0).remove(&place));
    Arc::new(
        closed
            .map(|group| group.keys.into_values().collect())
            .unwrap_or_default(),
    )
}

/// Let everything else that is ready to run go first.
///
/// [`tokio::task::yield_now`], but done only once the runtime has woken it.
/// That one is done when it is polled again, and here each object that waits
/// polls it: the objects of one list would run through any number of them
/// before the list next to it had its turn.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_objects_of_a_list_are_one_group_and_a_key_is_read_once() {
        let joins = Arc::new(Joins::default());
        let place = (1, 2, 3);
        let ask = |key: i64| {
            let joins = Arc::clone(&joins);
            async move {
                let joined = joins.join(place, vec![Value::from(key)]);
                (joined.closed.await, joined.at)
            }
        };
        let (a, b, c, other) = tokio::join!(ask(7), ask(8), ask(7), async {
            let joined = joins.join((9, 9, 9), vec![Value::from(1)]);
            joined.closed.await
        });
        assert_eq!(*a.0, vec![vec![Value::from(7)], vec![Value::from(8)]]);
        assert!(Arc::ptr_eq(&a.0, &b.0) && Arc::ptr_eq(&a.0, &c.0));
        assert_eq!((a.1, b.1, c.1), (0, 1, 0));
        assert_eq!(*other, vec![vec![Value::from(1)]]);
        // Closed, so the next to come opens another.
        assert!(lock(&joins.0).is_empty());
        let later = ask(9).await;
        assert_eq!(*later.0, vec![vec![Value::from(9)]]);
    }
}
