//! One delivery, whatever it is a delivery of.
//!
//! Captured events and scheduled deliveries differ in where their rows come
//! from and in what a body holds. The rest is here once: the limit on
//! deliveries in flight, the lease, the request, what a failure leads to, and
//! what is logged. [`Queue`] is what each of them brings.
//!
//! No transaction is open while a webhook is waited for. Claiming a row sets
//! `locked_until` on it and commits; the lease outlasts the delivery's timeout,
//! and when a worker dies holding one it runs out and another worker takes the
//! row.
//!
//! Each queue has a loop of its own with its own limit on deliveries in
//! flight, so a webhook that hangs holds up its own rows and no one else's.

use crate::config::{ConfigError, EventTrigger, Header, RetryPolicy};
use crate::outbound;
use crate::template;
use chrono::{DateTime, Utc};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, RETRY_AFTER};
use reqwest::Url;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::{debug, error, warn};

/// How often a queue is looked at without a wake-up: how late a retry or a
/// scheduled delivery can be, and how long an event waits when its
/// notification was lost.
const POLL: Duration = Duration::from_secs(5);

/// Deliveries of one trigger in flight at once, in one worker.
const CONCURRENCY: usize = 10;

/// The longest a webhook's `Retry-After` can put the next attempt off, unless
/// the trigger's own interval is longer. Hasura has no limit, and one answer
/// from a broken webhook would put a delivery away for a year.
const RETRY_AFTER_CAP: Duration = Duration::from_secs(24 * 60 * 60);

/// How many attempts `Retry-After` can add to those the trigger allows. Hasura
/// has no limit here either, so a webhook that always asks for another is sent
/// the event for ever, and every attempt is logged.
const RETRY_AFTER_EXTRA: u32 = 100;

/// What a lease has beyond the delivery's timeout, for recording the attempt.
pub(crate) const LEASE_SLACK: Duration = Duration::from_secs(30);

/// How much of a response is kept in the invocation log.
const EXCERPT_BYTES: usize = 4096;

/// The shortest URL part or header value looked for in a response to mask it.
/// A shorter one is no credential, and masking `true` or `shop` wherever it
/// appears would make the response unreadable.
const MASK_MIN_BYTES: usize = 8;

/// The SQL that records what became of a row, for one table of rows and the
/// log of its attempts. The columns are the same in each, and so is this.
pub(crate) struct Statements {
    log: &'static str,
    delivered: &'static str,
    failed: &'static str,
    /// Deletes a batch of old rows. See [`crate::retention`].
    pub(crate) clean: &'static str,
}

/// `$key` is what `$1` is compared with to find the rows of one queue.
macro_rules! statements {
    ($rows:literal, $invocations:literal, $key:literal) => {
        Statements {
            log: concat!(
                "INSERT INTO ",
                $invocations,
                " (event_id, attempt, status_code, request, response)
                 VALUES ($1, $2, $3, $4, $5)"
            ),
            delivered: concat!(
                "UPDATE ",
                $rows,
                " SET status = 'delivered', tries = $2, locked_until = NULL,
                      settled_at = now()
                  WHERE id = $1"
            ),
            failed: concat!(
                "UPDATE ",
                $rows,
                " SET status = $4, tries = $2, locked_until = NULL,
                      next_retry_at = now() + make_interval(secs => $5),
                      settled_at = CASE WHEN $4 = 'dead' THEN now() END
                  WHERE id = $1 AND locked_until = $3"
            ),
            clean: concat!(
                "WITH old AS MATERIALIZED (
                     SELECT id FROM ",
                $rows,
                " WHERE ",
                $key,
                " = $1
                       AND status = $2
                       AND settled_at < now() - make_interval(secs => $3)
                     ORDER BY settled_at
                     LIMIT $4
                     FOR UPDATE SKIP LOCKED
                 )
                 DELETE FROM ",
                $rows,
                " AS e USING old WHERE e.id = old.id"
            ),
        }
    };
}

pub(crate) const EVENTS: Statements = statements!(
    "postrust.event_log",
    "postrust.event_invocation_log",
    "trigger_name"
);

/// One-off events have no trigger, and are the queue named `''`: no trigger
/// can have that name, and an index can answer for it.
pub(crate) const SCHEDULED: Statements = statements!(
    "postrust.scheduled_event",
    "postrust.scheduled_event_invocation_log",
    "coalesce(trigger_name, '')"
);

/// Rows that are due one after another and delivered independently of every
/// other queue's.
pub(crate) trait Queue: Send + Sync + 'static {
    /// What the log calls it, in the field `trigger`.
    fn name(&self) -> &str;

    fn statements(&self) -> &'static Statements;

    /// Take up to `limit` due rows, each for as long as its [`lease`].
    fn claim(
        &self,
        pool: &PgPool,
        limit: usize,
    ) -> impl Future<Output = Result<Vec<Claimed>, sqlx::Error>> + Send;
}

/// A row this worker may deliver, until `locked_until`.
pub(crate) struct Claimed {
    pub(crate) id: uuid::Uuid,
    /// Attempts made before this one.
    pub(crate) tries: u32,
    /// Also tells this claim from a later one of the same row.
    pub(crate) locked_until: DateTime<Utc>,
    pub(crate) retry: RetryPolicy,
    pub(crate) body: Value,
    /// Where to, or why nowhere: a one-off event brings its own webhook, which
    /// may name a variable that is gone. That is a failed attempt like any
    /// other, and logged where one is looked for.
    pub(crate) target: Result<Arc<Target>, String>,
    /// Past its tolerance: given up on without an attempt.
    pub(crate) too_late: bool,
}

/// Where deliveries go, as configured.
pub(crate) struct Endpoint<'a> {
    /// What an error calls it.
    pub(crate) trigger: &'a str,
    pub(crate) webhook: &'a Option<String>,
    pub(crate) webhook_from_env: &'a Option<String>,
    pub(crate) headers: &'a [Header],
    pub(crate) retry: RetryPolicy,
}

impl<'a> Endpoint<'a> {
    /// Every environment variable it would have read, templates included.
    pub(crate) fn variables(&self) -> impl Iterator<Item = &'a str> {
        let (webhook, headers) = (self.webhook, self.headers);
        std::iter::once((webhook, self.webhook_from_env))
            .chain(headers.iter().map(|h| (&h.value, &h.value_from_env)))
            .flat_map(|(written, from_env)| {
                let named = written.as_deref().map(template::variables);
                named.into_iter().flatten().chain(from_env.as_deref())
            })
    }
}

impl<'a> From<&'a EventTrigger> for Endpoint<'a> {
    fn from(trigger: &'a EventTrigger) -> Self {
        Endpoint {
            trigger: &trigger.name,
            webhook: &trigger.webhook,
            webhook_from_env: &trigger.webhook_from_env,
            headers: &trigger.headers,
            retry: trigger.retry_conf,
        }
    }
}

/// The same with everything a delivery needs worked out.
pub(crate) struct Target {
    url: Url,
    headers: HeaderMap,
    /// What the environment variables hold that went into either.
    from_env: Vec<String>,
    pub(crate) retry: RetryPolicy,
}

/// The variables of one trigger, looked up with `find`.
struct Variables<'a, F> {
    trigger: &'a str,
    find: F,
    found: Vec<String>,
}

impl<F: Fn(&str) -> Option<String>> Variables<'_, F> {
    fn read(&mut self, name: &str) -> Result<String, ConfigError> {
        let value = (self.find)(name).ok_or_else(|| ConfigError::MissingVariable {
            trigger: self.trigger.to_string(),
            variable: name.to_string(),
        })?;
        self.found.push(value.clone());
        Ok(value)
    }

    fn headers(&mut self, headers: &[Header]) -> Result<HeaderMap, ConfigError> {
        let trigger = self.trigger;
        let mut all = HeaderMap::with_capacity(headers.len());
        for header in headers {
            let text = match (&header.value, &header.value_from_env) {
                (Some(written), None) => {
                    let pieces =
                        template::parse(written).map_err(|reason| ConfigError::HeaderTemplate {
                            trigger: trigger.to_string(),
                            header: header.name.clone(),
                            reason: reason.to_string(),
                        })?;
                    template::fill(&pieces, |name| self.read(name))?
                }
                (None, Some(name)) => self.read(name)?,
                _ => {
                    return Err(ConfigError::HeaderSource {
                        trigger: trigger.to_string(),
                        header: header.name.clone(),
                    })
                }
            };
            let invalid = || ConfigError::InvalidHeader {
                trigger: trigger.to_string(),
                header: header.name.clone(),
            };
            let name = HeaderName::try_from(header.name.as_str()).map_err(|_| invalid())?;
            let mut text = HeaderValue::try_from(text).map_err(|_| invalid())?;
            text.set_sensitive(true);
            all.append(name, text);
        }
        Ok(all)
    }
}

/// Check what only making the headers finds, with something harmless for every
/// variable.
pub(crate) fn check_headers(trigger: &str, headers: &[Header]) -> Result<(), ConfigError> {
    Variables {
        trigger,
        find: |_: &str| Some("x".to_string()),
        found: Vec::new(),
    }
    .headers(headers)
    .map(drop)
}

impl Target {
    /// `variable` looks an environment variable up; a parameter so that a test
    /// need not change the process's own.
    pub(crate) fn resolve<'a>(
        endpoint: impl Into<Endpoint<'a>>,
        variable: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, ConfigError> {
        let endpoint = endpoint.into();
        let trigger = endpoint.trigger;
        let mut variables = Variables {
            trigger,
            find: variable,
            found: Vec::new(),
        };
        let webhook = match (endpoint.webhook, endpoint.webhook_from_env) {
            (Some(written), None) => {
                let pieces =
                    template::parse(written).map_err(|reason| ConfigError::InvalidWebhook {
                        trigger: trigger.to_string(),
                        reason: reason.to_string(),
                    })?;
                template::fill(&pieces, |name| variables.read(name))?
            }
            (None, Some(name)) => variables.read(name)?,
            _ => return Err(ConfigError::WebhookSource(trigger.to_string())),
        };
        let url = outbound::parse_webhook(trigger, &webhook)?;
        let headers = variables.headers(endpoint.headers)?;

        Ok(Target {
            url,
            headers,
            from_env: variables.found,
            retry: endpoint.retry,
        })
    }

    /// What a webhook that echoes its request would have us log, and the admin
    /// routes show: the URL, its path and query, and the headers' values, with
    /// the credential of a `Bearer x` also on its own, and what each variable
    /// held. The longest first, so that one inside another does not keep the
    /// outer from being found.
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
        .chain(self.from_env.iter().cloned())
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
    /// The seconds a webhook asked to be left alone for. See [`retry_after`].
    retry_after: Option<u64>,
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
///
/// A webhook that asked for a time gets that instead of the trigger's interval,
/// also when it is shorter, and gets another attempt also when there are no
/// retries left. Both are Hasura's; [`RETRY_AFTER_CAP`] and
/// [`RETRY_AFTER_EXTRA`] are not.
fn next(attempt: &Attempt, tries: u32, retry: &RetryPolicy) -> Next {
    let interval = Duration::from_secs(retry.interval_sec);
    let left = |allowed: u32| tries < allowed;
    match attempt.retry_after {
        _ if attempt.delivered() => Next::Delivered,
        Some(asked) if left(retry.num_retries.saturating_add(RETRY_AFTER_EXTRA)) => Next::Retry {
            after: Duration::from_secs(asked).min(RETRY_AFTER_CAP.max(interval)),
        },
        None if left(retry.num_retries) => Next::Retry { after: interval },
        _ => Next::Dead,
    }
}

/// What a `Retry-After` header asks for, in seconds. As in Hasura that is a
/// whole number above 0: anything else, a date included, is as if there were no
/// header. A number too large to hold still asks for a long time, and is
/// limited like any other.
fn retry_after(headers: &HeaderMap) -> Option<u64> {
    let text = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // All digits, so the only thing wrong with it can be its size.
    Some(text.parse().unwrap_or(u64::MAX)).filter(|&seconds| seconds > 0)
}

/// How long a claimed row is this worker's.
pub(crate) fn lease(retry: &RetryPolicy) -> Duration {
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

/// One queue's loop: claim what is due, deliver it, wait for more.
pub(crate) async fn deliver_all<Q: Queue>(
    pool: PgPool,
    client: reqwest::Client,
    queue: Arc<Q>,
    wake: Arc<Notify>,
) {
    let mut in_flight = JoinSet::new();
    loop {
        let free = CONCURRENCY - in_flight.len();
        match queue.claim(&pool, free).await {
            Ok(claimed) => {
                for claimed in claimed {
                    in_flight.spawn(deliver(
                        pool.clone(),
                        client.clone(),
                        Arc::clone(&queue),
                        claimed,
                    ));
                }
            }
            Err(sqlx::Error::PoolClosed) => return,
            Err(e) => error!(
                trigger = queue.name(),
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
                        error!(trigger = queue.name(), "A delivery failed: {e}");
                    }
                    if full {
                        break;
                    }
                }
            }
        }
    }
}

/// Attempt one delivery and record how it went.
async fn deliver<Q: Queue>(pool: PgPool, client: reqwest::Client, queue: Arc<Q>, claimed: Claimed) {
    let (trigger, event_id) = (queue.name(), claimed.id);
    if claimed.too_late {
        error!(
            %trigger,
            %event_id,
            attempt = claimed.tries,
            "Later than its tolerance allows; giving up without another attempt"
        );
        if let Err(e) = settle(&pool, queue.as_ref(), &claimed, claimed.tries, Next::Dead).await {
            error!(%trigger, %event_id, "Could not give up on a late delivery: {e}");
        }
        return;
    }

    let attempt = match &claimed.target {
        Ok(target) => post(&client, target, &claimed.body).await,
        Err(reason) => Attempt {
            status: None,
            response: reason.clone(),
            retry_after: None,
        },
    };
    let next = next(&attempt, claimed.tries, &claimed.retry);

    // `status` is absent where there was no answer. What the webhook said is in
    // the invocation log and not here: it can repeat the row it was sent.
    let (number, status) = (claimed.tries.saturating_add(1), attempt.status);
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

    if let Err(e) = record(&pool, queue.as_ref(), &claimed, number, &attempt, next).await {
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
    let secrets = target.secrets();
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
            // It has no URL in it, but a cause may quote a part of one.
            let mut reason = outbound::describe(e).into_bytes();
            mask(&mut reason, &secrets);
            return Attempt {
                status: None,
                response: excerpt(&reason),
                retry_after: None,
            };
        }
    };

    // Only as much as is kept, however much is sent, and enough beyond it to
    // recognise a secret the cut would fall in. The status has decided the
    // attempt already, so a body that breaks off changes nothing.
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
        retry_after: retry_after(response.headers()),
    }
}

/// Log the attempt and settle its row, both or neither.
async fn record(
    pool: &PgPool,
    queue: &impl Queue,
    claimed: &Claimed,
    number: u32,
    attempt: &Attempt,
    next: Next,
) -> Result<(), sqlx::Error> {
    // The names of the headers and not their values, which are often secret.
    let headers: Vec<&str> = match &claimed.target {
        Ok(target) => target.headers.keys().map(HeaderName::as_str).collect(),
        Err(_) => Vec::new(),
    };

    let mut tx = pool.begin().await?;
    sqlx::query(queue.statements().log)
        .bind(claimed.id)
        .bind(column(number))
        .bind(attempt.status.map(i32::from))
        .bind(json!({"headers": headers, "body": claimed.body}))
        .bind(&attempt.response)
        .execute(&mut *tx)
        .await?;
    let held = settle(&mut *tx, queue, claimed, number, next).await?;
    tx.commit().await?;

    if !held {
        warn!(
            trigger = queue.name(),
            event_id = %claimed.id,
            attempt = number,
            "The claim on an event ran out before its attempt was recorded"
        );
    }
    Ok(())
}

/// Have the row say what became of it after `tries` attempts. Whether it was
/// still there to be told.
async fn settle(
    executor: impl sqlx::PgExecutor<'_>,
    queue: &impl Queue,
    claimed: &Claimed,
    tries: u32,
    next: Next,
) -> Result<bool, sqlx::Error> {
    let (status, after) = match next {
        // Whoever holds the row now: it has been delivered.
        Next::Delivered => {
            let settled = sqlx::query(queue.statements().delivered)
                .bind(claimed.id)
                .bind(column(tries))
                .execute(executor)
                .await?;
            return Ok(settled.rows_affected() > 0);
        }
        Next::Retry { after } => ("error", after),
        Next::Dead => ("dead", Duration::ZERO),
    };
    // A failure only counts while the claim is still this one. After it ran
    // out another worker may have delivered the event.
    let settled = sqlx::query(queue.statements().failed)
        .bind(claimed.id)
        .bind(column(tries))
        .bind(claimed.locked_until)
        .bind(status)
        .bind(after.as_secs_f64())
        .execute(executor)
        .await?;
    Ok(settled.rows_affected() > 0)
}

/// A number of attempts as the column holds it.
fn column(tries: u32) -> i32 {
    i32::try_from(tries).unwrap_or(i32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Operation;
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
            retry_after: None,
        }
    }

    fn asking(status: u16, seconds: u64) -> Attempt {
        Attempt {
            retry_after: Some(seconds),
            ..attempt(Some(status))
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
        let failed = attempt(Some(500));
        assert_eq!(next(&failed, 0, &policy(2)), Next::Retry { after });
        assert_eq!(next(&failed, 1, &policy(2)), Next::Retry { after });
        assert_eq!(next(&failed, 2, &policy(2)), Next::Dead);
        // The policy was lowered while the event waited.
        assert_eq!(next(&failed, 9, &policy(2)), Next::Dead);
        assert_eq!(next(&attempt(None), 0, &policy(0)), Next::Dead);
    }

    #[test]
    fn success_is_delivered_on_any_attempt() {
        let delivered = attempt(Some(200));
        assert_eq!(next(&delivered, 0, &policy(0)), Next::Delivered);
        assert_eq!(next(&delivered, 2, &policy(2)), Next::Delivered);
        // Whatever comes with it.
        assert_eq!(next(&asking(204, 60), 0, &policy(2)), Next::Delivered);
    }

    #[test]
    fn a_webhook_says_when_to_try_again() {
        let after = |seconds| Next::Retry {
            after: Duration::from_secs(seconds),
        };
        for status in [302, 400, 429, 500, 503] {
            // Longer than the interval of 7, and shorter.
            assert_eq!(next(&asking(status, 60), 0, &policy(2)), after(60));
            assert_eq!(next(&asking(status, 1), 0, &policy(2)), after(1));
        }
        // With no retries left there is one more, and not for ever.
        assert_eq!(next(&asking(503, 60), 0, &policy(0)), after(60));
        assert_eq!(next(&asking(503, 60), 101, &policy(2)), after(60));
        assert_eq!(next(&asking(503, 60), 102, &policy(2)), Next::Dead);
        assert_eq!(
            next(&asking(503, 60), u32::MAX, &policy(u32::MAX)),
            Next::Dead
        );
    }

    #[test]
    fn a_webhook_cannot_put_a_delivery_away() {
        let day = RETRY_AFTER_CAP;
        for asked in [day.as_secs() + 1, 365 * day.as_secs(), u64::MAX] {
            assert_eq!(
                next(&asking(503, asked), 0, &policy(1)),
                Next::Retry { after: day }
            );
        }
        // Asking for longer never makes it sooner than the operator said.
        let slow = RetryPolicy {
            interval_sec: 2 * day.as_secs(),
            ..policy(1)
        };
        assert_eq!(
            next(&asking(503, u64::MAX), 0, &slow),
            Next::Retry { after: 2 * day }
        );
    }

    #[test]
    fn retry_after_is_a_whole_number_of_seconds() {
        let read = |value: &[u8]| {
            let mut headers = HeaderMap::new();
            headers.insert(RETRY_AFTER, HeaderValue::from_bytes(value).unwrap());
            retry_after(&headers)
        };
        assert_eq!(read(b"120"), Some(120));
        assert_eq!(read(b" 007 "), Some(7));
        assert_eq!(read(b"18446744073709551616"), Some(u64::MAX));
        assert_eq!(read(&[b'9'; 5000]), Some(u64::MAX));
        for ignored in [
            &b""[..],
            b"0",
            b"-1",
            b"+1",
            b"1.5",
            b"1e3",
            b"1 2",
            b"0x10",
            b"soon",
            b"\xff",
            "\u{0661}".as_bytes(),
            b"Wed, 21 Oct 2099 07:28:00 GMT",
        ] {
            assert_eq!(read(ignored), None, "{ignored:?}");
        }
        assert_eq!(retry_after(&HeaderMap::new()), None);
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

    #[test]
    fn templates_are_filled_in_and_masked() {
        let mut trigger = EventTrigger::new(
            "a",
            "t",
            vec![Operation::Insert],
            "https://{{HOST}}/{{ KEY }}/hook",
        );
        trigger.headers = vec![Header::new("authorization", "Bearer {{TOKEN}}")];
        let variable = |name: &str| match name {
            "HOST" => Some("example.com:8443".to_string()),
            "KEY" => Some("url-secret".to_string()),
            "TOKEN" => Some("header-secret".to_string()),
            _ => None,
        };
        let target = Target::resolve(&trigger, variable).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            target.url.as_str(),
            "https://example.com:8443/url-secret/hook"
        );
        assert_eq!(target.headers["authorization"], "Bearer header-secret");

        // Out of the URL and the header they came in, too.
        let mut body = b"no such key: url-secret, nor header-secret".to_vec();
        mask(&mut body, &target.secrets());
        assert!(!excerpt(&body).contains("secret"), "{}", excerpt(&body));

        for missing in ["HOST", "KEY", "TOKEN"] {
            let refused =
                Target::resolve(&trigger, |name| variable(name).filter(|_| name != missing)).err();
            assert_eq!(
                refused,
                Some(ConfigError::MissingVariable {
                    trigger: "a".into(),
                    variable: missing.into()
                })
            );
        }

        // One that does not make a URL is not repeated.
        for held in ["url-secret:8080", "a b", "{{KEY}}"] {
            trigger.webhook = Some("{{HOOK}}".into());
            let refused = Target::resolve(&trigger, |_| Some(held.to_string()))
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default();
            assert!(refused.contains("webhook of trigger"), "{refused}");
            assert!(!refused.contains("secret"), "{refused}");
        }
    }

    #[test]
    fn every_variable_an_endpoint_reads_is_named() {
        let mut trigger = from_env();
        trigger.webhook_from_env = None;
        trigger.webhook = Some("https://{{A}}/{{B}}".into());
        trigger.headers.push(Header::new("x", "y {{C}}"));
        let named: Vec<&str> = Endpoint::from(&trigger).variables().collect();
        assert_eq!(named, ["A", "B", "TOKEN", "C"]);
        let whole = from_env();
        let named: Vec<&str> = Endpoint::from(&whole).variables().collect();
        assert_eq!(named, ["HOOK", "TOKEN"]);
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
