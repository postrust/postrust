//! The DDL an operator applies for asynchronous actions.
//!
//! Generated, never run from here, as in `postrust-events`: the role the
//! server connects as should not be able to create tables. A migration applies
//! [`install_sql`] once and again after upgrading this crate, and then
//! [`grant_sql`] for the role the server connects as, unless that role owns
//! the table. With [`Actions::keep_results_for`](crate::Actions::keep_results_for)
//! it needs [`grant_retention_sql`] too.
//!
//! Each returns several statements, so run them as a script (`psql`,
//! `sqlx::raw_sql`) and not as one prepared statement.
//!
//! A server with synchronous actions alone needs none of this.

use crate::config::ConfigError;
use postrust_sql::escape_ident;

const INSTALL: &str = r#"-- The log of asynchronous actions, of postrust-actions.

CREATE SCHEMA IF NOT EXISTS postrust;

-- One row per call. json and not jsonb where the value is only passed on: it
-- keeps every digit, and jsonb refuses a string with \u0000 in it.
CREATE TABLE IF NOT EXISTS postrust.action_log (
    id uuid PRIMARY KEY,
    action_name text NOT NULL,
    input_payload json NOT NULL,
    -- Of the client's headers, those the handler will be sent, as [name, value]
    -- pairs. Null when there are none, and once the call is settled: they are
    -- credentials, and nobody needs them any more.
    request_headers json,
    -- Compared with the session of whoever asks for the result.
    session_variables jsonb NOT NULL,
    response_payload json,
    errors json,
    created_at timestamptz NOT NULL DEFAULT now(),
    status text NOT NULL DEFAULT 'created'
        CHECK (status IN ('created', 'processing', 'completed', 'error')),
    -- While 'processing': when to conclude that whoever took it is gone.
    locked_until timestamptz,
    settled_at timestamptz
);

-- The indexes are looked up first, because CREATE INDEX IF NOT EXISTS locks
-- the table before it finds that there is nothing to do.
DO $postrust$ BEGIN
    IF to_regclass('postrust.action_log_created_idx') IS NULL THEN
        CREATE INDEX action_log_created_idx
        ON postrust.action_log (action_name, created_at)
        WHERE status = 'created';
    END IF;
    IF to_regclass('postrust.action_log_processing_idx') IS NULL THEN
        CREATE INDEX action_log_processing_idx
        ON postrust.action_log (locked_until)
        WHERE status = 'processing';
    END IF;
    IF to_regclass('postrust.action_log_settled_idx') IS NULL THEN
        CREATE INDEX action_log_settled_idx
        ON postrust.action_log (action_name, settled_at)
        WHERE settled_at IS NOT NULL;
    END IF;
END $postrust$;
"#;

/// The log of asynchronous actions, `postrust.action_log`. Idempotent. The
/// schema is the one `postrust-events` uses, and either may be installed
/// first.
pub fn install_sql() -> String {
    INSTALL.to_string()
}

/// What `role`, the one the server connects as, needs for asynchronous
/// actions.
///
/// Grant it to that role alone. The database roles callers are given need
/// nothing on the table, and one that could write to it could have a handler
/// called with a session of its own making.
pub fn grant_sql(role: &str) -> Result<String, ConfigError> {
    let role = quoted(role)?;
    Ok(format!(
        "GRANT USAGE ON SCHEMA postrust TO {role};\n\
         GRANT SELECT, INSERT, UPDATE ON postrust.action_log TO {role};\n"
    ))
}

/// What `role` needs beside [`grant_sql`] to delete old results. Apart, so
/// that a server that deletes nothing cannot.
pub fn grant_retention_sql(role: &str) -> Result<String, ConfigError> {
    let role = quoted(role)?;
    Ok(format!("GRANT DELETE ON postrust.action_log TO {role};\n"))
}

fn quoted(role: &str) -> Result<String, ConfigError> {
    match role.is_empty() || role.contains('\0') {
        true => Err(ConfigError::InvalidRole(role.to_string())),
        false => Ok(escape_ident(role)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_role_is_quoted_and_one_that_cannot_be_is_refused() {
        for sql in [grant_sql, grant_retention_sql] {
            assert!(sql("a\"b; DROP").unwrap().contains(" TO \"a\"\"b; DROP\";"));
            assert!(sql("").is_err());
            assert!(sql("a\0").is_err());
        }
    }
}
