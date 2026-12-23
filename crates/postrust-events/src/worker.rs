//! Claiming, delivering, retrying.
//!
//! Rows are claimed with `FOR UPDATE SKIP LOCKED`, so several replicas can run
//! a worker each and an event is attempted by one of them at a time. Order
//! across rows is not promised; Hasura makes the same choice.
//!
//! No transaction is open while a webhook is waited for. Claiming a row sets
//! `locked_until` on it and commits; the lease outlasts the delivery's timeout,
//! and when a worker dies holding one it runs out and another worker takes the
//! row.
//!
//! Each trigger has a loop of its own with its own limit on deliveries in
//! flight, so a webhook that hangs holds up its own events and no one else's.

use crate::config::{self, ConfigError, EventTrigger, RetryPolicy};
use crate::outbound;
use crate::payload::Event;
use chrono::{DateTime, Utc};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::Url;
use serde_json::{json, Value};
use sqlx::postgres::PgListener;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

/// How often a trigger looks for due events without being woken: how late a
/// retry can be, and how long an event waits when its notification was lost.
const POLL: Duration = Duration::from_secs(5);

/// How long to wait before listening again after the connection failed.
const RECONNECT: Duration = Duration::from_secs(5);

/// Deliveries of one trigger in flight at once, in one worker.
const CONCURRENCY: usize = 10;

/// What a lease has beyond the delivery's timeout, for recording the attempt.
const LEASE_SLACK: Duration = Duration::from_secs(30);

/// How much of a response is kept in the invocation log.
const EXCERPT_BYTES: usize = 4096;

/// The shortest URL part or header value looked for in a response to mask it.
/// A shorter one is no credential, and masking `true` or `shop` wherever it
/// appears would make the response unreadable.
const MASK_MIN_BYTES: usize = 8;

/// Delivers events for a set of triggers. Cheap to clone.
#[derive(Clone)]
pub struct Worker {
    client: reqwest::Client,
    targets: Vec<Arc<Target>>,
}

/// A trigger with everything a delivery needs worked out.
struct Target {
    name: String,
    url: Url,
    headers: HeaderMap,
    retry: RetryPolicy,
}

impl Worker {
    /// A worker for `triggers`, with the environment variables they name read
    /// now. Fails when a trigger is not valid or a variable is not set.
    pub fn new(triggers: Vec<EventTrigger>) -> Result<Self, ConfigError> {
        config::validate(&triggers)?;
        let targets = triggers
            .iter()
            .map(|trigger| Target::resolve(trigger, |name| std::env::var(name).ok()).map(Arc::new))
            .collect::<Result<_, _>>()?;
        Ok(Worker {
            client: outbound::client()?,
            targets,
        })
    }

    /// Deliver events until the pool is closed or the future is dropped.
    ///
    /// Woken by `NOTIFY` on [`crate::WAKE_CHANNEL`], and by a slow poll for
    /// what a notification cannot carry: a retry that has come due, and events
    /// captured while this worker was not listening.
    ///
    /// Holds one connection of `pool` for the listening. Dropping the future
    /// abandons the deliveries in flight; their events are delivered again
    /// once their leases run out.
    pub async fn run(self, pool: PgPool) {
        if self.targets.is_empty() {
            info!("No event triggers configured, so no events to deliver");
            return;
        }

        let mut wakes = HashMap::with_capacity(self.targets.len());
        // Aborts what it holds when it is dropped, so the loops end with this.
        let mut loops = JoinSet::new();
        for target in self.targets {
            let wake = Arc::new(Notify::new());
            wakes.insert(target.name.clone(), Arc::clone(&wake));
            loops.spawn(deliver_all(pool.clone(), self.client.clone(), target, wake));
        }
        listen(&pool, &wakes).await;
    }
}

impl Target {
    /// `variable` looks an environment variable up; a parameter so that a test
    /// need not change the process's own.
    fn resolve(
        trigger: &EventTrigger,
        variable: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, ConfigError> {
        let value = |literal: &Option<String>, from_env: &Option<String>| match (literal, from_env)
        {
            (Some(literal), None) => Ok(Some(literal.clone())),
            (None, Some(name)) => {
                variable(name)
                    .map(Some)
                    .ok_or_else(|| ConfigError::MissingVariable {
                        trigger: trigger.name.clone(),
                        variable: name.clone(),
                    })
            }
            _ => Ok(None),
        };

        let webhook = value(&trigger.webhook, &trigger.webhook_from_env)?
            .ok_or_else(|| ConfigError::WebhookSource(trigger.name.clone()))?;
        let url = outbound::parse_webhook(&trigger.name, &webhook)?;

        let mut headers = HeaderMap::with_capacity(trigger.headers.len());
        for header in &trigger.headers {
            let text = value(&header.value, &header.value_from_env)?.ok_or_else(|| {
                ConfigError::HeaderSource {
                    trigger: trigger.name.clone(),
                    header: header.name.clone(),
                }
            })?;
            let invalid = || ConfigError::InvalidHeader {
                trigger: trigger.name.clone(),
                header: header.name.clone(),
            };
            let name = HeaderName::try_from(header.name.as_str()).map_err(|_| invalid())?;
            let mut text = HeaderValue::try_from(text).map_err(|_| invalid())?;
            text.set_sensitive(true);
            headers.append(name, text);
        }

        Ok(Target {
            name: trigger.name.clone(),
            url,
            headers,
            retry: trigger.retry_conf,
        })
    }

    /// What a webhook that echoes its request would have us log, and the admin
    /// routes show: the URL, its path and query, and the headers' values, with
    /// the credential of a `Bearer x` also on its own. The longest first, so
    /// that one inside another does not keep the outer from being found.
    ///
    /// Matched as sent. A response that encodes them differently, or repeats
    /// one in pieces, is not recognised.
    fn secrets(&self) -> Vec<Vec<u8>> {
        let path = self.url.path();
        let mut secrets: Vec<Vec<u8>> = [
            Some(self.url.as_str().to_string()),
            self.url.query().map(|query| format!("{path}?{query}")),
            Some(path.to_string()),
            self.url.query().map(str::to_string),
            self.url.password().map(str::to_string),
        ]
        .into_iter()
        .flatten()
        .map(String::into_bytes)
        .collect();
        for value in self.headers.values() {
            let value = value.as_bytes();
            secrets.push(value.to_vec());
            if let Some(space) = value.iter().position(|&b| b == b' ') {
                secrets.push(value[space + 1..].to_vec());
            }
        }
        secrets.retain(|secret| secret.len() >= MASK_MIN_BYTES);
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
        secrets
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(self.retry.timeout_sec)
    }
}

// ---------------------------------------------------------------------------
// What to do after an attempt. No IO.
// ---------------------------------------------------------------------------

/// How an attempt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Attempt {
    /// The status answered, or `None` when there was no answer.
    status: Option<u16>,
    /// The start of the response, or why there was none.
    response: String,
}

impl Attempt {
    fn delivered(&self) -> bool {
        matches!(self.status, Some(200..=299))
    }
}

/// What becomes of an event after an attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    Delivered,
    Retry { after: Duration },
    Dead,
}

/// `tries` is how many attempts there were before this one. The first attempt
/// is not a retry, so an event gets `num_retries + 1` in all.
fn next(delivered: bool, tries: u32, retry: &RetryPolicy) -> Next {
    if delivered {
        Next::Delivered
    } else if tries < retry.num_retries {
        Next::Retry {
            after: Duration::from_secs(retry.interval_sec),
        }
    } else {
        Next::Dead
    }
}

/// How long a claimed event is this worker's.
fn lease(retry: &RetryPolicy) -> Duration {
    Duration::from_secs(retry.timeout_sec) + LEASE_SLACK
}

/// Overwrite each of `secrets` in `body`, keeping its length, so that a cut
/// made afterwards falls where it would have.
fn mask(body: &mut [u8], secrets: &[Vec<u8>]) {
    for secret in secrets {
        if secret.is_empty() {
            continue;
        }
        let mut at = 0;
        while at + secret.len() <= body.len() {
            if body[at..].starts_with(secret) {
                body[at..at + secret.len()].fill(b'*');
                at += secret.len();
            } else {
                at += 1;
            }
        }
    }
}

/// The start of a response body as text PostgreSQL will store: it has no NUL.
fn excerpt(body: &[u8]) -> String {
    String::from_utf8_lossy(&body[..body.len().min(EXCERPT_BYTES)]).replace('\0', "\u{FFFD}")
}

// ---------------------------------------------------------------------------
// IO.
// ---------------------------------------------------------------------------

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

/// One trigger's loop: claim what is due, deliver it, wait for more.
async fn deliver_all(
    pool: PgPool,
    client: reqwest::Client,
    target: Arc<Target>,
    wake: Arc<Notify>,
) {
    let mut in_flight = JoinSet::new();
    loop {
        let free = CONCURRENCY - in_flight.len();
        match claim(&pool, &target, free).await {
            Ok(claimed) => {
                for claimed in claimed {
                    in_flight.spawn(deliver(
                        pool.clone(),
                        client.clone(),
                        Arc::clone(&target),
                        claimed,
                    ));
                }
            }
            Err(sqlx::Error::PoolClosed) => return,
            Err(e) => error!(
                trigger = %target.name,
                "Could not claim events: {e}. Has the SQL from postrust_events::sql been \
                 applied, and the server's role granted access?"
            ),
        }

        // With every slot taken there is nothing to do until one is free, and
        // then there may well be more due. Otherwise everything due has been
        // claimed, and an attempt finishing says nothing about new events.
        let full = in_flight.len() == CONCURRENCY;
        let poll_at = Instant::now() + POLL;
        loop {
            tokio::select! {
                _ = wake.notified(), if !full => break,
                _ = tokio::time::sleep_until(poll_at), if !full => break,
                Some(finished) = in_flight.join_next() => {
                    if let Err(e) = finished {
                        error!(trigger = %target.name, "A delivery failed: {e}");
                    }
                    if full {
                        break;
                    }
                }
            }
        }
    }
}

/// An event this worker may deliver, until `locked_until`.
struct Claimed {
    event: Event,
    /// Also tells this claim from a later one of the same event.
    locked_until: DateTime<Utc>,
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

/// Take up to `limit` due events of `target`, for as long as its lease.
async fn claim(pool: &PgPool, target: &Target, limit: usize) -> Result<Vec<Claimed>, sqlx::Error> {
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
    .bind(&target.name)
    .bind(limit as i64)
    .bind(lease(&target.retry).as_secs_f64())
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(
            |(
                id,
                schema,
                table,
                op,
                old,
                new,
                session_variables,
                created_at,
                tries,
                locked_until,
            )| {
                Claimed {
                    event: Event {
                        id,
                        trigger: target.name.clone(),
                        schema,
                        table,
                        op,
                        old,
                        new,
                        session_variables,
                        created_at,
                        tries: tries.max(0) as u32,
                    },
                    locked_until,
                }
            },
        )
        .collect())
}

/// Attempt one event and record how it went.
async fn deliver(pool: PgPool, client: reqwest::Client, target: Arc<Target>, claimed: Claimed) {
    let event = &claimed.event;
    let body = event.body(target.retry.num_retries);
    let attempt = post(&client, &target, &body).await;
    let next = next(attempt.delivered(), event.tries, &target.retry);

    // `status` is absent where there was no answer. What the webhook said is in
    // the invocation log and not here: it can repeat the row it was sent.
    let (trigger, event_id) = (&target.name, event.id);
    let (number, status) = (event.tries.saturating_add(1), attempt.status);
    match next {
        Next::Delivered => {
            debug!(%trigger, %event_id, attempt = number, status, "Event delivered")
        }
        Next::Retry { after } => warn!(
            %trigger,
            %event_id,
            attempt = number,
            status,
            retry_in_sec = after.as_secs(),
            "Event not delivered; it will be tried again"
        ),
        Next::Dead => error!(
            %trigger,
            %event_id,
            attempt = number,
            status,
            "Event not delivered and out of retries; giving up"
        ),
    }

    if let Err(e) = record(&pool, &target, &claimed, body, &attempt, next).await {
        // The lease runs out and the event is attempted again, also when this
        // attempt was answered. That is the "at least" of at least once.
        error!(
            %trigger,
            %event_id,
            attempt = number,
            status,
            "Could not record an attempt: {e}; it will be repeated"
        );
    }
}

/// Send `body` to the webhook. The timeout covers reading the response.
async fn post(client: &reqwest::Client, target: &Target, body: &Value) -> Attempt {
    let sent = client
        .post(target.url.clone())
        .timeout(target.timeout())
        // Before the body, so that a content type set for the trigger stays.
        .headers(target.headers.clone())
        .json(body)
        .send()
        .await;
    let mut response = match sent {
        Ok(response) => response,
        Err(e) => {
            return Attempt {
                status: None,
                response: outbound::describe(e),
            }
        }
    };

    // Only as much as is kept, however much is sent, and enough beyond it to
    // recognise a secret the cut would fall in. The status has decided the
    // attempt already, so a body that breaks off changes nothing.
    let secrets = target.secrets();
    let enough = EXCERPT_BYTES + secrets.first().map_or(0, Vec::len);
    let mut start = Vec::new();
    while start.len() < enough {
        match response.chunk().await {
            Ok(Some(chunk)) => start.extend_from_slice(&chunk),
            Ok(None) | Err(_) => break,
        }
    }
    mask(&mut start, &secrets);
    Attempt {
        status: Some(response.status().as_u16()),
        response: excerpt(&start),
    }
}

/// Log the attempt and settle the event, both or neither.
async fn record(
    pool: &PgPool,
    target: &Target,
    claimed: &Claimed,
    body: Value,
    attempt: &Attempt,
    next: Next,
) -> Result<(), sqlx::Error> {
    let event = &claimed.event;
    let number = i32::try_from(event.tries.saturating_add(1)).unwrap_or(i32::MAX);
    // The names of the headers and not their values, which are often secret.
    let headers: Vec<&str> = target.headers.keys().map(HeaderName::as_str).collect();

    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO postrust.event_invocation_log
             (event_id, attempt, status_code, request, response)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(event.id)
    .bind(number)
    .bind(attempt.status.map(i32::from))
    .bind(json!({"headers": headers, "body": body}))
    .bind(&attempt.response)
    .execute(&mut *tx)
    .await?;

    let settled = match next {
        // Whoever holds the event now: it has been delivered.
        Next::Delivered => {
            sqlx::query(
                "UPDATE postrust.event_log
                 SET status = 'delivered', tries = $2, locked_until = NULL,
                     settled_at = now()
                 WHERE id = $1",
            )
            .bind(event.id)
            .bind(number)
            .execute(&mut *tx)
            .await?
        }
        // A failure only counts while the claim is still this one. After it
        // ran out another worker may have delivered the event.
        Next::Retry { .. } | Next::Dead => {
            let (status, after) = match next {
                Next::Retry { after } => ("error", after),
                _ => ("dead", Duration::ZERO),
            };
            sqlx::query(
                "UPDATE postrust.event_log
                 SET status = $4, tries = $2, locked_until = NULL,
                     next_retry_at = now() + make_interval(secs => $5),
                     settled_at = CASE WHEN $4 = 'dead' THEN now() END
                 WHERE id = $1 AND locked_until = $3",
            )
            .bind(event.id)
            .bind(number)
            .bind(claimed.locked_until)
            .bind(status)
            .bind(after.as_secs_f64())
            .execute(&mut *tx)
            .await?
        }
    };
    tx.commit().await?;

    if settled.rows_affected() == 0 {
        warn!(
            trigger = %target.name,
            event_id = %event.id,
            attempt = number,
            "The claim on an event ran out before its attempt was recorded"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Header, Operation};
    use pretty_assertions::assert_eq;

    fn policy(num_retries: u32) -> RetryPolicy {
        RetryPolicy {
            num_retries,
            interval_sec: 7,
            ..RetryPolicy::default()
        }
    }

    fn attempt(status: Option<u16>) -> Attempt {
        Attempt {
            status,
            response: String::new(),
        }
    }

    #[test]
    fn only_2xx_is_delivered() {
        for status in [200, 204, 299] {
            assert!(attempt(Some(status)).delivered(), "{status}");
        }
        for status in [100, 199, 300, 302, 400, 404, 429, 500, 503] {
            assert!(!attempt(Some(status)).delivered(), "{status}");
        }
        assert!(!attempt(None).delivered());
    }

    #[test]
    fn a_failure_is_retried_as_often_as_the_policy_says() {
        let after = Duration::from_secs(7);
        assert_eq!(next(false, 0, &policy(2)), Next::Retry { after });
        assert_eq!(next(false, 1, &policy(2)), Next::Retry { after });
        assert_eq!(next(false, 2, &policy(2)), Next::Dead);
        // The policy was lowered while the event waited.
        assert_eq!(next(false, 9, &policy(2)), Next::Dead);
        assert_eq!(next(false, 0, &policy(0)), Next::Dead);
    }

    #[test]
    fn success_is_delivered_on_any_attempt() {
        assert_eq!(next(true, 0, &policy(0)), Next::Delivered);
        assert_eq!(next(true, 2, &policy(2)), Next::Delivered);
    }

    #[test]
    fn a_lease_outlasts_the_attempt() {
        let policy = policy(0);
        assert!(lease(&policy) > Duration::from_secs(policy.timeout_sec));
    }

    #[test]
    fn an_excerpt_is_short_and_storable() {
        assert_eq!(excerpt(b"a\0b"), "a\u{FFFD}b");
        assert_eq!(excerpt(&[b'a'; EXCERPT_BYTES + 1]).len(), EXCERPT_BYTES);
        // Cut inside a character.
        let long = "é".repeat(EXCERPT_BYTES);
        assert!(excerpt(&long.as_bytes()[1..]).starts_with('\u{FFFD}'));
    }

    #[test]
    fn a_response_repeating_the_request_is_masked() {
        let mut trigger = EventTrigger::new(
            "a",
            "t",
            vec![Operation::Insert],
            "https://example.com/hooks/T0KEN?key=s3cret",
        );
        trigger.headers = vec![
            Header::new("authorization", "Bearer abcdefgh"),
            Header::new("x-source", "shop"),
        ];
        let target = Target::resolve(&trigger, |_| None).unwrap_or_else(|e| panic!("{e}"));
        let secrets = target.secrets();

        let echo = "POST /hooks/T0KEN?key=s3cret to https://example.com/hooks/T0KEN?key=s3cret \
                    with Bearer abcdefgh, that is abcdefgh, from shop";
        let mut body = echo.as_bytes().to_vec();
        mask(&mut body, &secrets);
        let masked = excerpt(&body);
        assert_eq!(masked.len(), echo.len());
        for secret in ["T0KEN", "s3cret", "abcdefgh"] {
            assert!(!masked.contains(secret), "{masked}");
        }
        assert!(masked.ends_with("from shop"), "{masked}");

        // One the excerpt ends in the middle of.
        let mut body = vec![b'a'; EXCERPT_BYTES - 4];
        body.extend_from_slice(b"Bearer abcdefgh");
        mask(&mut body, &secrets);
        assert!(excerpt(&body).ends_with("a****"));
    }

    fn from_env() -> EventTrigger {
        let mut trigger = EventTrigger::new("a", "t", vec![Operation::Insert], "");
        trigger.webhook = None;
        trigger.webhook_from_env = Some("HOOK".into());
        trigger.headers = vec![Header::from_env("authorization", "TOKEN")];
        trigger
    }

    #[test]
    fn variables_are_resolved() {
        let target = Target::resolve(&from_env(), |name| match name {
            "HOOK" => Some("https://example.com/hook".into()),
            "TOKEN" => Some("Bearer x".into()),
            _ => None,
        })
        .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(target.url.as_str(), "https://example.com/hook");
        assert_eq!(target.headers["authorization"], "Bearer x");
        assert!(target.headers["authorization"].is_sensitive());
    }

    fn refusal(variable: impl Fn(&str) -> Option<String>) -> ConfigError {
        match Target::resolve(&from_env(), variable) {
            Ok(_) => panic!("resolved"),
            Err(e) => e,
        }
    }

    #[test]
    fn a_missing_variable_is_named() {
        for missing in ["HOOK", "TOKEN"] {
            let refused =
                refusal(|name| (name != missing).then(|| "https://example.com".to_string()));
            assert_eq!(
                refused,
                ConfigError::MissingVariable {
                    trigger: "a".into(),
                    variable: missing.into()
                }
            );
        }
    }

    #[test]
    fn what_a_variable_holds_is_checked_and_not_repeated() {
        let refused = refusal(|_| Some("ftp://secret".into()));
        assert!(matches!(refused, ConfigError::InvalidWebhook { .. }));
        assert!(!refused.to_string().contains("secret"), "{refused}");

        let refused = refusal(|name| {
            Some(if name == "HOOK" {
                "https://example.com".into()
            } else {
                "secret\n".into()
            })
        });
        assert!(matches!(refused, ConfigError::InvalidHeader { .. }));
        assert!(!refused.to_string().contains("secret"), "{refused}");
    }
}
