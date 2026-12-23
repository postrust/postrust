//! The body a webhook receives.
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
    /// `INSERT`, `UPDATE` or `DELETE`.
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
}
