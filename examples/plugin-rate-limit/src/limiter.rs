//! The limit itself: a fixed window per client, and nothing about HTTP.
//!
//! Every method that depends on the time is given it, so a test says what
//! time it is instead of sleeping until it is.
//!
//! A fixed window is the simplest limit to read, and has a known fault: a
//! client that spends one window's requests at its end and the next one's at
//! its start gets twice the limit in a moment. A token bucket does not.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Whose requests are counted together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClientKey {
    /// A hash of the `Authorization` header, never the header itself: a map
    /// of live tokens is not something to keep in memory for a counter.
    Credential(u64),
    /// The address of a client that sent no credential.
    Peer(IpAddr),
    /// Everyone there is nothing better to tell apart by.
    Shared,
}

/// What became of one request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allowed,
    /// Over the limit, until the client's window ends this much later.
    Refused {
        retry_after: Duration,
    },
}

/// The counters, as the status route reports them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Snapshot {
    /// Clients with a window in memory, ended ones not yet evicted included.
    pub clients: usize,
    /// Requests let through since the server started.
    pub allowed: u64,
    /// Requests refused since the server started.
    pub refused: u64,
}

struct Window {
    started: Instant,
    count: u32,
}

#[derive(Default)]
struct Counters {
    windows: HashMap<ClientKey, Window>,
    allowed: u64,
    refused: u64,
}

/// At most `limit` requests per client in each `window`.
pub struct Limiter {
    limit: u32,
    window: Duration,
    max_clients: usize,
    counters: Mutex<Counters>,
}

impl Limiter {
    /// `max_clients` bounds the memory a caller can take by inventing keys.
    /// Past it, a client not already known is counted under
    /// [`ClientKey::Shared`] until [`Limiter::evict_stale`] makes room.
    pub fn new(limit: u32, window: Duration, max_clients: usize) -> Self {
        Limiter {
            limit,
            window,
            max_clients,
            counters: Mutex::new(Counters::default()),
        }
    }

    pub fn limit(&self) -> u32 {
        self.limit
    }

    pub fn window(&self) -> Duration {
        self.window
    }

    /// Count a request made by `key` at `now`, and say whether to serve it.
    pub fn check(&self, key: ClientKey, now: Instant) -> Decision {
        let mut guard = self.counters();
        let counters = &mut *guard;

        let full = counters.windows.len() >= self.max_clients;
        let key = match full && !counters.windows.contains_key(&key) {
            true => ClientKey::Shared,
            false => key,
        };

        let window = counters.windows.entry(key).or_insert(Window {
            started: now,
            count: 0,
        });
        // `saturating`, here and below: two threads can read the clock in one
        // order and take the lock in the other, so `now` may be the earlier.
        let mut elapsed = now.saturating_duration_since(window.started);
        if elapsed >= self.window {
            *window = Window {
                started: now,
                count: 0,
            };
            elapsed = Duration::ZERO;
        }

        if window.count >= self.limit {
            counters.refused += 1;
            return Decision::Refused {
                retry_after: self.window - elapsed,
            };
        }
        window.count += 1;
        counters.allowed += 1;
        Decision::Allowed
    }

    /// Forget every client whose window has ended by `now`, and say how many.
    ///
    /// Changes no decision about them: a client that comes back starts a new
    /// window either way.
    pub fn evict_stale(&self, now: Instant) -> usize {
        let mut counters = self.counters();
        let before = counters.windows.len();
        counters
            .windows
            .retain(|_, window| now.saturating_duration_since(window.started) < self.window);
        before - counters.windows.len()
    }

    pub fn snapshot(&self) -> Snapshot {
        let counters = self.counters();
        Snapshot {
            clients: counters.windows.len(),
            allowed: counters.allowed,
            refused: counters.refused,
        }
    }

    /// A poisoned lock is taken anyway. The worst a panic can have left behind
    /// is a miscounted request, which is no reason to fail every later one.
    fn counters(&self) -> MutexGuard<'_, Counters> {
        self.counters.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Duration = Duration::from_secs(60);
    const ALICE: ClientKey = ClientKey::Credential(1);
    const BOB: ClientKey = ClientKey::Credential(2);
    const CAROL: ClientKey = ClientKey::Credential(3);

    fn refused(seconds: u64) -> Decision {
        Decision::Refused {
            retry_after: Duration::from_secs(seconds),
        }
    }

    #[test]
    fn requests_over_the_limit_are_refused_until_the_window_ends() {
        let limiter = Limiter::new(2, WINDOW, 10);
        let start = Instant::now();
        assert_eq!(limiter.check(ALICE, start), Decision::Allowed);
        assert_eq!(limiter.check(ALICE, start), Decision::Allowed);
        assert_eq!(limiter.check(ALICE, start), refused(60));
        let later = start + Duration::from_secs(45);
        assert_eq!(limiter.check(ALICE, later), refused(15));
        assert_eq!(limiter.check(ALICE, start + WINDOW), Decision::Allowed);
    }

    #[test]
    fn clients_are_counted_apart() {
        let limiter = Limiter::new(1, WINDOW, 10);
        let now = Instant::now();
        assert_eq!(limiter.check(ALICE, now), Decision::Allowed);
        assert_eq!(limiter.check(BOB, now), Decision::Allowed);
        assert_eq!(limiter.check(ALICE, now), refused(60));
    }

    #[test]
    fn only_ended_windows_are_evicted() {
        let limiter = Limiter::new(1, WINDOW, 10);
        let start = Instant::now();
        limiter.check(ALICE, start);
        limiter.check(BOB, start + Duration::from_secs(30));
        assert_eq!(limiter.evict_stale(start + WINDOW), 1);
        // Bob's window is still open, and still spent.
        assert_eq!(limiter.check(BOB, start + WINDOW), refused(30));
    }

    #[test]
    fn new_clients_share_a_window_once_the_map_is_full() {
        let limiter = Limiter::new(1, WINDOW, 1);
        let start = Instant::now();
        assert_eq!(limiter.check(ALICE, start), Decision::Allowed);
        assert_eq!(limiter.check(BOB, start), Decision::Allowed);
        assert_eq!(limiter.check(CAROL, start), refused(60));
        // The one it knows, and the shared one: inventing keys adds no more.
        assert_eq!(limiter.snapshot().clients, 2);

        limiter.evict_stale(start + WINDOW);
        assert_eq!(limiter.check(CAROL, start + WINDOW), Decision::Allowed);
        assert_eq!(limiter.check(CAROL, start + WINDOW), refused(60));
    }

    #[test]
    fn a_clock_read_out_of_order_does_not_panic() {
        let limiter = Limiter::new(1, WINDOW, 10);
        let start = Instant::now();
        limiter.check(ALICE, start + Duration::from_secs(1));
        assert_eq!(limiter.check(ALICE, start), refused(60));
        assert_eq!(limiter.evict_stale(start), 0);
    }

    #[test]
    fn the_snapshot_counts_what_was_decided() {
        let limiter = Limiter::new(1, WINDOW, 10);
        let now = Instant::now();
        limiter.check(ALICE, now);
        limiter.check(ALICE, now);
        limiter.check(BOB, now);
        let expected = Snapshot {
            clients: 2,
            allowed: 2,
            refused: 1,
        };
        assert_eq!(limiter.snapshot(), expected);
    }
}
