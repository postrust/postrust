//! What a cron trigger and a one-off scheduled event are.
//!
//! Both are read as Hasura writes them: a [`CronTrigger`] as the arguments of
//! `create_cron_trigger` or an entry of `cron_triggers` in exported metadata,
//! and a [`ScheduledEvent`] as the arguments of `create_scheduled_event`.
//! `{{NAME}}` in a webhook or a header's `value` stands for an environment
//! variable, and `webhook_from_env`, this crate's own, names one that holds the
//! whole URL. As for event triggers, a key that is not understood is an
//! error rather than ignored.
//!
//! A cron trigger has transforms as an [event trigger](crate::EventTrigger)
//! has. A one-off event has none, and one that is given a `request_transform`
//! is refused: Hasura takes the key and then loses it, since its table has no
//! column for it.
//!
//! # Schedules
//!
//! A schedule is five fields, `minute hour day-of-month month day-of-week`,
//! always in UTC. A field is `*`, a number, a range `a-b`, either of the last
//! two or `*` with a step `/n`, or a list of those; months and weekdays may be
//! their three-letter English names, and Sunday is 0 or 7. `@hourly`,
//! `@daily`, `@weekly`, `@monthly` and `@yearly` are read too.
//!
//! With both day fields restricted, a day matching *either* one is a match, as
//! in every cron and in Hasura: `0 0 13 * 5` is each 13th and each Friday.
//!
//! The parser is the `croner` crate, which knows more than that (seconds,
//! years, `L`, `W`, `#`). None of it is accepted here: Hasura refuses it, and
//! a schedule should mean the same in both.

use crate::config::{self, ConfigError, Header, RetryPolicy};
use crate::delivery::Endpoint;
use chrono::{DateTime, Datelike, TimeDelta, Utc};
use croner::parser::{CronParser, Seconds, Year};
use postrust_webhook_transform::{RequestTransform, ResponseTransform};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;

/// What an error calls a one-off event, which has no name.
pub(crate) const ONE_OFF: &str = "scheduled event";

/// How many occurrences of a cron trigger are written down in advance:
/// Hasura's number. Those are the ones that can be made up for after every
/// server was down.
pub(crate) const AHEAD: usize = 100;

/// And how far in advance at most, so that a yearly trigger does not fill the
/// table with the next century.
const HORIZON: TimeDelta = TimeDelta::days(366);

/// A webhook called on a schedule.
///
/// Build one with [`CronTrigger::new`] and assign the fields that should
/// differ, or deserialize it. Neither checks it: [`CronTrigger::validate`]
/// does, and [`EventTriggers::cron_triggers`](crate::EventTriggers::cron_triggers)
/// calls it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct CronTrigger {
    /// Unique among cron triggers. Any text, since nothing in the database is
    /// named after it. An event trigger may have the same name.
    pub name: String,
    /// Where it is delivered. Either this or `webhook_from_env`. `{{NAME}}` in
    /// it stands for the environment variable `NAME`.
    #[serde(default)]
    pub webhook: Option<String>,
    /// The name of an environment variable holding the URL.
    #[serde(default)]
    pub webhook_from_env: Option<String>,
    /// When, as a cron expression in UTC. See the [module
    /// documentation](crate::schedule).
    pub schedule: String,
    /// Sent with every delivery, as it is.
    #[serde(default)]
    pub payload: Option<Value>,
    /// Headers sent with every delivery.
    #[serde(default)]
    pub headers: Vec<Header>,
    /// How failure and lateness are handled.
    #[serde(default)]
    pub retry_conf: ScheduleRetryPolicy,
    /// Whether Hasura exports the trigger. Kept so that a document round-trips;
    /// nothing is exported here, so either answer means the same.
    #[serde(default = "yes")]
    pub include_in_metadata: bool,
    /// Sent with every delivery when there is one.
    #[serde(default)]
    pub comment: Option<String>,
    /// Changes to the request the webhook is sent. As
    /// [`EventTrigger::request_transform`](crate::EventTrigger::request_transform),
    /// but that there is no session: `$session_variables` is null.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_transform: Option<RequestTransform>,
    /// What the log has of the webhook's answer. As
    /// [`EventTrigger::response_transform`](crate::EventTrigger::response_transform).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_transform: Option<ResponseTransform>,
}

fn yes() -> bool {
    true
}

/// A webhook called once, at a time given when the event is created.
///
/// Create it with [`ScheduledEvent::create`](ScheduledEvent#method.create), or
/// over HTTP; see [`EventTriggers`](crate::EventTriggers). It is delivered by
/// the servers that have
/// [`EventTriggers::scheduled_events`](crate::EventTriggers::scheduled_events).
///
/// Unlike a trigger's, its webhook and the values of its headers are stored in
/// the database, for whoever may read `postrust.scheduled_event` to see. Name
/// a variable instead where that matters, whole or as a `{{NAME}}` template: it
/// is stored as written, and filled in for each attempt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ScheduledEvent {
    /// Where it is delivered. Either this or `webhook_from_env`.
    #[serde(default)]
    pub webhook: Option<String>,
    /// The name of an environment variable holding the URL, read when the
    /// event is delivered. Only one that
    /// [`EventTriggers::scheduled_event_variable`](crate::EventTriggers::scheduled_event_variable)
    /// allows, and so with `value_from_env` of a header and with a template in
    /// either.
    #[serde(default)]
    pub webhook_from_env: Option<String>,
    /// When. A time that has passed is due at once, unless it is further back
    /// than the tolerance.
    pub schedule_at: DateTime<Utc>,
    /// Sent with the delivery, as it is.
    #[serde(default)]
    pub payload: Option<Value>,
    /// Headers sent with the delivery.
    #[serde(default)]
    pub headers: Vec<Header>,
    /// How failure and lateness are handled.
    #[serde(default)]
    pub retry_conf: ScheduleRetryPolicy,
    /// Sent with the delivery when there is one.
    #[serde(default)]
    pub comment: Option<String>,
}

/// How a scheduled delivery is tried again, and how late it may be. Hasura's
/// names and defaults, which are not those of an event trigger's
/// [`RetryPolicy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct ScheduleRetryPolicy {
    /// Attempts after the first one.
    pub num_retries: u32,
    /// The least time between two attempts.
    pub retry_interval_seconds: u64,
    /// How long one attempt may take.
    pub timeout_seconds: u64,
    /// How long after its time a delivery may still be attempted, 6 hours
    /// unless given. One later than this is dropped, as `dead`, however many
    /// retries it has left.
    pub tolerance_seconds: u64,
}

impl Default for ScheduleRetryPolicy {
    fn default() -> Self {
        ScheduleRetryPolicy {
            num_retries: 0,
            retry_interval_seconds: 10,
            timeout_seconds: 60,
            tolerance_seconds: 6 * 60 * 60,
        }
    }
}

impl ScheduleRetryPolicy {
    /// What it shares with an event trigger's.
    pub(crate) fn retry(&self) -> RetryPolicy {
        RetryPolicy {
            num_retries: self.num_retries,
            interval_sec: self.retry_interval_seconds,
            timeout_sec: self.timeout_seconds,
        }
    }

    fn check(&self, trigger: &str) -> Result<(), ConfigError> {
        config::check_seconds(
            trigger,
            ("timeout_seconds", self.timeout_seconds),
            &[
                ("retry_interval_seconds", self.retry_interval_seconds),
                ("tolerance_seconds", self.tolerance_seconds),
            ],
        )
    }
}

/// Whether what was due at `scheduled` is too late to attempt at `now`. A
/// delivery exactly as late as `tolerance` allows is not, as in Hasura.
///
/// Asked before every attempt, retries included, and with the database's clock
/// for `now`.
pub(crate) fn too_late(scheduled: DateTime<Utc>, now: DateTime<Utc>, tolerance: u64) -> bool {
    let tolerance = i64::try_from(tolerance)
        .ok()
        .and_then(TimeDelta::try_seconds)
        .unwrap_or(TimeDelta::MAX);
    now.signed_duration_since(scheduled) > tolerance
}

impl CronTrigger {
    /// A trigger with no payload, no headers and no retries.
    pub fn new(
        name: impl Into<String>,
        schedule: impl Into<String>,
        webhook: impl Into<String>,
    ) -> Self {
        CronTrigger {
            name: name.into(),
            webhook: Some(webhook.into()),
            webhook_from_env: None,
            schedule: schedule.into(),
            payload: None,
            headers: Vec::new(),
            retry_conf: ScheduleRetryPolicy::default(),
            include_in_metadata: true,
            comment: None,
            request_transform: None,
            response_transform: None,
        }
    }

    /// Check everything that can be checked without reading the environment.
    /// A schedule that never comes due (the 30th of February) is refused like
    /// one that cannot be read.
    pub fn validate(&self) -> Result<(), ConfigError> {
        config::check_identifier("cron trigger name", &self.name)?;
        Schedule::parse(&self.name, &self.schedule)?;
        config::check_endpoint(
            &self.name,
            &self.webhook,
            &self.webhook_from_env,
            &self.headers,
        )?;
        config::compile(
            &self.name,
            self.request_transform.as_ref(),
            self.response_transform.as_ref(),
        )?;
        self.retry_conf.check(&self.name)?;
        check_content(&self.name, &self.payload, &self.comment)
    }
}

impl<'a> From<&'a CronTrigger> for Endpoint<'a> {
    fn from(trigger: &'a CronTrigger) -> Self {
        Endpoint {
            trigger: &trigger.name,
            webhook: &trigger.webhook,
            webhook_from_env: &trigger.webhook_from_env,
            headers: &trigger.headers,
            retry: trigger.retry_conf.retry(),
            request_transform: trigger.request_transform.as_ref(),
            response_transform: trigger.response_transform.as_ref(),
        }
    }
}

/// Check each trigger, and that no two share a name.
pub fn validate(triggers: &[CronTrigger]) -> Result<(), ConfigError> {
    let mut seen = HashSet::with_capacity(triggers.len());
    for trigger in triggers {
        trigger.validate()?;
        if !seen.insert(trigger.name.as_str()) {
            return Err(ConfigError::DuplicateName(trigger.name.clone()));
        }
    }
    Ok(())
}

impl ScheduledEvent {
    /// An event with no payload, no headers and no retries.
    pub fn new(schedule_at: DateTime<Utc>, webhook: impl Into<String>) -> Self {
        ScheduledEvent {
            webhook: Some(webhook.into()),
            webhook_from_env: None,
            schedule_at,
            payload: None,
            headers: Vec::new(),
            retry_conf: ScheduleRetryPolicy::default(),
            comment: None,
        }
    }

    /// Check everything that can be checked without reading the environment.
    pub fn validate(&self) -> Result<(), ConfigError> {
        config::check_endpoint(
            ONE_OFF,
            &self.webhook,
            &self.webhook_from_env,
            &self.headers,
        )?;
        self.retry_conf.check(ONE_OFF)?;
        if !(1970..=9999).contains(&self.schedule_at.year()) {
            return Err(ConfigError::InvalidContent {
                trigger: ONE_OFF.to_string(),
                what: "schedule_at",
                reason: "it is not in the years 1970 to 9999".to_string(),
            });
        }
        check_content(ONE_OFF, &self.payload, &self.comment)?;
        // The variables are not read: the server that delivers the event may
        // have others than this one.
        crate::delivery::check_headers(ONE_OFF, &self.headers)
    }

    /// The variables it names.
    pub(crate) fn variables(&self) -> impl Iterator<Item = &str> {
        Endpoint::from(self).variables()
    }
}

impl<'a> From<&'a ScheduledEvent> for Endpoint<'a> {
    fn from(event: &'a ScheduledEvent) -> Self {
        Endpoint {
            trigger: ONE_OFF,
            webhook: &event.webhook,
            webhook_from_env: &event.webhook_from_env,
            headers: &event.headers,
            retry: event.retry_conf.retry(),
            request_transform: None,
            response_transform: None,
        }
    }
}

/// PostgreSQL has no text with a NUL in it, in a document neither. Found when
/// an attempt is recorded it would be too late: the attempt could never be, and
/// would be repeated for ever.
pub(crate) fn check_content(
    trigger: &str,
    payload: &Option<Value>,
    comment: &Option<String>,
) -> Result<(), ConfigError> {
    fn has_nul(value: &Value) -> bool {
        match value {
            Value::String(text) => text.contains('\0'),
            Value::Array(list) => list.iter().any(has_nul),
            Value::Object(map) => map
                .iter()
                .any(|(key, value)| key.contains('\0') || has_nul(value)),
            _ => false,
        }
    }
    let refused = |what| {
        Err(ConfigError::InvalidContent {
            trigger: trigger.to_string(),
            what,
            reason: "it has a NUL character in it".to_string(),
        })
    };
    if payload.as_ref().is_some_and(has_nul) {
        return refused("the payload");
    }
    if comment.as_ref().is_some_and(|text| text.contains('\0')) {
        return refused("the comment");
    }
    Ok(())
}

/// A schedule that has been read. No clock is: every question comes with a
/// time.
#[derive(Debug, Clone)]
pub(crate) struct Schedule {
    cron: croner::Cron,
    text: String,
}

impl Schedule {
    pub(crate) fn parse(trigger: &str, expression: &str) -> Result<Self, ConfigError> {
        let refused = |reason: String| ConfigError::InvalidSchedule {
            trigger: trigger.to_string(),
            reason,
        };
        let (given, text) = normalize(expression).map_err(refused)?;
        let parser = CronParser::builder()
            .seconds(Seconds::Disallowed)
            .year(Year::Disallowed)
            // `5/15`, which Hasura reads as `5-59/15`.
            .sloppy_ranges(true)
            .build();
        // As given too, for what stands beside a star that says it all.
        let cron = parser
            .parse(&given)
            .and_then(|_| parser.parse(&text))
            .map_err(|e| refused(e.to_string()))?;
        // Any time does: one that comes due at all does so again and again.
        if cron
            .find_next_occurrence(&DateTime::UNIX_EPOCH, false)
            .is_err()
        {
            return Err(refused("it never comes due".to_string()));
        }
        Ok(Schedule { cron, text })
    }

    /// The expression in one spelling, for telling whether two servers have the
    /// same.
    pub(crate) fn as_str(&self) -> &str {
        &self.text
    }

    /// The occurrences after `from`, soonest first and `from` itself not among
    /// them: those that have passed by `now`, and up to [`AHEAD`] that have not.
    pub(crate) fn upcoming(&self, from: DateTime<Utc>, now: DateTime<Utc>) -> Vec<DateTime<Utc>> {
        let end = now + HORIZON;
        let mut ahead = 0;
        self.cron
            .iter_after(from)
            .take_while(|&at| {
                ahead += usize::from(at > now);
                at <= end && ahead <= AHEAD
            })
            .collect()
    }
}

/// `expression` in lower case and single spaces, if it is what Hasura takes.
/// First without the stars in a list, which croner does not read, and then with
/// `*` for a field that says "every" the long way (`*/1`, `*,5`). Hasura takes such a day field for `*`, and croner
/// for a restriction, which would turn `0 0 */1 * 1` from Mondays into every
/// day.
fn normalize(expression: &str) -> Result<(String, String), String> {
    const NAMES: [&str; 19] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec", "mon",
        "tue", "wed", "thu", "fri", "sat", "sun",
    ];
    const MACROS: [&str; 5] = ["@yearly", "@monthly", "@weekly", "@daily", "@hourly"];

    let text = expression.to_lowercase();
    if MACROS.contains(&text.trim()) {
        return Ok((text.trim().to_string(), text.trim().to_string()));
    }
    let fields: Vec<&str> = text.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!(
            "it has {} fields and not the 5 of minute, hour, day of month, month and day of week",
            fields.len()
        ));
    }
    // croner reads past an empty item, and a name beside a digit as more digits.
    let number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let value = |text: &str| text == "*" || number(text) || NAMES.contains(&text);
    let standard = |item: &str| {
        let (range, step) = item.split_once('/').unwrap_or((item, "1"));
        range.split('-').all(value) && number(step)
    };
    let (mut given, mut normal) = (Vec::with_capacity(5), Vec::with_capacity(5));
    for field in fields {
        if !field.split(',').all(standard) {
            return Err(format!("{field:?} is not a field of standard cron"));
        }
        let rest: Vec<&str> = field
            .split(',')
            .filter(|item| !matches!(*item, "*" | "*/1"))
            .collect();
        let every = rest.len() < field.split(',').count();
        given.push(if rest.is_empty() {
            "*".to_string()
        } else {
            rest.join(",")
        });
        normal.push(if every { "*" } else { field });
    }
    Ok((given.join(" "), normal.join(" ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    fn at(text: &str) -> DateTime<Utc> {
        format!("{text}:00Z").parse().unwrap()
    }

    /// The first occurrences of `expression` after `from`.
    fn after(expression: &str, from: &str, count: usize) -> Vec<String> {
        let schedule =
            Schedule::parse("a", expression).unwrap_or_else(|e| panic!("{expression}: {e}"));
        schedule
            .cron
            .iter_after(at(from))
            .take(count)
            .map(|time| time.format("%Y-%m-%dT%H:%M").to_string())
            .collect()
    }

    #[test]
    fn occurrences_are_found() {
        for (expression, from, expected) in [
            // Strictly after, and across a year.
            (
                "* * * * *",
                "2026-12-31T23:58",
                vec!["2026-12-31T23:59", "2027-01-01T00:00"],
            ),
            (
                "0 22 * * 1-5",
                "2026-01-01T22:00",
                vec!["2026-01-02T22:00", "2026-01-05T22:00"],
            ),
            (
                "*/20 6,18 * * *",
                "2026-01-01T06:20",
                vec!["2026-01-01T06:40", "2026-01-01T18:00"],
            ),
            // From the 5th on, every 25.
            (
                "5/25 * * * *",
                "2026-01-01T00:00",
                vec!["2026-01-01T00:05", "2026-01-01T00:30", "2026-01-01T00:55"],
            ),
            (
                "10-30/10 0 1 * *",
                "2026-01-01T00:20",
                vec!["2026-01-01T00:30", "2026-02-01T00:10"],
            ),
            // Months without a 31st are passed over.
            (
                "0 0 31 * *",
                "2026-01-31T00:00",
                vec!["2026-03-31T00:00", "2026-05-31T00:00"],
            ),
            // Leap days: 2100 has none.
            (
                "0 0 29 2 *",
                "2024-02-29T00:00",
                vec!["2028-02-29T00:00", "2032-02-29T00:00"],
            ),
            ("0 0 29 2 *", "2096-02-29T00:00", vec!["2104-02-29T00:00"]),
            // Either day field when both are restricted. 2026-02-13 is both.
            (
                "0 0 13 * 5",
                "2026-02-06T00:00",
                vec![
                    "2026-02-13T00:00",
                    "2026-02-20T00:00",
                    "2026-02-27T00:00",
                    "2026-03-06T00:00",
                    "2026-03-13T00:00",
                ],
            ),
            (
                "0 0 15 * MON",
                "2026-01-12T00:00",
                vec!["2026-01-15T00:00", "2026-01-19T00:00"],
            ),
            // Not when one of them says "every", however it is spelled.
            (
                "0 0 */1 * 1",
                "2026-01-01T00:00",
                vec!["2026-01-05T00:00", "2026-01-12T00:00"],
            ),
            ("0 0 1 * *,5", "2026-01-01T00:00", vec!["2026-02-01T00:00"]),
            // Sunday is 0 and 7, and ends a range by name.
            ("0 0 * * 0", "2026-01-01T00:00", vec!["2026-01-04T00:00"]),
            ("0 0 * * 7", "2026-01-01T00:00", vec!["2026-01-04T00:00"]),
            (
                "0 0 * jan sat-sun",
                "2026-01-04T00:00",
                vec!["2026-01-10T00:00", "2026-01-11T00:00"],
            ),
            ("@weekly", "2026-01-01T00:00", vec!["2026-01-04T00:00"]),
            ("@yearly", "2026-01-01T00:00", vec!["2027-01-01T00:00"]),
            (" @Hourly ", "2026-01-01T00:00", vec!["2026-01-01T01:00"]),
        ] {
            assert_eq!(
                after(expression, from, expected.len()),
                expected,
                "{expression}"
            );
        }
    }

    #[test]
    fn what_is_not_standard_cron_is_refused() {
        for bad in [
            "",
            "daily",
            "* * * *",
            "0 * * * * *",
            "0 0 1 1 * 2030",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * 32 * *",
            "* * * 13 *",
            "* * * * 8",
            "30-10 * * * *",
            "*/0 * * * *",
            "1, * * * *",
            "*, * * * *",
            "*,99 * * * *",
            "-5 * * * *",
            "5- * * * *",
            "*-5 * * * *",
            "0 0 1 1jan *",
            "0 0 * * */mon",
            "/5 * * * *",
            "* * mon * *",
            "* * * mon *",
            "* * * * jan",
            // What croner has beyond it.
            "0 0 L * *",
            "0 0 15W * *",
            "0 0 * * 5#2",
            "0 0 * * 5L",
            "0 0 ? * 1",
            "0 0 1 * +1",
            "@reboot",
            // Read, and never due.
            "0 0 30 2 *",
            "0 0 31 4,6,9,11 *",
        ] {
            let refused = Schedule::parse("a", bad).unwrap_err();
            assert!(
                matches!(&refused, ConfigError::InvalidSchedule { trigger, .. } if trigger == "a"),
                "{bad}: {refused}"
            );
        }
    }

    #[test]
    fn as_many_are_ahead_as_hasura_has() {
        let every_minute = Schedule::parse("a", "* * * * *").unwrap();
        let now = at("2026-01-01T12:00") + TimeDelta::seconds(30);
        let slots = every_minute.upcoming(now, now);
        assert_eq!(slots.len(), AHEAD);
        assert_eq!(slots[0], at("2026-01-01T12:01"));
        assert_eq!(slots[AHEAD - 1], at("2026-01-01T13:40"));

        // Those that have passed come on top.
        let slots = every_minute.upcoming(now - TimeDelta::minutes(5), now);
        assert_eq!(slots.len(), AHEAD + 5);
        assert_eq!(slots[0], at("2026-01-01T11:56"));
        assert_eq!(slots[AHEAD + 4], at("2026-01-01T13:40"));

        // And none further off than the horizon.
        let yearly = Schedule::parse("a", "@yearly").unwrap();
        assert_eq!(yearly.upcoming(now, now), [at("2027-01-01T00:00")]);
        let leap = Schedule::parse("a", "0 0 29 2 *").unwrap();
        assert!(leap.upcoming(now, now).is_empty());
    }

    #[test]
    fn a_schedule_has_one_spelling() {
        let one = Schedule::parse("a", "0  0 * JAN *").unwrap();
        assert_eq!(one.as_str(), "0 0 * jan *");
        // Which is itself one that can be read.
        assert_eq!(Schedule::parse("a", one.as_str()).unwrap().text, one.text);
    }

    #[test]
    fn lateness_is_measured_against_the_tolerance() {
        let due = at("2026-01-01T00:00");
        for (seconds, tolerance, late) in [
            (-60, 0, false),
            (0, 0, false),
            (1, 0, true),
            (21_600, 21_600, false),
            (21_601, 21_600, true),
            (i64::from(u32::MAX), u64::MAX, false),
        ] {
            let now = due + TimeDelta::seconds(seconds);
            assert_eq!(too_late(due, now, tolerance), late, "{seconds} {tolerance}");
        }
        let now = due + TimeDelta::microseconds(21_600_000_001);
        assert!(too_late(due, now, 21_600));
    }

    fn trigger() -> CronTrigger {
        CronTrigger::new("eod reports", "0 22 * * 1-5", "https://example.com/hook")
    }

    #[test]
    fn hasuras_document_is_read_with_its_defaults() {
        let read: CronTrigger = serde_json::from_value(json!({
            "name": "eod reports",
            "webhook": "https://example.com/hook",
            "schedule": "0 22 * * 1-5",
            "include_in_metadata": true
        }))
        .unwrap();
        assert_eq!(read, trigger());
        read.validate().unwrap();
        let policy = read.retry_conf;
        assert_eq!(
            (
                policy.num_retries,
                policy.retry_interval_seconds,
                policy.timeout_seconds,
                policy.tolerance_seconds
            ),
            (0, 10, 60, 21_600)
        );
        let written = serde_json::to_value(&read).unwrap();
        assert_eq!(
            serde_json::from_value::<CronTrigger>(written).unwrap(),
            read
        );

        let read: ScheduledEvent = serde_json::from_value(json!({
            "webhook": "https://example.com/hook",
            "schedule_at": "2026-06-18T20:45:00+02:00",
            "payload": {"email": "a@example.com"},
            "headers": [{"name": "key", "value": "value"}],
            "retry_conf": {"num_retries": 3, "tolerance_seconds": 21675},
            "comment": "a comment"
        }))
        .unwrap();
        assert_eq!(read.schedule_at, at("2026-06-18T18:45"));
        assert_eq!(read.retry_conf.num_retries, 3);
        assert_eq!(read.retry_conf.timeout_seconds, 60);
        read.validate().unwrap();

        let refused = serde_json::from_value::<ScheduledEvent>(json!({
            "webhook": "https://example.com", "schedule_at": "2026-06-18T18:45:00Z",
            "request_transform": {}
        }));
        assert!(refused
            .unwrap_err()
            .to_string()
            .contains("request_transform"));
    }

    #[test]
    fn a_trigger_that_cannot_work_is_refused() {
        let bad = |change: fn(&mut CronTrigger)| {
            let mut trigger = trigger();
            change(&mut trigger);
            trigger.validate().unwrap_err().to_string()
        };
        for (refused, says) in [
            (bad(|t| t.name.clear()), "cron trigger name"),
            (bad(|t| t.schedule = "SECRET".into()), "schedule"),
            (bad(|t| t.webhook = None), "exactly one of webhook"),
            (
                bad(|t| t.webhook = Some("{{SECRET/a".into())),
                "never closed",
            ),
            (
                bad(|t| {
                    let mut both = Header::from_env("a", "B");
                    both.value = Some("SECRET".into());
                    t.headers = vec![both];
                }),
                "exactly one of value",
            ),
            (
                bad(|t| t.retry_conf.timeout_seconds = 0),
                "timeout_seconds is 0",
            ),
            (
                bad(|t| t.retry_conf.tolerance_seconds = u64::MAX),
                "tolerance_seconds",
            ),
            (bad(|t| t.payload = Some(json!([{"a\0": 1}]))), "payload"),
            (bad(|t| t.comment = Some("\0".into())), "comment"),
        ] {
            assert!(refused.contains(says), "{says}: {refused}");
        }
        assert_eq!(
            validate(&[trigger(), trigger()]),
            Err(ConfigError::DuplicateName("eod reports".into()))
        );
    }

    #[test]
    fn an_event_that_cannot_work_is_refused_without_its_secrets() {
        let good = ScheduledEvent::new(at("2026-01-01T00:00"), "https://example.com/hook");
        good.validate().unwrap();
        let bad = |change: fn(&mut ScheduledEvent)| {
            let mut event = good.clone();
            change(&mut event);
            event.validate().unwrap_err().to_string()
        };
        for (refused, says) in [
            (bad(|e| e.webhook = Some("ftp://SECRET".into())), "scheme"),
            (
                bad(|e| e.webhook_from_env = Some("HOOK".into())),
                "exactly one",
            ),
            (
                bad(|e| e.headers = vec![Header::new("a", "SECRET\n")]),
                "not a valid HTTP header",
            ),
            (
                bad(|e| e.schedule_at = DateTime::<Utc>::MAX_UTC),
                "schedule_at",
            ),
        ] {
            assert!(refused.contains(says), "{says}: {refused}");
            assert!(!refused.contains("SECRET"), "{refused}");
        }

        let mut named = good.clone();
        named.webhook = None;
        named.webhook_from_env = Some("HOOK".into());
        named.headers = vec![Header::new("a", "b"), Header::from_env("c", "TOKEN")];
        named.validate().unwrap();
        assert_eq!(named.variables().collect::<Vec<_>>(), ["HOOK", "TOKEN"]);

        // Templates name some too. What they make of the URL is not known here.
        named.webhook_from_env = None;
        named.webhook = Some("https://example.com:{{PORT}}/{{KEY}}".into());
        named.headers = vec![Header::new("a", "Bearer {{TOKEN}}")];
        named.validate().unwrap();
        assert_eq!(
            named.variables().collect::<Vec<_>>(),
            ["PORT", "KEY", "TOKEN"]
        );
    }
}
