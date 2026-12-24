//! The admin routes: what became of the events, and another try for one.
//!
//! | route | what it does |
//! |---|---|
//! | `GET /_/events` | lists events, newest first |
//! | `GET /_/events/{id}` | one event with its rows and its attempts |
//! | `POST /_/events/{id}/redeliver` | has it delivered again |
//! | `POST /_/events/invoke` | makes one by hand, on a server that offers it |
//!
//! Those for scheduled deliveries are under `/_/events/scheduled`, in
//! [`scheduled`]: a plugin has one prefix.
//!
//! They show rows of every watched table and the claims of whoever wrote them,
//! past every grant and policy those tables have. So each needs an
//! administrator, [`Administrator`] is the first thing every handler asks for,
//! and a server that was not told who its administrators are has none.
//!
//! No response holds a webhook's URL or a header's value. Neither is in the
//! outbox to begin with, and a response that repeats one is masked before it
//! is logged; see [`crate::worker`].

mod scheduled;

use crate::schedule::check_content;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Extension, FromRequestParts, OptionalFromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use postrust_auth::hasura::{self, HasuraAuthConfig, SecretOutcome};
use postrust_server::{AppState, User};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use tracing::{error, info};
use uuid::Uuid;

/// Where the routes are served.
pub(crate) const PREFIX: &str = "/_/events";

const DEFAULT_LIMIT: u16 = 50;
const MAX_LIMIT: u16 = 200;

/// How many of an event's attempts are shown, the latest ones. An event can
/// have as many as its trigger allows retries, each with the rows in it.
const MAX_INVOCATIONS: usize = 100;

/// What the handlers know beside the server's state.
#[derive(Clone)]
pub(crate) struct Settings {
    /// The database role whose tokens are an administrator's, if there is one.
    pub(crate) admin_role: Option<String>,
    /// The triggers this server delivers for.
    pub(crate) triggers: Vec<String>,
    /// The same by name, with what an event made by hand needs, or `None` if
    /// none may be made.
    pub(crate) manual: Option<HashMap<String, Invocable>>,
    /// Whether there are scheduled deliveries to show.
    pub(crate) scheduled: bool,
    /// The variables a one-off event may name, or `None` if none may be
    /// created.
    pub(crate) one_off: Option<BTreeSet<String>>,
}

/// A trigger as invoking it by hand sees it.
#[derive(Clone)]
pub(crate) struct Invocable {
    pub(crate) schema: String,
    pub(crate) table: String,
    pub(crate) enabled: bool,
}

pub(crate) fn router(settings: Settings) -> Router<Arc<AppState>> {
    let mut router = Router::new()
        .route("/", get(list))
        .route("/{id}", get(show))
        .route("/{id}/redeliver", post(redeliver));
    if settings.manual.is_some() {
        router = router.route("/invoke", post(invoke));
    }
    if settings.scheduled {
        router = router.merge(scheduled::router(settings.one_off.is_some()));
    }
    router
        .layer(Extension(Arc::new(settings)))
        // Rows and claims, which no cache on the way should keep.
        .layer(axum::middleware::map_response(
            |mut response: Response| async {
                response
                    .headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                response
            },
        ))
}

// ---------------------------------------------------------------------------
// Who may.
// ---------------------------------------------------------------------------

/// Proof that the request is an administrator's. Extracted before anything
/// else, so that a stranger is not even told that an id is malformed.
///
/// Either of two things proves it:
///
/// - the Hasura admin secret, checked as GraphQL checks it. With an
///   `x-hasura-role` beside it that is not `admin` it does not: the caller
///   asked to be treated as that role, which is not an administrator.
/// - a verified token whose database role is the one given to
///   [`EventTriggers::admin_role`](crate::EventTriggers::admin_role).
///
/// A token's `x-hasura-role: admin` is not enough. Its claims are the issuer's
/// word about GraphQL permissions, and these routes are beside those.
struct Administrator;

impl FromRequestParts<Arc<AppState>> for Administrator {
    type Rejection = Refusal;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let headers: Vec<(&str, &str)> = parts
            .headers
            .iter()
            .filter_map(|(name, value)| Some((name.as_str(), value.to_str().ok()?)))
            .collect();
        match by_secret(state.config.hasura_admin_secret.as_deref(), &headers) {
            Some(Ok(())) => return Ok(Administrator),
            Some(Err(refusal)) => return Err(refusal),
            None => {}
        }

        // `Option`, so that the anonymous role is never the administrator's,
        // whatever it is called.
        let user =
            <User as OptionalFromRequestParts<Arc<AppState>>>::from_request_parts(parts, state)
                .await
                .map_err(Refusal::Token)?;
        let admin_role = parts
            .extensions
            .get::<Arc<Settings>>()
            .and_then(|settings| settings.admin_role.as_deref());
        by_role(user.as_ref().map(User::role), admin_role).map(|()| Administrator)
    }
}

/// What the admin secret settles, or `None` if a token has to.
fn by_secret(configured: Option<&str>, headers: &[(&str, &str)]) -> Option<Result<(), Refusal>> {
    let config = HasuraAuthConfig {
        // An empty one would be matched by an empty header.
        admin_secret: configured
            .filter(|secret| !secret.is_empty())
            .map(str::to_string),
        unauthorized_role: None,
    };
    match hasura::from_admin_secret(&config, headers) {
        SecretOutcome::Accepted(identity) if identity.role == hasura::ADMIN_ROLE => Some(Ok(())),
        SecretOutcome::Accepted(_) => Some(Err(Refusal::not_an_administrator())),
        SecretOutcome::Rejected => Some(Err(Refusal::unauthenticated(hasura::SECRET_INVALID))),
        SecretOutcome::Absent | SecretOutcome::NotConfigured => None,
    }
}

/// `role` is the verified token's, or `None` if there was no token.
fn by_role(role: Option<&str>, admin_role: Option<&str>) -> Result<(), Refusal> {
    match (role, admin_role) {
        (None, _) => Err(Refusal::unauthenticated(
            "these routes require an administrator",
        )),
        (Some(role), Some(admin)) if role == admin => Ok(()),
        (Some(_), _) => Err(Refusal::not_an_administrator()),
    }
}

/// Why a request is not answered, in the shape of the API's own errors.
#[derive(Debug)]
enum Refusal {
    Own {
        status: StatusCode,
        code: &'static str,
        message: String,
    },
    /// The token was refused, in the words REST refuses it with.
    Token(postrust_server::Error),
}

impl Refusal {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Refusal::Own {
            status,
            code,
            message: message.into(),
        }
    }

    fn unauthenticated(message: &str) -> Self {
        Refusal::new(StatusCode::UNAUTHORIZED, "EVENTS_UNAUTHENTICATED", message)
    }

    fn not_an_administrator() -> Self {
        Refusal::new(
            StatusCode::FORBIDDEN,
            "EVENTS_FORBIDDEN",
            "these routes require an administrator",
        )
    }

    fn invalid(message: impl Into<String>) -> Self {
        Refusal::new(StatusCode::BAD_REQUEST, "EVENTS_INVALID", message)
    }

    fn not_found() -> Self {
        Refusal::new(
            StatusCode::NOT_FOUND,
            "EVENTS_NOT_FOUND",
            "there is no event with this id",
        )
    }
}

/// The database failing is the operator's to fix, whoever asked: not a 401 for
/// a grant the server's own role lacks.
impl From<sqlx::Error> for Refusal {
    fn from(e: sqlx::Error) -> Self {
        error!("An event admin route could not use the outbox: {e}");
        Refusal::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "EVENTS_DATABASE",
            "the event outbox could not be used; the server's log says why",
        )
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let (status, code, message) = match self {
            Refusal::Own {
                status,
                code,
                message,
            } => (status, code, message),
            Refusal::Token(e) => return e.into_response(),
        };
        let body = json!({"code": code, "message": message, "details": null, "hint": null});
        let mut response = (status, Json(body)).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

// ---------------------------------------------------------------------------
// What is asked for. No IO.
// ---------------------------------------------------------------------------

/// Where an event stands, as the routes name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    /// Not attempted yet.
    Pending,
    /// Attempted without success, and to be attempted again.
    Retrying,
    Delivered,
    /// Out of retries, or for a scheduled delivery too late.
    Dead,
    /// Only a one-off scheduled event can be.
    Cancelled,
}

impl Status {
    /// Those a captured event can have.
    const OF_EVENTS: &'static [Status] = &[
        Status::Pending,
        Status::Retrying,
        Status::Delivered,
        Status::Dead,
    ];

    /// Each with what the routes call it and what the outbox does. The
    /// outbox's `error` does not say whether there will be another attempt,
    /// which is what somebody looking at it wants to know.
    const ALL: [(Status, &'static str, &'static str); 5] = [
        (Status::Pending, "pending", "pending"),
        (Status::Retrying, "retrying", "error"),
        (Status::Delivered, "delivered", "delivered"),
        (Status::Dead, "dead", "dead"),
        (Status::Cancelled, "cancelled", "cancelled"),
    ];

    fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().find(|s| s.1 == name).map(|s| s.0)
    }

    fn from_column(column: &str) -> Option<Self> {
        Self::ALL.iter().find(|s| s.2 == column).map(|s| s.0)
    }

    fn name(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Retrying => "retrying",
            Status::Delivered => "delivered",
            Status::Dead => "dead",
            Status::Cancelled => "cancelled",
        }
    }

    fn column(self) -> &'static str {
        match self {
            Status::Retrying => "error",
            other => other.name(),
        }
    }

    fn settled(self) -> bool {
        !matches!(self, Status::Pending | Status::Retrying)
    }
}

/// The query string of the list, as text. An unknown key is refused: a filter
/// misspelled would otherwise list everything as if it had matched.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    trigger: Option<String>,
    status: Option<String>,
    limit: Option<String>,
    before: Option<String>,
}

/// The same, understood.
#[derive(Debug, PartialEq)]
struct Page {
    trigger: Option<String>,
    status: Option<Status>,
    limit: u16,
    before: Option<Cursor>,
}

impl Page {
    /// `statuses` are those that can be asked for.
    fn read(query: ListQuery, statuses: &[Status]) -> Result<Self, String> {
        // PostgreSQL has no text with a NUL in it.
        if query.trigger.as_ref().is_some_and(|t| t.contains('\0')) {
            return Err("trigger is not a trigger's name".to_string());
        }
        let status = query
            .status
            .map(|name| {
                Status::from_name(&name)
                    .filter(|status| statuses.contains(status))
                    .ok_or_else(|| {
                        let names: Vec<&str> = statuses.iter().map(|s| s.name()).collect();
                        format!("status must be one of {}", names.join(", "))
                    })
            })
            .transpose()?;
        let limit = match query.limit {
            None => DEFAULT_LIMIT,
            Some(limit) => limit
                .parse()
                .ok()
                .filter(|limit| (1..=MAX_LIMIT).contains(limit))
                .ok_or_else(|| format!("limit must be a number from 1 to {MAX_LIMIT}"))?,
        };
        let before = query
            .before
            .map(|text| {
                Cursor::parse(&text).ok_or("before must be the \"next\" of an earlier page")
            })
            .transpose()?;
        Ok(Page {
            trigger: query.trigger,
            status,
            limit,
            before,
        })
    }
}

impl Page {
    /// Cut `rows`, of which there is one more than asked for if there is another
    /// page, to this one. Where the next starts, if it does.
    fn next<T>(&self, rows: &mut Vec<T>, cursor: impl Fn(&T) -> Cursor) -> Option<String> {
        let more = rows.len() > usize::from(self.limit);
        rows.truncate(usize::from(self.limit));
        rows.last().filter(|_| more).map(|last| cursor(last).text())
    }
}

/// The last event of a page. The position itself and not only the event's id,
/// so that it still works once cleanup has deleted the event. Unlike an
/// offset, it neither repeats nor skips events when new ones arrive.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Cursor {
    /// What the list is in order of: when an event was captured, or when a
    /// scheduled delivery is due.
    at: DateTime<Utc>,
    id: Uuid,
}

impl Cursor {
    /// Microseconds are all the precision PostgreSQL has.
    fn text(&self) -> String {
        format!("{}_{}", self.at.timestamp_micros(), self.id)
    }

    fn parse(text: &str) -> Option<Self> {
        let (micros, id) = text.split_once('_')?;
        Some(Cursor {
            at: DateTime::from_timestamp_micros(micros.parse().ok()?)?,
            id: id.parse().ok()?,
        })
    }
}

fn parse_id(id: &str) -> Result<Uuid, Refusal> {
    id.parse()
        .map_err(|_| Refusal::invalid("an event's id is a UUID"))
}

/// Whether an event may be redelivered. Any may that this server would then
/// deliver, wherever it stands, except one being delivered right now: that
/// attempt's outcome would be recorded over the redelivery.
fn redeliverable(trigger: &str, in_flight: bool, configured: &[String]) -> Result<(), Refusal> {
    let conflict = |code, message: String| Err(Refusal::new(StatusCode::CONFLICT, code, message));
    if !configured.iter().any(|name| name == trigger) {
        return conflict(
            "EVENTS_NOT_CONFIGURED",
            format!("this server has no trigger {trigger:?}, so it would not deliver the event"),
        );
    }
    if in_flight {
        return conflict(
            "EVENTS_IN_FLIGHT",
            "the event is being delivered; try again when that has ended".to_string(),
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Handlers.
// ---------------------------------------------------------------------------

/// An event without its rows.
#[derive(Debug, sqlx::FromRow)]
struct Summary {
    id: Uuid,
    trigger_name: String,
    schema_name: String,
    table_name: String,
    op: String,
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
            "trigger": self.trigger_name,
            "table": {"schema": self.schema_name, "name": self.table_name},
            "op": self.op,
            "status": status.map_or(self.status.as_str(), |status| status.name()),
            "in_flight": self.in_flight,
            "tries": self.tries,
            "created_at": self.created_at,
            // Left over from the last attempt once there is no next one.
            "next_attempt_at": due.then_some(self.next_retry_at),
            "settled_at": self.settled_at,
        })
    }
}

async fn list(
    _: Administrator,
    State(state): State<Arc<AppState>>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<Value>, Refusal> {
    let Query(query) = query.map_err(|e| Refusal::invalid(e.body_text()))?;
    let page = Page::read(query, Status::OF_EVENTS).map_err(Refusal::invalid)?;

    let mut events: Vec<Summary> = sqlx::query_as(
        "SELECT id, trigger_name, schema_name, table_name, op, status, tries, created_at,
                next_retry_at, settled_at, coalesce(locked_until > now(), false) AS in_flight
         FROM postrust.event_log
         WHERE ($1::text IS NULL OR trigger_name = $1)
           AND ($2::text IS NULL OR status = $2)
           AND ($3::timestamptz IS NULL OR (created_at, id) < ($3, $4::uuid))
         ORDER BY created_at DESC, id DESC
         LIMIT $5",
    )
    .bind(&page.trigger)
    .bind(page.status.map(Status::column))
    .bind(page.before.map(|cursor| cursor.at))
    .bind(page.before.map(|cursor| cursor.id))
    // One more than asked for, to know whether there is another page.
    .bind(i64::from(page.limit) + 1)
    .fetch_all(&state.pool)
    .await?;

    let next = page.next(&mut events, |event| Cursor {
        at: event.created_at,
        id: event.id,
    });
    Ok(Json(json!({
        "events": events.iter().map(Summary::json).collect::<Vec<_>>(),
        "next": next,
    })))
}

/// The rest of an event.
#[derive(sqlx::FromRow)]
struct Contents {
    #[sqlx(flatten)]
    summary: Summary,
    old: Option<Value>,
    new: Option<Value>,
    session_variables: Option<Value>,
}

type Invocation = (i32, Option<i32>, Value, Option<String>, DateTime<Utc>);

/// Add an event's latest attempts to what is shown of it. `rows` are latest
/// first, one more than are shown if there is one.
fn with_invocations(body: &mut Value, mut rows: Vec<Invocation>) {
    body["invocations_truncated"] = json!(rows.len() > MAX_INVOCATIONS);
    rows.truncate(MAX_INVOCATIONS);
    body["invocations"] = rows
        .into_iter()
        .map(|(attempt, status_code, request, response, created_at)| {
            json!({
                "attempt": attempt,
                "status_code": status_code,
                "request": request,
                "response": response,
                "created_at": created_at,
            })
        })
        .collect();
}

async fn show(
    _: Administrator,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, Refusal> {
    let id = parse_id(&id)?;
    let event: Contents = sqlx::query_as(
        "SELECT id, trigger_name, schema_name, table_name, op, status, tries, created_at,
                next_retry_at, settled_at, coalesce(locked_until > now(), false) AS in_flight,
                old, new, session_variables
         FROM postrust.event_log
         WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await?
    .ok_or_else(Refusal::not_found)?;

    let invocations: Vec<Invocation> = sqlx::query_as(
        "SELECT attempt, status_code, request, response, created_at
         FROM postrust.event_invocation_log
         WHERE event_id = $1
         ORDER BY id DESC
         LIMIT $2",
    )
    .bind(id)
    .bind(MAX_INVOCATIONS as i64 + 1)
    .fetch_all(&state.pool)
    .await?;

    let mut body = event.summary.json();
    body["data"] = json!({"old": event.old, "new": event.new});
    body["session_variables"] = json!(event.session_variables);
    with_invocations(&mut body, invocations);
    Ok(Json(body))
}

/// Make an event as it was when it was captured: pending, due now and with
/// `tries` at 0, so it has all its trigger's retries again. The attempts
/// already logged are kept, and the new ones are numbered from 1 again.
async fn redeliver(
    _: Administrator,
    State(state): State<Arc<AppState>>,
    Extension(settings): Extension<Arc<Settings>>,
    Path(id): Path<String>,
) -> Result<Response, Refusal> {
    let id = parse_id(&id)?;
    let mut tx = state.pool.begin().await?;
    // Locked, so that no worker claims it between the look and the reset. By
    // the clock and not `now()`, which stands still while the lock is awaited.
    let (trigger, in_flight): (String, bool) = sqlx::query_as(
        "SELECT trigger_name, coalesce(locked_until > clock_timestamp(), false)
         FROM postrust.event_log
         WHERE id = $1
         FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(Refusal::not_found)?;
    redeliverable(&trigger, in_flight, &settings.triggers)?;

    let event: Summary = sqlx::query_as(
        "UPDATE postrust.event_log
         SET status = 'pending', tries = 0, next_retry_at = now(), locked_until = NULL,
             settled_at = NULL
         WHERE id = $1
         RETURNING id, trigger_name, schema_name, table_name, op, status, tries, created_at,
                   next_retry_at, settled_at, false AS in_flight",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    wake(&mut tx, &trigger).await?;
    tx.commit().await?;

    info!(%trigger, event_id = %id, "Event reset by an administrator, to be delivered again");
    Ok((StatusCode::ACCEPTED, Json(event.json())).into_response())
}

/// Have the deliveries of `trigger` looked at. Sent on commit, as the capture
/// trigger's is.
async fn wake(tx: &mut sqlx::PgTransaction<'_>, trigger: &str) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_notify($1, $2)")
        .bind(crate::WAKE_CHANNEL)
        .bind(trigger)
        .execute(&mut **tx)
        .await
        .map(drop)
}

/// The arguments of Hasura's `invoke_event_trigger`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Invoke {
    name: String,
    /// Any JSON, null included, but it has to be there.
    payload: Value,
    source: Option<String>,
}

/// Make an event with the payload given, as if a row had been written. What
/// becomes of it from here on is what becomes of any other.
///
/// Its session is an administrator's, whichever way that was proved: the
/// claims of a token are not passed on, since whoever invokes a trigger to try
/// it out does not expect the webhook to read them.
async fn invoke(
    _: Administrator,
    State(state): State<Arc<AppState>>,
    Extension(settings): Extension<Arc<Settings>>,
    invoke: Result<Json<Invoke>, JsonRejection>,
) -> Result<Response, Refusal> {
    let Json(invoke) = invoke.map_err(|e| Refusal::invalid(e.body_text()))?;
    // Hasura's name for the one database there is here.
    if invoke.source.is_some_and(|source| source != "default") {
        return Err(Refusal::invalid(
            "there is one source here, and it is called \"default\"",
        ));
    }
    let trigger = invoke.name;
    let found = settings.manual.as_ref().and_then(|all| all.get(&trigger));
    let Some(invocable) = found else {
        return Err(Refusal::new(
            StatusCode::NOT_FOUND,
            "EVENTS_NOT_CONFIGURED",
            format!("this server has no event trigger {trigger:?}"),
        ));
    };
    if !invocable.enabled {
        return Err(Refusal::new(
            StatusCode::BAD_REQUEST,
            "EVENTS_NOT_MANUAL",
            format!("event trigger {trigger:?} does not have enable_manual"),
        ));
    }
    let payload = Some(invoke.payload);
    check_content(&trigger, &payload, &None).map_err(|e| Refusal::invalid(e.to_string()))?;

    let mut tx = state.pool.begin().await?;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO postrust.event_log
             (trigger_name, schema_name, table_name, op, new, session_variables)
         VALUES ($1, $2, $3, 'MANUAL', $4, $5)
         RETURNING id",
    )
    .bind(&trigger)
    .bind(&invocable.schema)
    .bind(&invocable.table)
    .bind(&payload)
    .bind(json!({"x-hasura-role": hasura::ADMIN_ROLE}))
    .fetch_one(&mut *tx)
    .await?;
    wake(&mut tx, &trigger).await?;
    tx.commit().await?;

    crate::metrics::invoked(&trigger);
    info!(%trigger, event_id = %id, "Event trigger invoked by an administrator");
    Ok((StatusCode::CREATED, Json(json!({"event_id": id}))).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn status_of(result: Result<(), Refusal>) -> u16 {
        match result {
            Ok(()) => 200,
            Err(refusal) => refusal.into_response().status().as_u16(),
        }
    }

    #[test]
    fn the_secret_admits_an_administrator_and_nobody_else() {
        let ask =
            |configured, headers: &[(&str, &str)]| by_secret(configured, headers).map(status_of);
        let right = ("x-hasura-admin-secret", "sesame");
        assert_eq!(ask(Some("sesame"), &[right]), Some(200));
        assert_eq!(
            ask(Some("sesame"), &[right, ("x-hasura-role", "admin")]),
            Some(200)
        );
        assert_eq!(
            ask(Some("sesame"), &[right, ("x-hasura-role", "user")]),
            Some(403)
        );
        assert_eq!(ask(Some("other"), &[right]), Some(401));
        // Naming the role proves nothing.
        assert_eq!(ask(Some("sesame"), &[("x-hasura-role", "admin")]), None);
        assert_eq!(ask(None, &[right]), None);
        assert_eq!(ask(Some(""), &[("x-hasura-admin-secret", "")]), None);
    }

    #[test]
    fn a_token_admits_only_the_role_that_was_named() {
        assert_eq!(status_of(by_role(Some("ops"), Some("ops"))), 200);
        assert_eq!(status_of(by_role(Some("user"), Some("ops"))), 403);
        assert_eq!(status_of(by_role(Some("admin"), None)), 403);
        assert_eq!(status_of(by_role(None, Some("ops"))), 401);
        assert_eq!(status_of(by_role(None, None)), 401);
    }

    #[test]
    fn statuses_go_both_ways() {
        for (status, name, column) in Status::ALL {
            assert_eq!(Status::from_name(name), Some(status));
            assert_eq!(Status::from_column(column), Some(status));
            assert_eq!((status.name(), status.column()), (name, column));
        }
        assert_eq!(Status::from_name("error"), None);
        assert_eq!(Status::from_column("retrying"), None);
    }

    fn page(query: ListQuery) -> Result<Page, String> {
        Page::read(query, Status::OF_EVENTS)
    }

    #[test]
    fn a_page_has_defaults_and_bounds() {
        assert_eq!(
            page(ListQuery::default()),
            Ok(Page {
                trigger: None,
                status: None,
                limit: 50,
                before: None
            })
        );
        for (limit, good) in [
            ("1", true),
            ("200", true),
            ("0", false),
            ("201", false),
            ("-1", false),
            ("ten", false),
            ("", false),
        ] {
            let query = ListQuery {
                limit: Some(limit.into()),
                ..ListQuery::default()
            };
            assert_eq!(page(query).is_ok(), good, "{limit}");
        }
        for query in [
            ListQuery {
                status: Some("failed".into()),
                ..ListQuery::default()
            },
            ListQuery {
                trigger: Some("a\0".into()),
                ..ListQuery::default()
            },
        ] {
            assert!(page(query).is_err());
        }
    }

    #[test]
    fn a_cursor_round_trips_and_nothing_else_is_one() {
        let cursor = Cursor {
            at: "2026-01-02T03:04:05.678901Z".parse().unwrap(),
            id: Uuid::from_u128(7),
        };
        assert_eq!(Cursor::parse(&cursor.text()), Some(cursor));
        for bad in ["", "_", "1", "x_y", &format!("{}_{}", i64::MAX, cursor.id)] {
            assert_eq!(Cursor::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn an_event_is_redelivered_only_when_that_can_work() {
        let configured = ["a".to_string()];
        assert_eq!(status_of(redeliverable("a", false, &configured)), 200);
        assert_eq!(status_of(redeliverable("a", true, &configured)), 409);
        assert_eq!(status_of(redeliverable("b", false, &configured)), 409);
    }
}
