//! A cache of validated tokens.
//!
//! Verifying a signature is the expensive part of authenticating a request,
//! and a client typically sends the same token on every request until it
//! expires. Caching the result turns that into a map lookup.
//!
//! The cache is keyed by the token itself rather than by a digest of it. A
//! non-cryptographic hash would let two different tokens collide onto one
//! entry, which is an authentication bypass, and a cryptographic one costs
//! about what it saves. The token is already in memory for the length of the
//! request either way.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
// `std::time` natively; on wasm32, where `Instant::now()` and
// `SystemTime::now()` panic, the JavaScript host's clock.
use web_time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::jwt::validate;
use crate::request::{anonymous, select, Selected};
use crate::{header_alone, AuthFailure, AuthResult, JwtConfig, JwtError};

/// How many validated tokens to hold before making room.
///
/// A bound is the point: without one, anything that can present tokens can
/// grow this map until the process dies.
const CAPACITY: usize = 10_000;

struct Entry {
    result: AuthResult,
    expires: Instant,
}

/// A bounded cache of validated tokens.
pub struct JwtCache {
    entries: Mutex<HashMap<String, Entry>>,
    max_lifetime: Duration,
    /// The [`crate::JwtKeys::generation`] every entry was verified under.
    ///
    /// Read and written only while `entries` is locked, so the two change
    /// together; atomic only so that `JwtCache` stays `Sync` without a second
    /// lock. When a later set of keys appears, every entry was verified
    /// against a set that is no longer in force -- possibly by a key that has
    /// just been withdrawn -- and they are all forgotten. Only ever moves
    /// forward: see [`Self::get_under`].
    keys_generation: AtomicU64,
    // How many lookups found a live entry, and how many had to verify. Plain
    // counters rather than a metric, so this crate stays free of any
    // telemetry dependency and builds for a Worker as before; a host that
    // exports metrics reads them with `stats`. Relaxed increments beside a
    // mutex every lookup already takes: the cost is lost in the lock's.
    hits: AtomicU64,
    misses: AtomicU64,
}

/// Whether a lookup in a [`JwtCache`] was answered from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CacheOutcome {
    /// A live entry for the token answered, and no signature was checked.
    Hit,
    /// The token was verified, whatever the verdict, and cached if it could
    /// be.
    Miss,
    /// Nothing to look up: the request carried no token, or its
    /// `Authorization` header was not a bearer token at all. Not counted as
    /// either of the others, so a server mostly answering anonymous requests
    /// does not read as one whose cache never hits.
    Bypassed,
}

impl CacheOutcome {
    /// `hit`, `miss` or `bypassed`: the value a span or a metric records.
    pub fn as_str(self) -> &'static str {
        match self {
            CacheOutcome::Hit => "hit",
            CacheOutcome::Miss => "miss",
            CacheOutcome::Bypassed => "bypassed",
        }
    }
}

/// How many lookups a [`JwtCache`] has answered, since it was made.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CacheStats {
    /// Answered from the cache.
    pub hits: u64,
    /// Verified, because nothing live was cached for the token.
    pub misses: u64,
}

impl JwtCache {
    /// Build a cache, or `None` if the configuration turns it off.
    ///
    /// A zero lifetime disables it, as in PostgREST -- an entry that expires
    /// the moment it is written is only overhead.
    pub fn new(enabled: bool, max_lifetime_secs: u64) -> Option<Self> {
        if !enabled || max_lifetime_secs == 0 {
            return None;
        }
        Some(Self {
            entries: Mutex::new(HashMap::new()),
            max_lifetime: Duration::from_secs(max_lifetime_secs),
            keys_generation: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        })
    }

    /// Forget every token held.
    ///
    /// Done by the cache itself whenever the key set it is used with changes;
    /// for a host that wants to revoke for some other reason.
    pub fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// The lookups answered so far, for a host to export as a metric.
    pub fn stats(&self) -> CacheStats {
        CacheStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
        }
    }

    /// Authenticate, consulting the cache.
    ///
    /// Falls through to [`crate::authenticate`] for anything not cacheable: a
    /// request with no token at all, and a token already at or past its own
    /// expiry.
    pub fn authenticate(
        &self,
        auth_header: Option<&str>,
        config: &JwtConfig,
    ) -> Result<AuthResult, JwtError> {
        self.authenticate_with_outcome(auth_header, config).0
    }

    /// [`authenticate`](Self::authenticate), saying whether the cache
    /// answered.
    ///
    /// A separate method rather than a change to that one's return type, so
    /// that every caller of it builds unchanged. The verdict is the same
    /// either way; the outcome is for a span or a metric to record.
    pub fn authenticate_with_outcome(
        &self,
        auth_header: Option<&str>,
        config: &JwtConfig,
    ) -> (Result<AuthResult, JwtError>, CacheOutcome) {
        let (result, outcome) =
            self.authenticate_request_with_outcome(&header_alone(&auth_header), config);
        (result.map_err(JwtError::from), outcome)
    }

    /// [`crate::authenticate_request`], consulting the cache, and saying
    /// whether it answered.
    pub fn authenticate_request_with_outcome(
        &self,
        headers: &[(&str, &[u8])],
        config: &JwtConfig,
    ) -> (Result<AuthResult, AuthFailure>, CacheOutcome) {
        let selected = match select(headers, config) {
            Ok(Some(selected)) => selected,
            Ok(None) => return (anonymous(config), CacheOutcome::Bypassed),
            Err(e) => return (Err(e), CacheOutcome::Bypassed),
        };
        // One of several configurations verified it, and the answer is that
        // one's: another reads the same token's claims elsewhere, or would
        // refuse it. So which it was is part of the key.
        let key = match config.alternatives.is_empty() {
            true => Cow::Borrowed(selected.token),
            false => Cow::Owned(format!("{} {}", selected.index, selected.token)),
        };

        // Read before the token is verified, and checked again when the entry
        // is written: a set replaced in between was not the one it was
        // verified against.
        // Of every configuration, since the cache holds tokens of each:
        // generations are numbered across key sets, so replacing any set
        // makes this larger.
        let generation = config
            .all()
            .filter_map(|config| config.keys.as_ref())
            .map(crate::JwtKeys::generation)
            .max()
            .unwrap_or(0);

        if let Some(hit) = self.get_under(&key, generation) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return (Ok(hit), CacheOutcome::Hit);
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        (
            self.verify_and_store(&key, &selected, generation),
            CacheOutcome::Miss,
        )
    }

    /// Verify a token nothing live was cached for, and cache the result if
    /// it may be, unless the keys have moved on from `generation` meanwhile.
    fn verify_and_store(
        &self,
        key: &str,
        selected: &Selected<'_>,
        generation: u64,
    ) -> Result<AuthResult, AuthFailure> {
        let result = validate(selected.token, selected.config)?;

        // Never hold an entry past the token's own expiry: doing so would keep
        // answering with a token the issuer has already ended. `exp` bounds the
        // lifetime, it does not extend it. A token past it and still within
        // `JwtConfig::allowed_skew` is verified each time.
        let ttl = match remaining_lifetime(&result) {
            // No `exp` at all. Such a token does not expire, so the configured
            // maximum is the only bound there is.
            Expiry::Absent => self.max_lifetime,
            Expiry::In(remaining) if remaining.is_zero() => return Ok(result),
            Expiry::In(remaining) => self.max_lifetime.min(remaining),
            // An `exp` we cannot read is not the same as no `exp`, and must not
            // fall through to the configured maximum: that would keep serving
            // a token for up to an hour after it expired. Refuse to cache and
            // let every request verify it.
            Expiry::Unreadable => return Ok(result),
        };

        self.insert_under(key.to_string(), result.clone(), ttl, generation);
        Ok(result)
    }

    /// [`Self::get`], first forgetting everything if `generation` is a later
    /// set of keys than the entries were verified under.
    ///
    /// An earlier `generation` changes nothing: it was read by a request that
    /// began before the keys were replaced. Moving the cache back to it would
    /// let another such request, still verifying against the old set, cache
    /// what that set -- and perhaps a key just withdrawn from it -- admitted.
    /// The entries already there were verified under the later set, and
    /// answer it as well as any.
    fn get_under(&self, token: &str, generation: u64) -> Option<AuthResult> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if generation > self.keys_generation.load(Ordering::Relaxed) {
            entries.clear();
            self.keys_generation.store(generation, Ordering::Relaxed);
        }
        Self::lookup(&mut entries, token)
    }

    /// [`Self::insert`], unless the entries are by now those of another
    /// generation of keys -- the token was verified against a set that has
    /// since been replaced, and is verified again next time.
    ///
    /// Checked under the same lock the entry is written under, so a request
    /// that saw the new keys -- and cleared the entries -- cannot have an
    /// entry from the old ones written after it.
    fn insert_under(&self, token: String, result: AuthResult, ttl: Duration, generation: u64) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if self.keys_generation.load(Ordering::Relaxed) != generation {
            return;
        }
        Self::store(&mut entries, token, result, ttl);
    }

    #[cfg(test)]
    fn get(&self, token: &str) -> Option<AuthResult> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        Self::lookup(&mut entries, token)
    }

    fn lookup(entries: &mut HashMap<String, Entry>, token: &str) -> Option<AuthResult> {
        let entry = entries.get(token)?;
        if entry.expires > Instant::now() {
            return Some(entry.result.clone());
        }
        entries.remove(token);
        None
    }

    #[cfg(test)]
    fn insert(&self, token: String, result: AuthResult, ttl: Duration) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        Self::store(&mut entries, token, result, ttl);
    }

    fn store(
        entries: &mut HashMap<String, Entry>,
        token: String,
        result: AuthResult,
        ttl: Duration,
    ) {
        let now = Instant::now();

        if entries.len() >= CAPACITY {
            entries.retain(|_, e| e.expires > now);
            // Everything still live and still at capacity. Dropping the lot is
            // crude but bounded, and the cost of a miss is one verification.
            if entries.len() >= CAPACITY {
                entries.clear();
            }
        }

        entries.insert(
            token,
            Entry {
                result,
                expires: now + ttl,
            },
        );
    }
}

/// What the token's own `exp` claim says about how long it has left.
enum Expiry {
    /// No `exp` claim. The token does not expire.
    Absent,
    /// It expires this long from now; zero if it already has.
    In(Duration),
    /// There is an `exp`, and it is not a number this can read. Distinct from
    /// `Absent` on purpose -- see the caller.
    Unreadable,
}

/// Read `exp`, which RFC 7519 defines as a NumericDate and explicitly allows
/// to carry a fraction. `as_i64` alone returns `None` for `1735689600.5`, and
/// treating that as "no expiry" is how an expired token stays cached.
fn remaining_lifetime(result: &AuthResult) -> Expiry {
    let Some(exp) = result.claims.get("exp") else {
        return Expiry::Absent;
    };

    let exp_secs = match exp.as_i64() {
        Some(n) => n,
        // Truncating towards zero is the conservative direction: it can only
        // make the cached lifetime shorter.
        None => match exp.as_f64() {
            Some(f) if f.is_finite() => f.trunc() as i64,
            _ => return Expiry::Unreadable,
        },
    };

    let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return Expiry::Unreadable;
    };

    Expiry::In(Duration::from_secs(
        exp_secs.saturating_sub(now.as_secs() as i64).max(0) as u64,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::SecretKey;
    use serde_json::json;

    fn result_with(claims: serde_json::Value) -> AuthResult {
        AuthResult {
            role: "web_user".to_string(),
            claims: claims
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        }
    }

    #[test]
    fn disabled_by_flag_or_by_zero_lifetime() {
        assert!(JwtCache::new(false, 3600).is_none());
        assert!(JwtCache::new(true, 0).is_none());
        assert!(JwtCache::new(true, 1).is_some());
    }

    #[test]
    fn a_hit_is_returned_and_an_expired_entry_is_not() {
        let cache = JwtCache::new(true, 3600).unwrap();
        let result = result_with(json!({"sub": "alice"}));

        cache.insert("tok".to_string(), result.clone(), Duration::from_secs(60));
        assert_eq!(cache.get("tok").unwrap().role, "web_user");

        // Already expired when written.
        cache.insert("stale".to_string(), result, Duration::from_secs(0));
        assert!(cache.get("stale").is_none());
        // ...and reading it removed it.
        assert!(!cache.entries.lock().unwrap().contains_key("stale"));
    }

    fn now_secs() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    #[test]
    fn exp_bounds_the_lifetime_but_does_not_extend_it() {
        let soon = now_secs() + 30;
        let Expiry::In(remaining) = remaining_lifetime(&result_with(json!({"exp": soon}))) else {
            panic!("an integer exp should be readable");
        };
        assert!(remaining <= Duration::from_secs(30));
        assert!(remaining > Duration::from_secs(25));

        // A token already expired has nothing left, so it is not cached.
        let Expiry::In(none_left) = remaining_lifetime(&result_with(json!({"exp": soon - 600})))
        else {
            panic!("an integer exp should be readable");
        };
        assert!(none_left.is_zero());

        // No `exp` at all is not "forever" -- the caller applies its maximum.
        assert!(matches!(
            remaining_lifetime(&result_with(json!({"sub": "alice"}))),
            Expiry::Absent
        ));
    }

    #[test]
    fn a_fractional_exp_is_read_rather_than_treated_as_absent() {
        // RFC 7519 allows a NumericDate to carry a fraction, and `as_i64`
        // returns None for one. Reading it as `Absent` would give the entry
        // the full configured lifetime and keep serving the token for up to an
        // hour after it expired.
        let soon = now_secs() as f64 + 30.5;
        let Expiry::In(remaining) = remaining_lifetime(&result_with(json!({"exp": soon}))) else {
            panic!("a fractional exp must not read as absent or unreadable");
        };
        assert!(remaining <= Duration::from_secs(31));
        assert!(remaining > Duration::from_secs(25));

        // And one already past still reads as nothing left.
        let past = now_secs() as f64 - 600.5;
        let Expiry::In(none_left) = remaining_lifetime(&result_with(json!({"exp": past}))) else {
            panic!("a fractional exp must not read as absent or unreadable");
        };
        assert!(none_left.is_zero());
    }

    #[test]
    fn an_exp_that_is_not_a_number_is_unreadable_not_absent() {
        // The distinction is the whole point: `Absent` means "does not
        // expire", and applying that to a token that does expire is the bug.
        for value in [json!({"exp": "soon"}), json!({"exp": null})] {
            assert!(
                matches!(
                    remaining_lifetime(&result_with(value.clone())),
                    Expiry::Unreadable
                ),
                "{value:?}"
            );
        }
    }

    #[test]
    fn a_token_with_an_unreadable_exp_is_not_cached() {
        let cache = JwtCache::new(true, 3600).unwrap();
        // Nothing was inserted for it, so a later lookup misses and the token
        // is verified again rather than served from a stale entry.
        assert!(cache.get("tok").is_none());
        assert!(cache.entries.lock().unwrap().is_empty());
    }

    #[test]
    fn a_lookup_says_whether_the_cache_answered() {
        let config = JwtConfig {
            keys: crate::JwtKeys::from_config(Some("reallyreallyreallyreallyverysafe"), false)
                .unwrap(),
            ..JwtConfig::default()
        };
        let token = jsonwebtoken::encode(
            &jsonwebtoken::Header::default(),
            &json!({"role": "web_user", "exp": now_secs() + 600}),
            &jsonwebtoken::EncodingKey::from_secret(b"reallyreallyreallyreallyverysafe")
                .secret_key()
                .unwrap(),
        )
        .unwrap();
        let header = format!("Bearer {token}");
        let cache = JwtCache::new(true, 3600).unwrap();

        let (first, outcome) = cache.authenticate_with_outcome(Some(&header), &config);
        assert_eq!(first.unwrap().role, "web_user");
        assert_eq!(outcome, CacheOutcome::Miss);
        let (second, outcome) = cache.authenticate_with_outcome(Some(&header), &config);
        assert_eq!(second.unwrap().role, "web_user");
        assert_eq!(outcome, CacheOutcome::Hit);

        // No token is neither: there was nothing to look up.
        let (_, outcome) = cache.authenticate_with_outcome(None, &config);
        assert_eq!(outcome, CacheOutcome::Bypassed);

        // A refused token is a miss too -- it was looked up and verified.
        let (refused, outcome) = cache.authenticate_with_outcome(Some("Bearer nope"), &config);
        assert!(refused.is_err());
        assert_eq!(outcome, CacheOutcome::Miss);

        assert_eq!(cache.stats(), CacheStats { hits: 1, misses: 2 });
        // The old method answers alike, and is counted alike.
        assert!(cache.authenticate(Some(&header), &config).is_ok());
        assert_eq!(cache.stats().hits, 2);
    }

    /// Two requests that read the generation before the keys were replaced,
    /// interleaved with one that read it after: the first must not put the
    /// cache back on the old set, or the second -- verified against the old
    /// set -- would be cached under it.
    #[test]
    fn a_request_from_before_a_rotation_cannot_bring_the_old_keys_back() {
        let cache = JwtCache::new(true, 3600).unwrap();
        let (old, new) = (1, 2);
        let ttl = Duration::from_secs(60);

        assert!(cache.get_under("after", new).is_none());
        cache.insert_under("after".into(), result_with(json!({})), ttl, new);

        // A request that read `old`: it looks up, and finds what `new` cached.
        assert!(cache.get_under("before", old).is_none());
        assert!(cache.get_under("after", old).is_some());
        // Another that read `old` and verified against the old set.
        cache.insert_under("withdrawn".into(), result_with(json!({})), ttl, old);
        assert!(cache.get_under("withdrawn", new).is_none());
        assert!(cache.get_under("after", new).is_some());
    }

    /// A set made later, by any handle, is a later generation.
    #[test]
    fn generations_only_increase() {
        let a = crate::JwtKeys::from_config(Some("reallyreallyreallyreallyverysafe"), false)
            .unwrap()
            .unwrap();
        let first = a.generation();
        assert!(first > 0);
        let b = crate::JwtKeys::from_config(Some("reallyreallyreallyreallyverysafe"), false)
            .unwrap()
            .unwrap();
        assert!(b.generation() > first);
        a.replace(crate::KeySet::from_secret("anotheranotheranotheranother1234", false).unwrap());
        assert!(a.generation() > b.generation());
    }

    #[test]
    fn the_cache_is_bounded() {
        let cache = JwtCache::new(true, 3600).unwrap();
        let result = result_with(json!({"sub": "alice"}));
        for i in 0..CAPACITY + 50 {
            cache.insert(format!("tok{i}"), result.clone(), Duration::from_secs(600));
        }
        assert!(cache.entries.lock().unwrap().len() <= CAPACITY);
    }
}
