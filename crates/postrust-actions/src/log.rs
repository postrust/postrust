//! The statements on `postrust.action_log`. See [`crate::sql`] for the table.
//!
//! A row is `created` by the mutation, `processing` once a worker has taken
//! it, and then `completed` or `error` for good. It is taken once and never
//! put back, so a handler is called at most once for it.

use postrust_server::graphql::context::GraphQLContext;
use serde_json::{json, Value as Json};
use sqlx::{PgConnection, PgPool};
use std::time::Duration;
use uuid::Uuid;

/// Write down a call of the action `name` in the transaction the mutation's
/// other writes are in, and return its id. The call is made if and only if
/// that transaction commits.
///
/// The error is for the log and not for the client.
pub(crate) async fn enqueue(
    caller: &GraphQLContext,
    name: &str,
    input: &Json,
    headers: &[(String, String)],
    session: &Json,
) -> Result<Uuid, String> {
    let mut write = caller.write.lock().await;
    let queued = async {
        // As the server opens it for the first write of an operation: whether
        // this or a table's is first makes no difference to the ones after.
        if write.is_none() {
            let mut tx = caller.pool.begin().await.map_err(|e| e.to_string())?;
            let session = caller.session();
            session
                .apply_sqlx(&mut tx)
                .await
                .map_err(|e| e.to_string())?;
            *write = Some(tx);
        }
        // Taken out for as long as its role is not the caller's, and put
        // back only once it is again. Whatever stops this half way -- an
        // error, or the request being dropped while it waits on the
        // database -- then rolls the transaction back, and nothing else can
        // run in it as the server's own role.
        let Some(mut tx) = write.take() else {
            return Err("there is no transaction".to_string());
        };
        let id = insert(&mut tx, name, input, headers, session)
            .await
            .map_err(|e| e.to_string())?;
        *write = Some(tx);
        Ok(id)
    }
    .await;
    queued
}

/// The transaction runs as the caller's database role, which has no rights on
/// the log and must not have. So the row is written as the role the server
/// connects as, and the caller's is put back.
///
/// `SECURITY DEFINER` on a function would do the same, and any role that could
/// call it could have a handler called with a session it made up.
async fn insert(
    tx: &mut PgConnection,
    name: &str,
    input: &Json,
    headers: &[(String, String)],
    session: &Json,
) -> Result<Uuid, sqlx::Error> {
    // Random, and all that keeps callers who share a session (every anonymous
    // one, say) from each other's results.
    let id = Uuid::new_v4();
    let role: String = sqlx::query_scalar("SELECT pg_catalog.current_setting('role')")
        .fetch_one(&mut *tx)
        .await?;
    set_role(tx, "none").await?;
    sqlx::query(
        "INSERT INTO postrust.action_log
             (id, action_name, input_payload, request_headers, session_variables)
         VALUES ($1, $2, $3::pg_catalog.json, $4::pg_catalog.json, $5)",
    )
    .bind(id)
    .bind(name)
    .bind(input.to_string())
    .bind((!headers.is_empty()).then(|| json!(headers).to_string()))
    .bind(session)
    .execute(&mut *tx)
    .await?;
    set_role(tx, &role).await?;
    Ok(id)
}

/// `SET LOCAL ROLE`, which takes no parameter.
async fn set_role(tx: &mut PgConnection, role: &str) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_catalog.set_config('role', $1, true)")
        .bind(role)
        .execute(tx)
        .await
        .map(|_| ())
}

/// The call `id` of the action `name`, as the query field answers it, if
/// there is one `session` may read. `None` for the session is an
/// administrator, who may read any.
///
/// One statement, so that a call of somebody else's cannot be told from one
/// that never was.
pub(crate) async fn read(
    pool: &PgPool,
    name: &str,
    id: Uuid,
    session: Option<&Json>,
) -> Result<Option<Json>, String> {
    type Row = (
        chrono::DateTime<chrono::Utc>,
        Option<String>,
        Option<String>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT created_at, response_payload::text, errors::text
         FROM postrust.action_log
         WHERE id = $1 AND action_name = $2 AND ($3 OR session_variables = $4)",
    )
    .bind(id)
    .bind(name)
    .bind(session.is_none())
    .bind(session)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    let Some((created_at, output, errors)) = row else {
        return Ok(None);
    };
    let read = |text: Option<String>| match text {
        Some(text) => serde_json::from_str(&text).map_err(|e| e.to_string()),
        None => Ok(Json::Null),
    };
    Ok(Some(json!({
        "id": id.to_string(),
        "created_at": created_at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        "output": read(output)?,
        "errors": read(errors)?,
    })))
}

/// A call this worker is to make, and nobody else.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct Claimed {
    pub(crate) id: Uuid,
    pub(crate) action_name: String,
    pub(crate) input: String,
    pub(crate) headers: Option<String>,
    pub(crate) session: Json,
}

/// How many calls of an action to take, and for how long.
pub(crate) struct Room<'a> {
    pub(crate) action: &'a str,
    pub(crate) calls: usize,
    pub(crate) lease: Duration,
}

/// Take calls that are waiting, the oldest of each action first.
pub(crate) async fn claim(pool: &PgPool, room: &[Room<'_>]) -> Result<Vec<Claimed>, sqlx::Error> {
    let names: Vec<&str> = room.iter().map(|room| room.action).collect();
    let calls: Vec<i64> = room.iter().map(|room| room.calls as i64).collect();
    let leases: Vec<f64> = room.iter().map(|room| room.lease.as_secs_f64()).collect();
    sqlx::query_as(
        "WITH due AS MATERIALIZED (
             SELECT waiting.id, room.lease
             FROM unnest($1::text[], $2::bigint[], $3::float8[]) AS room(action, calls, lease)
             CROSS JOIN LATERAL (
                 SELECT id
                 FROM postrust.action_log
                 WHERE action_name = room.action AND status = 'created'
                 ORDER BY created_at
                 LIMIT room.calls
                 FOR UPDATE SKIP LOCKED
             ) AS waiting
         )
         UPDATE postrust.action_log AS l
         SET status = 'processing', locked_until = now() + make_interval(secs => due.lease)
         FROM due
         WHERE l.id = due.id
         RETURNING l.id, l.action_name, l.input_payload::text AS input,
                   l.request_headers::text AS headers, l.session_variables AS session",
    )
    .bind(names)
    .bind(calls)
    .bind(leases)
    .fetch_all(pool)
    .await
}

/// Record what became of a call: the handler's answer, or the error. Whether
/// it was still waiting to be told.
pub(crate) async fn settle(
    pool: &PgPool,
    id: Uuid,
    outcome: &Result<Json, Json>,
) -> Result<bool, sqlx::Error> {
    let (status, response, errors) = match outcome {
        Ok(response) => ("completed", Some(response.to_string()), None),
        Err(errors) => ("error", None, Some(errors.to_string())),
    };
    let settled = sqlx::query(
        "UPDATE postrust.action_log
         SET status = $2, response_payload = $3::json, errors = $4::json,
             request_headers = NULL, locked_until = NULL, settled_at = now()
         WHERE id = $1 AND status = 'processing'",
    )
    .bind(id)
    .bind(status)
    .bind(response)
    .bind(errors)
    .execute(pool)
    .await?;
    Ok(settled.rows_affected() > 0)
}

/// Give the calls whose worker is gone the error `errors`, of whichever action
/// they are: that nobody will settle one does not depend on who looks.
pub(crate) async fn abandon(
    pool: &PgPool,
    errors: &Json,
) -> Result<Vec<(Uuid, String)>, sqlx::Error> {
    sqlx::query_as(
        "UPDATE postrust.action_log
         SET status = 'error', errors = $1::json, request_headers = NULL,
             locked_until = NULL, settled_at = now()
         WHERE status = 'processing' AND locked_until < now()
         RETURNING id, action_name",
    )
    .bind(errors.to_string())
    .fetch_all(pool)
    .await
}

/// How many calls each of `actions` has that wait to be made, up to `at_most`.
///
/// Read from the partial index that claiming uses, which has waiting calls
/// only; the order is the index's, and is what has the planner use it.
#[cfg(feature = "otel")]
pub(crate) async fn waiting(
    pool: &PgPool,
    actions: &[String],
    at_most: i64,
) -> Result<Vec<(String, i64)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT name, (
             SELECT count(*) FROM (
                 SELECT FROM postrust.action_log
                 WHERE action_name = name AND status = 'created'
                 ORDER BY created_at
                 LIMIT $2
             ) AS waiting
         )
         FROM unnest($1::text[]) AS name",
    )
    .bind(actions)
    .bind(at_most)
    .fetch_all(pool)
    .await
}

/// Delete up to `limit` calls of `actions` settled longer than `keep` ago.
pub(crate) async fn clean(
    pool: &PgPool,
    actions: &[&str],
    keep: Duration,
    limit: i64,
) -> Result<u64, sqlx::Error> {
    let deleted = sqlx::query(
        "WITH old AS MATERIALIZED (
             SELECT id
             FROM postrust.action_log
             WHERE action_name = ANY($1) AND settled_at < now() - make_interval(secs => $2)
             LIMIT $3
             FOR UPDATE SKIP LOCKED
         )
         DELETE FROM postrust.action_log AS l USING old WHERE l.id = old.id",
    )
    .bind(actions)
    .bind(keep.as_secs_f64())
    .bind(limit)
    .execute(pool)
    .await?;
    Ok(deleted.rows_affected())
}
