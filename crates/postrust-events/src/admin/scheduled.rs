//! The admin routes for scheduled deliveries.
//!
//! | route | what it does |
//! |---|---|
//! | `GET /_/events/scheduled` | lists occurrences and one-off events, latest scheduled first |
//! | `GET /_/events/scheduled/{id}` | one of them with its payload and attempts |
//! | `POST /_/events/scheduled` | creates a one-off event |
//! | `POST /_/events/scheduled/{id}/cancel` | has a one-off event not delivered |
//!
//! A one-off event's webhook and headers are in its row, unlike a trigger's.
//! No query here selects those columns, so no answer can hold them.

use super::{
    parse_id, with_invocations, Administrator, Cursor, Invocation, ListQuery, Page, Refusal,
    Settings, Status, MAX_INVOCATIONS,
};
use crate::schedule::ScheduledEvent;
use crate::scheduler::{self, Cancellation, ScheduleError};
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use postrust_server::AppState;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use tracing::info;
use uuid::Uuid;

/// `one_off` is whether one-off events are delivered here. Where they are not,
/// one that was created would wait for ever.
pub(super) fn router(one_off: bool) -> Router<Arc<AppState>> {
    let mut all = get(list);
    let mut router = Router::new().route("/scheduled/{id}", get(show));
    if one_off {
        all = all.post(create);
        router = router.route("/scheduled/{id}/cancel", post(cancel));
    }
    router.route("/scheduled", all)
}

const STATUSES: &[Status] = &[
    Status::Pending,
    Status::Retrying,
    Status::Delivered,
    Status::Dead,
    Status::Cancelled,
];

/// As the list of events takes, and `type`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduledQuery {
    r#type: Option<String>,
    trigger: Option<String>,
    status: Option<String>,
    limit: Option<String>,
    before: Option<String>,
}

impl ScheduledQuery {
    /// Whether only one-off events are asked for, or only the others, and the
    /// rest.
    fn read(self) -> Result<(Option<bool>, Page), String> {
        let one_off = match self.r#type.as_deref() {
            None => None,
            Some("one_off") => Some(true),
            Some("cron") => Some(false),
            Some(_) => return Err("type must be one of cron, one_off".to_string()),
        };
        let query = ListQuery {
            trigger: self.trigger,
            status: self.status,
            limit: self.limit,
            before: self.before,
        };
        Ok((one_off, Page::read(query, STATUSES)?))
    }
}

/// A scheduled delivery without its payload.
#[derive(Debug, sqlx::FromRow)]
struct Summary {
    id: Uuid,
    trigger_name: Option<String>,
    scheduled_time: DateTime<Utc>,
    status: String,
    tries: i32,
    created_at: DateTime<Utc>,
    next_retry_at: DateTime<Utc>,
    settled_at: Option<DateTime<Utc>>,
    in_flight: bool,
}

impl Summary {
    fn json(&self) -> Value {
        let status = Status::from_column(&self.status);
        let due = status.is_some_and(|status| !status.settled());
        json!({
            "id": self.id,
            "type": if self.trigger_name.is_some() { "cron" } else { "one_off" },
            "trigger": self.trigger_name,
            "scheduled_time": self.scheduled_time,
            "status": status.map_or(self.status.as_str(), |status| status.name()),
            "in_flight": self.in_flight,
            "tries": self.tries,
            "created_at": self.created_at,
            "next_attempt_at": due.then_some(self.next_retry_at),
            "settled_at": self.settled_at,
        })
    }
}

async fn list(
    _: Administrator,
    State(state): State<Arc<AppState>>,
    query: Result<Query<ScheduledQuery>, QueryRejection>,
) -> Result<Json<Value>, Refusal> {
    let Query(query) = query.map_err(|e| Refusal::invalid(e.body_text()))?;
    let (one_off, page) = query.read().map_err(Refusal::invalid)?;

    let mut events: Vec<Summary> = sqlx::query_as(
        "SELECT id, trigger_name, scheduled_time, status, tries, created_at, next_retry_at,
                settled_at, coalesce(locked_until > now(), false) AS in_flight
         FROM postrust.scheduled_event
         WHERE ($1::text IS NULL OR trigger_name = $1)
           AND ($2::text IS NULL OR status = $2)
           AND ($3::timestamptz IS NULL OR (scheduled_time, id) < ($3, $4::uuid))
           AND ($6::boolean IS NULL OR (trigger_name IS NULL) = $6)
         ORDER BY scheduled_time DESC, id DESC
         LIMIT $5",
    )
    .bind(&page.trigger)
    .bind(page.status.map(Status::column))
    .bind(page.before.map(|cursor| cursor.at))
    .bind(page.before.map(|cursor| cursor.id))
    // One more than asked for, to know whether there is another page.
    .bind(i64::from(page.limit) + 1)
    .bind(one_off)
    .fetch_all(&state.pool)
    .await?;

    let next = page.next(&mut events, |event| Cursor {
        at: event.scheduled_time,
        id: event.id,
    });
    Ok(Json(json!({
        "events": events.iter().map(Summary::json).collect::<Vec<_>>(),
        "next": next,
    })))
}

/// The rest of it. A cron trigger's payload and comment are in its
/// configuration, and in the request of every attempt.
#[derive(sqlx::FromRow)]
struct Contents {
    #[sqlx(flatten)]
    summary: Summary,
    payload: Option<Value>,
    comment: Option<String>,
}

async fn show(
    _: Administrator,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, Refusal> {
    let id = parse_id(&id)?;
    let event: Contents = sqlx::query_as(
        "SELECT id, trigger_name, scheduled_time, status, tries, created_at, next_retry_at,
                settled_at, coalesce(locked_until > now(), false) AS in_flight, payload, comment
         FROM postrust.scheduled_event
         WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await?
    .ok_or_else(Refusal::not_found)?;
    let invocations: Vec<Invocation> = sqlx::query_as(
        "SELECT attempt, status_code, request, response, created_at
         FROM postrust.scheduled_event_invocation_log
         WHERE event_id = $1
         ORDER BY id DESC
         LIMIT $2",
    )
    .bind(id)
    .bind(MAX_INVOCATIONS as i64 + 1)
    .fetch_all(&state.pool)
    .await?;

    let mut body = event.summary.json();
    if event.summary.trigger_name.is_none() {
        body["payload"] = json!(event.payload);
        body["comment"] = json!(event.comment);
    }
    with_invocations(&mut body, invocations);
    Ok(Json(body))
}

/// Answers as Hasura's `create_scheduled_event` does, but with 201.
async fn create(
    _: Administrator,
    State(state): State<Arc<AppState>>,
    Extension(settings): Extension<Arc<Settings>>,
    event: Result<Json<ScheduledEvent>, JsonRejection>,
) -> Result<Response, Refusal> {
    let Json(event) = event.map_err(|e| Refusal::invalid(e.body_text()))?;
    let variables = settings.one_off.clone().unwrap_or_default();
    // Told now rather than found in the log of a failed attempt.
    scheduler::allowed(event.variables(), &variables)
        .map_err(|e| Refusal::invalid(e.to_string()))?;
    let id = event.create(&state.pool).await.map_err(|e| match e {
        ScheduleError::Invalid(e) => Refusal::invalid(e.to_string()),
        ScheduleError::Database(e) => Refusal::from(e),
    })?;
    info!(event_id = %id, "Scheduled event created by an administrator");
    let body = json!({"message": "success", "event_id": id});
    Ok((StatusCode::CREATED, Json(body)).into_response())
}

async fn cancel(
    _: Administrator,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, Refusal> {
    let id = parse_id(&id)?;
    let conflict = |code, message| Err(Refusal::new(StatusCode::CONFLICT, code, message));
    match ScheduledEvent::cancel(id, &state.pool).await? {
        Cancellation::Cancelled => {
            info!(event_id = %id, "Scheduled event cancelled by an administrator");
            Ok(Json(json!({"message": "success", "event_id": id})))
        }
        Cancellation::InFlight => conflict(
            "EVENTS_IN_FLIGHT",
            "the event is being delivered; try again when that has ended",
        ),
        Cancellation::Settled => conflict(
            "EVENTS_SETTLED",
            "the event was already delivered, given up on or cancelled",
        ),
        // A cron trigger's occurrence too, which would only be written down
        // again.
        Cancellation::NotFound => Err(Refusal::new(
            StatusCode::NOT_FOUND,
            "EVENTS_NOT_FOUND",
            "there is no one-off event with this id",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn a_page_can_be_of_one_type_and_of_cancelled_events() {
        let read = |r#type: Option<&str>, status: Option<&str>| {
            ScheduledQuery {
                r#type: r#type.map(str::to_string),
                status: status.map(str::to_string),
                ..ScheduledQuery::default()
            }
            .read()
            .map(|(one_off, page)| (one_off, page.status))
        };
        assert_eq!(read(None, None), Ok((None, None)));
        assert_eq!(read(Some("one_off"), None), Ok((Some(true), None)));
        assert_eq!(
            read(Some("cron"), Some("cancelled")),
            Ok((Some(false), Some(Status::Cancelled)))
        );
        assert!(read(Some("event"), None).is_err());
        assert!(read(None, Some("failed")).is_err());
        // A captured event cannot be cancelled, so asking for those is a slip.
        let query = ListQuery {
            status: Some("cancelled".into()),
            ..ListQuery::default()
        };
        assert!(Page::read(query, Status::OF_EVENTS).is_err());
    }
}
