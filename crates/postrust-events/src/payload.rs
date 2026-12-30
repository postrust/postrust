//! The body a webhook receives: [`Event`] for a change to a row, and
//! [`Occurrence`] for a scheduled delivery.
//!
//! Hasura's shape, so a handler written for Hasura needs no change:
//!
//! ```json
//! {
//!   "id": "...", "created_at": "...",
//!   "trigger": {"name": "..."},
//!   "table": {"schema": "...", "name": "..."},
//!   "event": {
//!     "op": "INSERT",
//!     "data": {"old": null, "new": {}},
//!     "session_variables": {}
//!   },
//!   "delivery_info": {"current_retry": 0, "max_retries": 0}
//! }
//! ```

use serde_json::{json, Value};

/// One captured event, as read from `postrust.event_log`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Event {
    pub id: uuid::Uuid,
    pub trigger: String,
    pub schema: String,
    /// The table the row is in. For a partitioned table, the partition.
    pub table: String,
    /// `INSERT`, `UPDATE` or `DELETE`, or `MANUAL` for one an administrator
    /// made, which has their payload in `new`.
    pub op: String,
    pub old: Option<Value>,
    pub new: Option<Value>,
    /// Hasura's session variables for a change made over GraphQL, the JWT's
    /// claims for one made over REST, every one of them, and nothing for any
    /// other. See the crate documentation for what that tells a webhook.
    pub session_variables: Option<Value>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// Deliveries already attempted.
    pub tries: u32,
}

impl Event {
    /// The JSON body for a delivery that may be retried `max_retries` times.
    pub fn body(&self, max_retries: u32) -> Value {
        json!({
            "id": self.id,
            "created_at": self.created_at,
            "trigger": {"name": self.trigger},
            "table": {"schema": self.schema, "name": self.table},
            "event": {
                "op": self.op,
                "data": {"old": self.old, "new": self.new},
                "session_variables": self.session_variables,
            },
            "delivery_info": {"current_retry": self.tries, "max_retries": max_retries},
        })
    }
}

/// One delivery made because its time had come: an occurrence of a cron trigger,
/// or a one-off event.
///
/// ```json
/// {"id": "...", "name": "...", "scheduled_time": "2026-01-02T03:00:00Z",
///  "payload": {}, "comment": "..."}
/// ```
///
/// As Hasura sends it, which leaves out what there is not: `name` for a one-off
/// event, `comment` where there is none, and `created_at` for a cron trigger.
/// `payload` is always there, and null when none was given. There is no
/// `delivery_info`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Occurrence {
    /// The same on every attempt at this delivery.
    pub id: uuid::Uuid,
    /// The cron trigger, or `None` for a one-off event.
    pub name: Option<String>,
    /// When it was due, which is not when it is sent.
    pub scheduled_time: chrono::DateTime<chrono::Utc>,
    pub payload: Option<Value>,
    pub comment: Option<String>,
    /// When a one-off event was created. Not known to a cron trigger's webhook:
    /// its occurrences are written down in advance, when is nobody's business.
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl Occurrence {
    /// The JSON body.
    pub fn body(&self) -> Value {
        let mut body = json!({
            "id": self.id,
            "scheduled_time": self.scheduled_time,
            "payload": self.payload,
        });
        if let Some(name) = &self.name {
            body["name"] = json!(name);
        }
        if let Some(comment) = &self.comment {
            body["comment"] = json!(comment);
        }
        if let Some(created_at) = &self.created_at {
            body["created_at"] = json!(created_at);
        }
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn the_body_is_hasuras() {
        let event = Event {
            id: uuid::Uuid::nil(),
            trigger: "order_paid".into(),
            schema: "shop".into(),
            table: "orders".into(),
            op: "INSERT".into(),
            old: None,
            new: Some(json!({"id": 1})),
            session_variables: Some(json!({"x-hasura-role": "user"})),
            created_at: "2026-01-02T03:04:05.678901Z".parse().unwrap(),
            tries: 2,
        };
        assert_eq!(
            event.body(5),
            json!({
                "id": "00000000-0000-0000-0000-000000000000",
                "created_at": "2026-01-02T03:04:05.678901Z",
                "trigger": {"name": "order_paid"},
                "table": {"schema": "shop", "name": "orders"},
                "event": {
                    "op": "INSERT",
                    "data": {"old": null, "new": {"id": 1}},
                    "session_variables": {"x-hasura-role": "user"}
                },
                "delivery_info": {"current_retry": 2, "max_retries": 5}
            })
        );
    }

    #[test]
    fn the_scheduled_body_is_hasuras() {
        let cron = Occurrence {
            id: uuid::Uuid::nil(),
            name: Some("eod_reports".into()),
            scheduled_time: "2026-01-02T22:00:00Z".parse().unwrap(),
            payload: Some(json!({"a": [1, null]})),
            comment: Some("nightly".into()),
            created_at: None,
        };
        assert_eq!(
            cron.body(),
            json!({
                "id": "00000000-0000-0000-0000-000000000000",
                "name": "eod_reports",
                "scheduled_time": "2026-01-02T22:00:00Z",
                "payload": {"a": [1, null]},
                "comment": "nightly"
            })
        );

        let once = Occurrence {
            name: None,
            payload: None,
            comment: None,
            created_at: Some("2026-01-01T00:00:00.5Z".parse().unwrap()),
            ..cron
        };
        assert_eq!(
            once.body(),
            json!({
                "id": "00000000-0000-0000-0000-000000000000",
                "scheduled_time": "2026-01-02T22:00:00Z",
                "payload": null,
                "created_at": "2026-01-01T00:00:00.500Z"
            })
        );
    }
}
