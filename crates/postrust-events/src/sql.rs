//! The DDL an operator applies.
//!
//! Generated, never run from here: see the crate documentation. A migration
//! applies, in this order and as a role that owns the tables watched:
//!
//! 1. [`install_sql`], once,
//! 2. [`grant_sql`] for the role the server connects as, unless that role
//!    owns the outbox, and [`grant_retention_sql`] if it is to delete old
//!    events; [`grant_scheduled_sql`] if it runs cron triggers or one-off
//!    events; [`grant_manual_sql`] if administrators may invoke triggers by
//!    hand,
//! 3. [`create_trigger_sql`] for each event trigger. A cron trigger needs
//!    nothing of its own.
//!
//! Each returns several statements, so run them as a script (`psql`,
//! `sqlx::raw_sql`) and not as one prepared statement, and in a transaction:
//! replacing a trigger drops it first, and a row written in between would not
//! be captured.

use crate::config::{check_identifier, ConfigError, EventTrigger, Operation};
use postrust_sql::{escape_ident, quote_literal};

/// The operations that can have a trigger, with what each is called in the
/// trigger's name and in SQL.
const OPERATIONS: [(Operation, &str, &str); 3] = [
    (Operation::Insert, "insert", "INSERT"),
    (Operation::Update, "update", "UPDATE"),
    (Operation::Delete, "delete", "DELETE"),
];

const INSTALL: &str = r#"-- The outbox of postrust-events. Requires PostgreSQL 13 or later, where
-- gen_random_uuid() is built in; Postrust itself also runs on 12.

CREATE SCHEMA IF NOT EXISTS postrust;

-- One row per captured change. A row is due when its status is 'pending' or
-- 'error', next_retry_at has passed and no worker holds it (locked_until).
CREATE TABLE IF NOT EXISTS postrust.event_log (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    trigger_name text NOT NULL,
    schema_name text NOT NULL,
    table_name text NOT NULL,
    -- MANUAL is an administrator's, and has no change to a row behind it.
    op text NOT NULL CONSTRAINT event_log_op_check
        CHECK (op IN ('INSERT', 'UPDATE', 'DELETE', 'MANUAL')),
    old jsonb,
    new jsonb,
    session_variables jsonb,
    created_at timestamptz NOT NULL DEFAULT now(),
    status text NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'error', 'delivered', 'dead')),
    tries integer NOT NULL DEFAULT 0,
    next_retry_at timestamptz NOT NULL DEFAULT now(),
    locked_until timestamptz,
    settled_at timestamptz
);

-- When the event was delivered or given up on; null while it is neither. An
-- outbox from before this column gets it here, and its settled events count
-- from now. Looked up first, because ALTER TABLE locks the table even when
-- there is nothing to add.
DO $postrust$
BEGIN
    IF NOT EXISTS (
        SELECT FROM pg_catalog.pg_attribute
        WHERE attrelid = 'postrust.event_log'::regclass AND attname = 'settled_at'
    ) THEN
        ALTER TABLE postrust.event_log ADD COLUMN settled_at timestamptz;
        UPDATE postrust.event_log SET settled_at = now()
        WHERE status IN ('delivered', 'dead');
    END IF;
END;
$postrust$;

-- An outbox from before MANUAL takes it from here on. NOT VALID, because every
-- row there is was held to the narrower check: reading them all again would only
-- keep the table locked for longer. New rows are checked all the same.
DO $postrust$
BEGIN
    IF EXISTS (
        SELECT FROM pg_catalog.pg_constraint
        WHERE conrelid = 'postrust.event_log'::regclass
          AND conname = 'event_log_op_check'
          AND pg_get_constraintdef(oid) NOT LIKE '%MANUAL%'
    ) THEN
        ALTER TABLE postrust.event_log
            DROP CONSTRAINT event_log_op_check,
            ADD CONSTRAINT event_log_op_check
                CHECK (op IN ('INSERT', 'UPDATE', 'DELETE', 'MANUAL')) NOT VALID;
    END IF;
END;
$postrust$;

-- The indexes are looked up first too. CREATE INDEX IF NOT EXISTS locks the
-- table before it finds that there is nothing to do, and this may be applied
-- while servers are delivering: with both tables locked in turn, one of them
-- and this would deadlock.

-- Only what is still to be delivered, so finding it stays cheap however many
-- delivered events are kept.
DO $postrust$ BEGIN
    IF to_regclass('postrust.event_log_due_idx') IS NULL THEN
        CREATE INDEX event_log_due_idx
        ON postrust.event_log (trigger_name, next_retry_at)
        WHERE status IN ('pending', 'error');
    END IF;
END $postrust$;

-- What cleanup reads: the events settled longest ago, of one trigger.
DO $postrust$ BEGIN
    IF to_regclass('postrust.event_log_settled_idx') IS NULL THEN
        CREATE INDEX event_log_settled_idx
        ON postrust.event_log (trigger_name, status, settled_at)
        WHERE settled_at IS NOT NULL;
    END IF;
END $postrust$;

-- What the admin routes read: the newest events, a page at a time.
DO $postrust$ BEGIN
    IF to_regclass('postrust.event_log_created_idx') IS NULL THEN
        CREATE INDEX event_log_created_idx
        ON postrust.event_log (created_at, id);
    END IF;
END $postrust$;

-- One row per attempt. status_code is null when no answer came, and response
-- then says why.
CREATE TABLE IF NOT EXISTS postrust.event_invocation_log (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    event_id uuid NOT NULL REFERENCES postrust.event_log (id) ON DELETE CASCADE,
    attempt integer NOT NULL,
    status_code integer,
    request jsonb NOT NULL,
    response text,
    created_at timestamptz NOT NULL DEFAULT now()
);

DO $postrust$ BEGIN
    IF to_regclass('postrust.event_invocation_log_event_idx') IS NULL THEN
        CREATE INDEX event_invocation_log_event_idx
        ON postrust.event_invocation_log (event_id);
    END IF;
END $postrust$;

-- Scheduled deliveries: the occurrences of cron triggers, written down ahead of
-- time, and one-off events, which have no trigger_name and bring their own
-- webhook. The rest is as in event_log.
CREATE TABLE IF NOT EXISTS postrust.scheduled_event (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    trigger_name text CHECK (trigger_name <> ''),
    -- The cron expression that put the row here.
    schedule text,
    scheduled_time timestamptz NOT NULL,
    webhook text,
    webhook_from_env text,
    headers jsonb,
    payload jsonb,
    comment text,
    num_retries bigint,
    retry_interval_seconds bigint,
    timeout_seconds bigint,
    tolerance_seconds bigint,
    created_at timestamptz NOT NULL DEFAULT now(),
    status text NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'error', 'delivered', 'dead', 'cancelled')),
    tries integer NOT NULL DEFAULT 0,
    next_retry_at timestamptz NOT NULL,
    locked_until timestamptz,
    settled_at timestamptz,
    -- What makes a slot of a cron trigger fire once, however many servers
    -- write it down.
    UNIQUE (trigger_name, scheduled_time),
    CHECK (CASE WHEN trigger_name IS NULL
        THEN num_nonnulls(webhook, webhook_from_env) = 1
            AND num_nonnulls(num_retries, retry_interval_seconds, timeout_seconds,
                             tolerance_seconds) = 4
        ELSE schedule IS NOT NULL
    END)
);

DO $postrust$ BEGIN
    IF to_regclass('postrust.scheduled_event_due_idx') IS NULL THEN
        CREATE INDEX scheduled_event_due_idx
        ON postrust.scheduled_event (coalesce(trigger_name, ''), next_retry_at)
        WHERE status IN ('pending', 'error');
    END IF;
END $postrust$;

DO $postrust$ BEGIN
    IF to_regclass('postrust.scheduled_event_settled_idx') IS NULL THEN
        CREATE INDEX scheduled_event_settled_idx
        ON postrust.scheduled_event (coalesce(trigger_name, ''), status, settled_at)
        WHERE settled_at IS NOT NULL;
    END IF;
END $postrust$;

DO $postrust$ BEGIN
    IF to_regclass('postrust.scheduled_event_time_idx') IS NULL THEN
        CREATE INDEX scheduled_event_time_idx
        ON postrust.scheduled_event (scheduled_time, id);
    END IF;
END $postrust$;

CREATE TABLE IF NOT EXISTS postrust.scheduled_event_invocation_log (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    event_id uuid NOT NULL REFERENCES postrust.scheduled_event (id) ON DELETE CASCADE,
    attempt integer NOT NULL,
    status_code integer,
    request jsonb NOT NULL,
    response text,
    created_at timestamptz NOT NULL DEFAULT now()
);

DO $postrust$ BEGIN
    IF to_regclass('postrust.scheduled_event_invocation_log_event_idx') IS NULL THEN
        CREATE INDEX scheduled_event_invocation_log_event_idx
        ON postrust.scheduled_event_invocation_log (event_id);
    END IF;
END $postrust$;

-- SECURITY DEFINER so that a role writing to a watched table needs no rights
-- on the outbox, which holds rows of every watched table.
CREATE OR REPLACE FUNCTION postrust.capture_event()
RETURNS trigger
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $postrust$
DECLARE
    -- GraphQL sets hasura.session. REST does not, and sets the claims. A
    -- setting made in an earlier transaction reads as '' and not as null.
    session_text text := coalesce(
        nullif(current_setting('hasura.session', true), ''),
        nullif(current_setting('request.jwt.claims', true), '')
    );
    session_document jsonb;
    old_row jsonb;
    new_row jsonb;
BEGIN
    IF session_text IS NOT NULL THEN
        BEGIN
            session_document := session_text::jsonb;
        EXCEPTION WHEN OTHERS THEN
            -- Set by hand to something that is not JSON. Not a reason to
            -- refuse the write that fired this.
            session_document := NULL;
        END;
    END IF;

    IF TG_OP IN ('UPDATE', 'DELETE') THEN
        old_row := to_jsonb(OLD);
    END IF;
    IF TG_OP IN ('INSERT', 'UPDATE') THEN
        new_row := to_jsonb(NEW);
    END IF;

    INSERT INTO postrust.event_log
        (trigger_name, schema_name, table_name, op, old, new, session_variables)
    VALUES
        (TG_ARGV[0], TG_TABLE_SCHEMA, TG_TABLE_NAME, TG_OP, old_row, new_row, session_document);

    -- Names the trigger, so only its deliveries are woken. Repeats within a
    -- transaction are sent once.
    PERFORM pg_notify('postrust_events', TG_ARGV[0]);
    RETURN NULL;
END;
$postrust$;

-- Or any role with a table of its own could attach this and forge events.
REVOKE ALL ON FUNCTION postrust.capture_event() FROM PUBLIC;
"#;

/// The outbox: `postrust.event_log` and `postrust.event_invocation_log`, the
/// function every capture trigger calls, and the same pair of tables for
/// scheduled deliveries, `postrust.scheduled_event` and
/// `postrust.scheduled_event_invocation_log`. Idempotent.
pub fn install_sql() -> String {
    INSTALL.to_string()
}

/// What `role`, the one the server connects as, needs to deliver events and to
/// answer the admin routes, and nothing more. In particular not `INSERT` on
/// the outbox, which [`grant_manual_sql`] gives, and not the `DELETE` that
/// retention needs: see [`grant_retention_sql`].
pub fn grant_sql(role: &str) -> Result<String, ConfigError> {
    check_identifier("role", role)?;
    let role = escape_ident(role);
    Ok(format!(
        "GRANT USAGE ON SCHEMA postrust TO {role};\n\
         GRANT SELECT, UPDATE ON postrust.event_log TO {role};\n\
         GRANT SELECT, INSERT ON postrust.event_invocation_log TO {role};\n"
    ))
}

/// What `role` needs to run cron triggers and one-off scheduled events. Beside
/// [`grant_sql`], or instead of it on a server with no event triggers.
///
/// More than for captured events, because here the server is who writes the
/// rows: it inserts the coming occurrences of a cron trigger, and deletes those
/// of a schedule that was replaced. That covers retention too.
pub fn grant_scheduled_sql(role: &str) -> Result<String, ConfigError> {
    check_identifier("role", role)?;
    let role = escape_ident(role);
    Ok(format!(
        "GRANT USAGE ON SCHEMA postrust TO {role};\n\
         GRANT SELECT, INSERT, UPDATE, DELETE ON postrust.scheduled_event TO {role};\n\
         GRANT SELECT, INSERT ON postrust.scheduled_event_invocation_log TO {role};\n"
    ))
}

/// Delete what is still to be delivered of the cron trigger called `name`. To
/// apply after taking the trigger out of every server's configuration.
///
/// Without it nothing is delivered either: a server delivers for the triggers
/// it has. But the occurrences written down in advance stay, and if a trigger of
/// that name and schedule is configured again, those that came due in the
/// meantime are delivered as if every server had been down, back to its
/// `tolerance_seconds`.
///
/// The server does not do this by itself because it cannot tell a trigger that
/// was removed from one that another server, or the next version of this one,
/// has.
pub fn drop_cron_trigger_sql(name: &str) -> Result<String, ConfigError> {
    check_identifier("cron trigger name", name)?;
    Ok(format!(
        "DELETE FROM postrust.scheduled_event\n    \
         WHERE trigger_name = {} AND status IN ('pending', 'error');\n",
        quote_literal(name)
    ))
}

/// What `role` needs beside [`grant_sql`] when a retention limit is set
/// ([`EventTriggers::keep_delivered_for`](crate::EventTriggers::keep_delivered_for)).
///
/// Apart, so that a server that deletes nothing cannot. Nothing is needed on
/// the invocation log, whose rows go with their event.
pub fn grant_retention_sql(role: &str) -> Result<String, ConfigError> {
    check_identifier("role", role)?;
    Ok(format!(
        "GRANT DELETE ON postrust.event_log TO {};\n",
        escape_ident(role)
    ))
}

/// What `role` needs beside [`grant_sql`] for administrators to invoke triggers
/// by hand
/// ([`EventTriggers::manual_invocation`](crate::EventTriggers::manual_invocation)).
///
/// Apart, because whoever may insert into the outbox can make up any event, one
/// of a change that never was included. Without this only a capture trigger can.
pub fn grant_manual_sql(role: &str) -> Result<String, ConfigError> {
    check_identifier("role", role)?;
    Ok(format!(
        "GRANT INSERT ON postrust.event_log TO {};\n",
        escape_ident(role)
    ))
}

/// The triggers that capture `trigger`'s operations on its table. Idempotent:
/// replaces those of the same name on that table, including for an operation
/// no longer listed. One moved to another table has to be dropped from the old
/// one first, with [`drop_trigger_sql`].
///
/// One database trigger per operation, because a `WHEN` clause that reads
/// `OLD` is refused on a trigger that also fires on insert.
///
/// An update fires only when it changed the row, or one of `update_columns`
/// when there are any. Values are compared as `jsonb`, the form an event
/// carries them in, because `OLD.* IS DISTINCT FROM NEW.*` fails every update
/// of a table with a column whose type has no equality (`json`, `point`). It
/// follows that:
///
/// - rewriting a `json` value with other whitespace or key order is no change,
/// - a `json` or `jsonb` column going between SQL null and JSON `null` is a
///   change when the column is listed, and not when none are: in the row as a
///   document the two read the same.
pub fn create_trigger_sql(trigger: &EventTrigger) -> Result<String, ConfigError> {
    trigger.validate_capture()?;
    let mut sql = drop_trigger_sql(trigger)?;
    for (operation, label, keyword) in OPERATIONS {
        if !trigger.operations.contains(&operation) {
            continue;
        }
        let when = match operation {
            Operation::Update => format!("    WHEN ({})\n", changed(&trigger.update_columns)),
            _ => String::new(),
        };
        sql.push_str(&format!(
            "CREATE TRIGGER {name}\n    \
             AFTER {keyword} ON {table}\n    \
             FOR EACH ROW\n\
             {when}    \
             EXECUTE FUNCTION postrust.capture_event({argument});\n",
            name = escape_ident(&database_name(trigger, label)),
            table = qualified_table(trigger),
            argument = quote_literal(&trigger.name),
        ));
    }
    Ok(sql)
}

/// Remove `trigger`'s capture triggers. Events already captured are kept, and
/// still delivered for as long as the trigger is configured.
pub fn drop_trigger_sql(trigger: &EventTrigger) -> Result<String, ConfigError> {
    trigger.validate_names()?;
    Ok(OPERATIONS
        .iter()
        .map(|(_, label, _)| {
            format!(
                "DROP TRIGGER IF EXISTS {} ON {};\n",
                escape_ident(&database_name(trigger, label)),
                qualified_table(trigger)
            )
        })
        .collect())
}

/// The condition for an update to be an event. See [`create_trigger_sql`].
fn changed(columns: &[String]) -> String {
    if columns.is_empty() {
        return "to_jsonb(OLD) IS DISTINCT FROM to_jsonb(NEW)".to_string();
    }
    let changed: Vec<String> = columns
        .iter()
        .map(|column| {
            let column = escape_ident(column);
            format!("to_jsonb(OLD.{column}) IS DISTINCT FROM to_jsonb(NEW.{column})")
        })
        .collect();
    changed.join(" OR ")
}

/// The names of the triggers [`create_trigger_sql`] makes, unquoted.
pub(crate) fn capture_trigger_names(trigger: &EventTrigger) -> Vec<String> {
    OPERATIONS
        .iter()
        .filter(|(operation, _, _)| trigger.operations.contains(operation))
        .map(|(_, label, _)| database_name(trigger, label))
        .collect()
}

/// Unquoted. The operation goes before the name and not after it, where the insert
/// trigger of `a` could be spelled like another trigger's.
fn database_name(trigger: &EventTrigger, operation: &str) -> String {
    format!("postrust_on_{operation}_{}", trigger.name)
}

fn qualified_table(trigger: &EventTrigger) -> String {
    format!(
        "{}.{}",
        escape_ident(&trigger.schema),
        escape_ident(&trigger.table)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MAX_NAME_LEN;
    use pretty_assertions::assert_eq;

    fn trigger(operations: Vec<Operation>) -> EventTrigger {
        EventTrigger::new("order-paid", "orders", operations, "https://example.com")
    }

    #[test]
    fn the_install_sql_uses_the_names_the_worker_does() {
        let sql = install_sql();
        assert!(sql.contains(&format!("CREATE SCHEMA IF NOT EXISTS {};", crate::SCHEMA)));
        assert!(sql.contains(&format!("pg_notify('{}', TG_ARGV[0])", crate::WAKE_CHANNEL)));
    }

    #[test]
    fn one_trigger_per_operation() {
        assert_eq!(
            create_trigger_sql(&trigger(vec![Operation::Delete, Operation::Insert])).unwrap(),
            r#"DROP TRIGGER IF EXISTS "postrust_on_insert_order-paid" ON "public"."orders";
DROP TRIGGER IF EXISTS "postrust_on_update_order-paid" ON "public"."orders";
DROP TRIGGER IF EXISTS "postrust_on_delete_order-paid" ON "public"."orders";
CREATE TRIGGER "postrust_on_insert_order-paid"
    AFTER INSERT ON "public"."orders"
    FOR EACH ROW
    EXECUTE FUNCTION postrust.capture_event('order-paid');
CREATE TRIGGER "postrust_on_delete_order-paid"
    AFTER DELETE ON "public"."orders"
    FOR EACH ROW
    EXECUTE FUNCTION postrust.capture_event('order-paid');
"#
        );
    }

    #[test]
    fn update_columns_become_a_when_clause_with_everything_quoted() {
        let mut trigger = trigger(vec![Operation::Update]);
        trigger.schema = "My Shop".into();
        trigger.table = r#"or"ders; DROP TABLE x"#.into();
        trigger.update_columns = vec!["paid".into(), r#"To"tal"#.into()];
        let sql = create_trigger_sql(&trigger).unwrap();
        assert!(
            sql.ends_with(
                r#"
CREATE TRIGGER "postrust_on_update_order-paid"
    AFTER UPDATE ON "My Shop"."or""ders; DROP TABLE x"
    FOR EACH ROW
    WHEN (to_jsonb(OLD."paid") IS DISTINCT FROM to_jsonb(NEW."paid") OR to_jsonb(OLD."To""tal") IS DISTINCT FROM to_jsonb(NEW."To""tal"))
    EXECUTE FUNCTION postrust.capture_event('order-paid');
"#
            ),
            "{sql}"
        );
    }

    #[test]
    fn an_update_of_any_column_still_has_to_change_the_row() {
        let sql = create_trigger_sql(&trigger(vec![Operation::Insert, Operation::Update])).unwrap();
        assert!(
            sql.ends_with(
                r#"
CREATE TRIGGER "postrust_on_update_order-paid"
    AFTER UPDATE ON "public"."orders"
    FOR EACH ROW
    WHEN (to_jsonb(OLD) IS DISTINCT FROM to_jsonb(NEW))
    EXECUTE FUNCTION postrust.capture_event('order-paid');
"#
            ),
            "{sql}"
        );
        // PostgreSQL refuses a condition on OLD for an insert.
        assert_eq!(sql.matches("WHEN").count(), 1, "{sql}");
    }

    #[test]
    fn the_names_looked_for_are_the_ones_created() {
        let trigger = trigger(vec![Operation::Delete, Operation::Update]);
        let names = capture_trigger_names(&trigger);
        assert_eq!(
            names,
            [
                "postrust_on_update_order-paid",
                "postrust_on_delete_order-paid"
            ]
        );
        let sql = create_trigger_sql(&trigger).unwrap();
        for name in names {
            assert!(sql.contains(&format!("CREATE TRIGGER {}\n", escape_ident(&name))));
        }
    }

    #[test]
    fn the_install_sql_says_which_postgresql_it_needs() {
        assert!(install_sql().starts_with("--"));
        assert!(install_sql().contains("Requires PostgreSQL 13 or later"));
    }

    /// Applied again while servers deliver, either would lock a table they use.
    #[test]
    fn applying_the_install_sql_again_locks_no_table() {
        let sql: String = install_sql()
            .lines()
            .filter(|line| !line.starts_with("--"))
            .collect();
        assert!(!sql.contains("INDEX IF NOT EXISTS"), "{sql}");
        let indexes = sql.matches("CREATE INDEX ").count();
        assert_eq!(sql.matches("IF to_regclass(").count(), indexes);
    }

    #[test]
    fn a_name_that_is_not_valid_reaches_no_sql() {
        let mut trigger = trigger(vec![Operation::Insert]);
        trigger.name = "a'); DROP TABLE x; --".into();
        let refused = ConfigError::InvalidName(trigger.name.clone());
        assert_eq!(create_trigger_sql(&trigger), Err(refused.clone()));
        assert_eq!(drop_trigger_sql(&trigger), Err(refused));
    }

    #[test]
    fn ddl_needs_no_webhook() {
        let mut trigger = trigger(vec![Operation::Insert]);
        trigger.webhook = None;
        create_trigger_sql(&trigger).unwrap();
        // And dropping needs no operations either.
        trigger.operations.clear();
        assert!(create_trigger_sql(&trigger).is_err());
        drop_trigger_sql(&trigger).unwrap();
    }

    #[test]
    fn a_trigger_fired_only_by_hand_captures_nothing() {
        let mut trigger = trigger(vec![]);
        trigger.enable_manual = true;
        assert_eq!(
            create_trigger_sql(&trigger).unwrap(),
            drop_trigger_sql(&trigger).unwrap()
        );
    }

    #[test]
    fn the_longest_name_fits_an_identifier() {
        let mut trigger = trigger(vec![Operation::Insert]);
        trigger.name = "a".repeat(MAX_NAME_LEN);
        for (_, label, _) in OPERATIONS {
            let name = database_name(&trigger, label);
            assert!(name.len() <= 63, "{name}");
        }
    }

    #[test]
    fn the_role_granted_to_is_quoted() {
        let sql = grant_sql(r#"a"b"#).unwrap();
        assert_eq!(sql.matches(r#"TO "a""b";"#).count(), 3, "{sql}");
        assert!(grant_sql("").is_err());
        assert!(!sql.contains("DELETE"), "{sql}");

        assert_eq!(
            grant_retention_sql(r#"a"b"#).unwrap(),
            "GRANT DELETE ON postrust.event_log TO \"a\"\"b\";\n"
        );
        assert!(grant_retention_sql("").is_err());

        assert_eq!(
            grant_manual_sql(r#"a"b"#).unwrap(),
            "GRANT INSERT ON postrust.event_log TO \"a\"\"b\";\n"
        );
        assert!(grant_manual_sql("").is_err());
        assert!(!sql.contains("INSERT ON postrust.event_log "), "{sql}");
    }

    #[test]
    fn what_scheduled_deliveries_need_is_granted_apart() {
        let sql = grant_scheduled_sql(r#"a"b"#).unwrap();
        assert_eq!(sql.matches(r#"TO "a""b";"#).count(), 3, "{sql}");
        assert!(!sql.contains("event_log"), "{sql}");
        assert!(grant_scheduled_sql("").is_err());
        assert!(!grant_sql("a").unwrap().contains("scheduled"));
    }

    #[test]
    fn dropping_a_cron_trigger_quotes_its_name() {
        assert_eq!(
            drop_cron_trigger_sql("Bob's; --").unwrap(),
            "DELETE FROM postrust.scheduled_event\n    \
             WHERE trigger_name = 'Bob''s; --' AND status IN ('pending', 'error');\n"
        );
        assert!(drop_cron_trigger_sql("").is_err());
    }
}
