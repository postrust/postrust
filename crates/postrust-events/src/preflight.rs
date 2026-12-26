//! What is checked in the database before the worker is started.
//!
//! The worker's own answer to a missing table is an error in the log every few
//! seconds, from a server that otherwise looks healthy. Found here instead, it
//! stops the start and says what to run.

use crate::config::EventTrigger;
use crate::retention::Retention;
use crate::sql;
use sqlx::PgPool;
use tracing::warn;

/// Check that `triggers` can be delivered from the database behind `pool`.
///
/// A missing outbox, or one the server's role may not use, is an error: the
/// worker cannot deliver a single event without it.
///
/// A missing capture trigger is a warning, for three reasons:
///
/// - In a rolling deploy the binary may land before the migration. Nothing
///   has to be restarted when the migration follows, since the worker only
///   reads the outbox: the trigger starts to capture and its events are
///   delivered. Refusing to start would make one table's trigger take the
///   whole API down until then.
/// - Dropping the capture triggers while keeping the configuration is how an
///   event trigger is retired without losing what it already captured. See
///   [`sql::drop_trigger_sql`].
/// - The other triggers work, and their events are waiting.
///
/// It is still worth a warning, because a change made before the trigger
/// exists is not captured and nothing will find it later.
///
/// With a limit in `retention`, not being allowed to delete is an error too:
/// the log would grow for as long as nobody looked, on a server that was told
/// to keep it short.
///
/// With `manual`, whether administrators may invoke triggers by hand, so is not
/// being allowed to insert, for a trigger that has it enabled.
///
/// `scheduled` is whether there are cron triggers or one-off events. An outbox
/// from before their tables is an error only then.
pub(crate) async fn check(
    pool: &PgPool,
    triggers: &[EventTrigger],
    retention: &Retention,
    scheduled: bool,
    manual: bool,
) -> anyhow::Result<()> {
    // Its own question: a server with one kind of trigger needs nothing the
    // other would.
    if scheduled {
        if let Some(problem) = scheduled_tables(pool).await?.problem() {
            anyhow::bail!(problem);
        }
    }
    // As the worker, which has nothing to do then and reads no table.
    if triggers.is_empty() {
        return Ok(());
    }
    let invoked = manual && triggers.iter().any(|trigger| trigger.enable_manual);
    if let Some(problem) = outbox(pool).await?.problem(retention, invoked) {
        anyhow::bail!(problem);
    }
    for trigger in triggers {
        if trigger.operations.is_empty() && !manual {
            warn!(
                trigger = %trigger.name,
                "Event trigger {} has no operations and is only fired by hand, which this server \
                 does not offer: it will never fire. See EventTriggers::manual_invocation",
                trigger.name
            );
        }
        let missing = missing_captures(pool, trigger).await?;
        if !missing.is_empty() {
            warn!(
                trigger = %trigger.name,
                "Event trigger {} captures nothing for some of its operations: {} missing or \
                 disabled on {}.{}. Apply the SQL from \
                 postrust_events::sql::create_trigger_sql; no restart is needed after it",
                trigger.name,
                missing.join(", "),
                trigger.schema,
                trigger.table
            );
        }
    }
    Ok(())
}

/// The state of the outbox as the server's role finds it.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
struct Outbox {
    role: String,
    event_log: bool,
    invocation_log: bool,
    usage: bool,
    select_events: bool,
    update_events: bool,
    insert_invocations: bool,
    settled_at: bool,
    manual_op: bool,
    select_invocations: bool,
    delete_events: bool,
    insert_events: bool,
}

/// Read from the catalog, which every role may do. `to_regclass` and a trial
/// query both fail alike for a table that is missing and a schema that is
/// closed, and the operator has to do something different about each.
async fn outbox(pool: &PgPool) -> Result<Outbox, sqlx::Error> {
    sqlx::query_as(
        "SELECT current_user::text AS role,
                e.oid IS NOT NULL AS event_log,
                i.oid IS NOT NULL AS invocation_log,
                coalesce(has_schema_privilege(n.oid, 'USAGE'), false) AS usage,
                coalesce(has_table_privilege(e.oid, 'SELECT'), false) AS select_events,
                coalesce(has_table_privilege(e.oid, 'UPDATE'), false) AS update_events,
                coalesce(has_table_privilege(i.oid, 'INSERT'), false) AS insert_invocations,
                EXISTS (
                    SELECT FROM pg_catalog.pg_attribute a
                    WHERE a.attrelid = e.oid AND a.attname = 'settled_at'
                      AND NOT a.attisdropped
                ) AS settled_at,
                NOT EXISTS (
                    SELECT FROM pg_catalog.pg_constraint o
                    WHERE o.conrelid = e.oid AND o.conname = 'event_log_op_check'
                      AND pg_get_constraintdef(o.oid) NOT LIKE '%MANUAL%'
                ) AS manual_op,
                coalesce(has_table_privilege(i.oid, 'SELECT'), false) AS select_invocations,
                coalesce(has_table_privilege(e.oid, 'DELETE'), false) AS delete_events,
                coalesce(has_table_privilege(e.oid, 'INSERT'), false) AS insert_events
         FROM (SELECT) AS always
         LEFT JOIN pg_catalog.pg_namespace n ON n.nspname = $1
         LEFT JOIN pg_catalog.pg_class e
             ON e.relnamespace = n.oid AND e.relname = 'event_log'
         LEFT JOIN pg_catalog.pg_class i
             ON i.relnamespace = n.oid AND i.relname = 'event_invocation_log'",
    )
    .bind(crate::SCHEMA)
    .fetch_one(pool)
    .await
}

impl Outbox {
    /// What is wrong and what to do about it, or `None` if nothing is.
    ///
    /// `manual` is whether events are to be made by hand. What only that needs
    /// is asked for only then, so that an outbox from before it still serves a
    /// server that does without.
    fn problem(&self, retention: &Retention, manual: bool) -> Option<String> {
        let list = |found: &[(bool, &'static str)]| {
            let lacking: Vec<&str> = found
                .iter()
                .filter(|(present, _)| !present)
                .map(|(_, what)| *what)
                .collect();
            (!lacking.is_empty()).then(|| lacking.join(", "))
        };

        if let Some(tables) = list(&[
            (self.event_log, "postrust.event_log"),
            (self.invocation_log, "postrust.event_invocation_log"),
        ]) {
            return Some(format!(
                "the event outbox is not installed in this database (missing: {tables}). Apply \
                 the SQL from postrust_events::sql::install_sql(), then \
                 postrust_events::sql::grant_sql({role:?}) unless that role owns the outbox, and \
                 postrust_events::sql::create_trigger_sql() for each trigger",
                role = self.role
            ));
        }
        if !self.settled_at {
            return Some(
                "the event outbox is from an earlier version of postrust-events (missing: \
                 postrust.event_log.settled_at). Apply the SQL from \
                 postrust_events::sql::install_sql() again"
                    .to_string(),
            );
        }
        if manual && !self.manual_op {
            return Some(
                "the event outbox is from an earlier version of postrust-events (missing: \
                 MANUAL among the operations postrust.event_log takes), and triggers may be \
                 invoked by hand. Apply the SQL from postrust_events::sql::install_sql() again"
                    .to_string(),
            );
        }
        if let Some(privileges) = list(&[
            (self.usage, "USAGE on schema postrust"),
            (self.select_events, "SELECT on postrust.event_log"),
            (self.update_events, "UPDATE on postrust.event_log"),
            (
                self.insert_invocations,
                "INSERT on postrust.event_invocation_log",
            ),
            (
                self.select_invocations,
                "SELECT on postrust.event_invocation_log",
            ),
        ]) {
            return Some(format!(
                "role {role:?} may not deliver events (lacking: {privileges}). Apply the SQL \
                 from postrust_events::sql::grant_sql({role:?})",
                role = self.role
            ));
        }
        if manual && !self.insert_events {
            return Some(format!(
                "role {role:?} may not make events (lacking: INSERT on postrust.event_log), and \
                 triggers may be invoked by hand. Apply the SQL from \
                 postrust_events::sql::grant_manual_sql({role:?})",
                role = self.role
            ));
        }
        (retention.is_limited() && !self.delete_events).then(|| {
            format!(
                "role {role:?} may not delete old events (lacking: DELETE on \
                 postrust.event_log), and a retention limit is set. Apply the SQL from \
                 postrust_events::sql::grant_retention_sql({role:?})",
                role = self.role
            )
        })
    }
}

/// The tables of scheduled deliveries as the server's role finds them.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
struct ScheduledTables {
    role: String,
    missing: Vec<String>,
    lacking: Vec<String>,
}

async fn scheduled_tables(pool: &PgPool) -> Result<ScheduledTables, sqlx::Error> {
    sqlx::query_as(
        "SELECT current_user::text AS role,
                coalesce(array_agg(DISTINCT $1 || '.' || needed.name)
                    FILTER (WHERE c.oid IS NULL), '{}') AS missing,
                coalesce(array_agg(needed.privilege || ' on ' || $1 || '.' || needed.name
                                   ORDER BY needed.name, needed.privilege)
                    FILTER (WHERE has_table_privilege(c.oid, needed.privilege) IS NOT TRUE
                               OR has_schema_privilege(n.oid, 'USAGE') IS NOT TRUE),
                    '{}') AS lacking
         FROM (VALUES
                 ('scheduled_event', 'SELECT'),
                 ('scheduled_event', 'INSERT'),
                 ('scheduled_event', 'UPDATE'),
                 ('scheduled_event', 'DELETE'),
                 ('scheduled_event_invocation_log', 'SELECT'),
                 ('scheduled_event_invocation_log', 'INSERT')
              ) AS needed(name, privilege)
         LEFT JOIN pg_catalog.pg_namespace n ON n.nspname = $1
         LEFT JOIN pg_catalog.pg_class c
             ON c.relnamespace = n.oid AND c.relname = needed.name",
    )
    .bind(crate::SCHEMA)
    .fetch_one(pool)
    .await
}

impl ScheduledTables {
    fn problem(&self) -> Option<String> {
        let role = &self.role;
        if !self.missing.is_empty() {
            return Some(format!(
                "the tables for scheduled deliveries are not in this database, or the event \
                 outbox is from an earlier version of postrust-events (missing: {}). Apply the \
                 SQL from postrust_events::sql::install_sql() (again), then \
                 postrust_events::sql::grant_scheduled_sql({role:?}) unless that role owns them",
                self.missing.join(", ")
            ));
        }
        (!self.lacking.is_empty()).then(|| {
            format!(
                "role {role:?} may not run cron triggers and scheduled events (lacking: {}, or \
                 USAGE on schema postrust). Apply the SQL from \
                 postrust_events::sql::grant_scheduled_sql({role:?})",
                self.lacking.join(", ")
            )
        })
    }
}

/// The database triggers `trigger` should have and does not.
///
/// One that is disabled counts as missing, since it captures as little.
async fn missing_captures(
    pool: &PgPool,
    trigger: &EventTrigger,
) -> Result<Vec<String>, sqlx::Error> {
    // Cast to `name`, which cuts a long identifier where `CREATE` cut it.
    sqlx::query_scalar(
        "SELECT expected.name
         FROM unnest($3::text[]) AS expected(name)
         WHERE NOT EXISTS (
             SELECT FROM pg_catalog.pg_trigger t
             JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname = $1::text::name
               AND c.relname = $2::text::name
               AND t.tgname = expected.name::name
               AND t.tgenabled <> 'D'
         )
         ORDER BY expected.name",
    )
    .bind(&trigger.schema)
    .bind(&trigger.table)
    .bind(sql::capture_trigger_names(trigger))
    .fetch_all(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Operation;
    use pretty_assertions::assert_eq;
    use sqlx::AssertSqlSafe;

    fn usable() -> Outbox {
        Outbox {
            role: "server".into(),
            event_log: true,
            invocation_log: true,
            usage: true,
            select_events: true,
            update_events: true,
            insert_invocations: true,
            settled_at: true,
            manual_op: true,
            select_invocations: true,
            delete_events: false,
            insert_events: false,
        }
    }

    const KEEP: Retention = Retention {
        delivered: None,
        dead: None,
    };

    #[test]
    fn a_usable_outbox_has_no_problem() {
        assert_eq!(usable().problem(&KEEP, false), None);
    }

    #[test]
    fn what_invoking_by_hand_needs_is_required_only_with_it() {
        let older = Outbox {
            manual_op: false,
            ..usable()
        };
        assert_eq!(older.problem(&KEEP, false), None);
        let problem = older.problem(&KEEP, true).unwrap();
        assert!(problem.contains("sql::install_sql()"), "{problem}");

        let problem = usable().problem(&KEEP, true).unwrap();
        assert!(
            problem.contains(r#"sql::grant_manual_sql("server")"#),
            "{problem}"
        );
        let granted = Outbox {
            insert_events: true,
            ..usable()
        };
        assert_eq!(granted.problem(&KEEP, true), None);
    }

    #[test]
    fn deleting_is_required_only_with_a_limit() {
        let limited = Retention {
            delivered: Some(std::time::Duration::from_secs(1)),
            dead: None,
        };
        let problem = usable().problem(&limited, false).unwrap();
        assert!(
            problem.contains(r#"sql::grant_retention_sql("server")"#),
            "{problem}"
        );
        let granted = Outbox {
            delete_events: true,
            ..usable()
        };
        assert_eq!(granted.problem(&limited, false), None);
    }

    #[test]
    fn an_older_outbox_points_at_the_install_sql() {
        let older = Outbox {
            settled_at: false,
            ..usable()
        };
        let problem = older.problem(&KEEP, false).unwrap();
        assert!(problem.contains("sql::install_sql()"), "{problem}");
    }

    #[test]
    fn a_missing_table_points_at_the_install_sql() {
        let problem = Outbox {
            invocation_log: false,
            insert_invocations: false,
            ..usable()
        }
        .problem(&KEEP, false)
        .unwrap();
        assert!(
            problem.contains("(missing: postrust.event_invocation_log)"),
            "{problem}"
        );
        assert!(problem.contains("sql::install_sql()"), "{problem}");
        assert!(problem.contains(r#"sql::grant_sql("server")"#), "{problem}");
    }

    #[test]
    fn a_missing_privilege_is_named_and_points_at_the_grants() {
        let problem = Outbox {
            update_events: false,
            ..usable()
        }
        .problem(&KEEP, false)
        .unwrap();
        assert!(
            problem.contains("(lacking: UPDATE on postrust.event_log)"),
            "{problem}"
        );
        assert!(problem.contains(r#"sql::grant_sql("server")"#), "{problem}");
        assert!(!problem.contains("install_sql"), "{problem}");
    }

    #[test]
    fn what_scheduled_deliveries_lack_points_at_its_sql() {
        let tables = |missing: &[&str], lacking: &[&str]| ScheduledTables {
            role: "server".into(),
            missing: missing.iter().map(ToString::to_string).collect(),
            lacking: lacking.iter().map(ToString::to_string).collect(),
        };
        assert_eq!(tables(&[], &[]).problem(), None);
        let problem = tables(&["postrust.scheduled_event"], &["SELECT on it"])
            .problem()
            .unwrap();
        assert!(problem.contains("sql::install_sql()"), "{problem}");
        assert!(problem.contains("postrust.scheduled_event"), "{problem}");
        let problem = tables(&[], &["DELETE on postrust.scheduled_event"])
            .problem()
            .unwrap();
        assert!(
            problem.contains(r#"sql::grant_scheduled_sql("server")"#),
            "{problem}"
        );
        assert!(!problem.contains("install_sql"), "{problem}");
    }

    /// Here and not in `tests/`, because all it leads to is a warning.
    #[tokio::test]
    #[ignore = "requires DATABASE_URL"]
    async fn missing_and_disabled_captures_are_found() {
        let url = std::env::var("DATABASE_URL").unwrap();
        let pool = PgPool::connect(&url).await.unwrap();
        // The same lock as `tests/delivery.rs`, for the same reason.
        let run = |sql: String| {
            let pool = pool.clone();
            async move {
                sqlx::raw_sql(AssertSqlSafe(sql))
                    .execute(&pool)
                    .await
                    .unwrap();
            }
        };
        run(format!(
            "BEGIN; SELECT pg_advisory_xact_lock(8100081);
             {}
             DROP SCHEMA IF EXISTS \"Events pre\" CASCADE;
             CREATE SCHEMA \"Events pre\";
             CREATE TABLE \"Events pre\".\"Or\"\"ders\" (id int);
             COMMIT;",
            sql::install_sql()
        ))
        .await;

        let mut trigger = EventTrigger::new(
            "it-pre",
            r#"Or"ders"#,
            vec![Operation::Insert, Operation::Update],
            "https://example.com",
        );
        trigger.schema = "Events pre".into();
        let both = ["postrust_on_insert_it-pre", "postrust_on_update_it-pre"];
        assert_eq!(missing_captures(&pool, &trigger).await.unwrap(), both);

        run(sql::create_trigger_sql(&trigger).unwrap()).await;
        assert!(missing_captures(&pool, &trigger).await.unwrap().is_empty());

        run(
            "ALTER TABLE \"Events pre\".\"Or\"\"ders\" DISABLE TRIGGER \"postrust_on_update_it-pre\""
                .into(),
        )
        .await;
        assert_eq!(missing_captures(&pool, &trigger).await.unwrap(), both[1..]);
    }
}
