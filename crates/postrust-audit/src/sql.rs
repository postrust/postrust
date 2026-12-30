//! The DDL an operator applies.
//!
//! Generated, never run from here. A migration applies [`install_sql`], then
//! [`grant_sql`] for the role the server connects as, and
//! [`grant_retention_sql`] if it is to delete old rows. Each returns several
//! statements, so run them as a script (`psql`, `sqlx::raw_sql`) and not as
//! one prepared statement.
//!
//! Apply it as a role that is *not* the server's. Whoever creates the table
//! owns it, and an owner may change and delete what is in it.

use postrust_sql::escape_ident;

const INSTALL: &str = r#"-- The table of postrust-audit.

CREATE SCHEMA IF NOT EXISTS postrust;

-- One row per operation. The texts have no CHECK on them, because a row a newer
-- server writes would be refused by it, and lost.
CREATE TABLE IF NOT EXISTS postrust.audit_log (
    -- Made by the server, so that a row sent twice is stored once.
    id uuid PRIMARY KEY,
    -- When the operation began, by the server's clock.
    at timestamptz NOT NULL,
    -- 'rest', 'graphql' or 'graphql-ws'.
    transport text NOT NULL,
    -- 'write', 'read', 'subscription' or 'unknown'.
    kind text NOT NULL,
    method text NOT NULL,
    -- Without the query string.
    path text NOT NULL,
    -- Of GraphQL: the operation's name, if it has one, and the fields at its
    -- root. Null for REST.
    operation_name text,
    root_fields text[],
    -- Who it ran as. All null where the caller was not authenticated.
    database_role text,
    hasura_role text,
    -- x-hasura-user-id, and the token's sub.
    user_id text,
    subject text,
    admin_secret boolean NOT NULL,
    -- 'succeeded', 'failed' or 'unanswered'.
    outcome text NOT NULL,
    -- The HTTP status. Null over a WebSocket, and where there was no answer.
    status integer,
    duration_ms double precision NOT NULL,
    client_addr inet,
    request_id text,
    trace_id text
);

-- What reading the log and deleting from its end go by. Looked up first,
-- because CREATE INDEX IF NOT EXISTS locks the table before it finds that
-- there is nothing to do.
DO $postrust$ BEGIN
    IF to_regclass('postrust.audit_log_at_idx') IS NULL THEN
        CREATE INDEX audit_log_at_idx ON postrust.audit_log (at);
    END IF;
END $postrust$;

-- Nobody has it unless given it, but ALTER DEFAULT PRIVILEGES may have.
REVOKE ALL ON postrust.audit_log FROM PUBLIC;
"#;

/// A role name that cannot be one.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0:?} cannot be the name of a role: it is empty, or has a NUL in it")]
#[non_exhaustive]
pub struct InvalidRole(pub String);

/// The table `postrust.audit_log` and its index. Idempotent.
pub fn install_sql() -> String {
    INSTALL.to_string()
}

/// What `role`, the one the server connects as, needs to log: to add rows, and
/// not to read, change or delete any.
pub fn grant_sql(role: &str) -> Result<String, InvalidRole> {
    let role = quoted(role)?;
    Ok(format!(
        "GRANT USAGE ON SCHEMA postrust TO {role};\n\
         GRANT INSERT ON postrust.audit_log TO {role};\n"
    ))
}

/// What `role` needs beside [`grant_sql`] when old rows are to be deleted
/// ([`AuditLog::keep_for`](crate::AuditLog::keep_for)): `DELETE`, and to read
/// the two columns that say which row is old.
///
/// Apart, because whoever may delete can empty the log. Where that matters,
/// leave it out and delete old rows as another role, from a scheduled job.
pub fn grant_retention_sql(role: &str) -> Result<String, InvalidRole> {
    let role = quoted(role)?;
    Ok(format!(
        "GRANT DELETE, SELECT (id, at) ON postrust.audit_log TO {role};\n"
    ))
}

fn quoted(role: &str) -> Result<String, InvalidRole> {
    match role.is_empty() || role.contains('\0') {
        true => Err(InvalidRole(role.to_string())),
        false => Ok(escape_ident(role)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_role_is_quoted() {
        let sql = grant_sql(r#"odd"role"#).unwrap();
        assert!(sql.contains(r#"TO "odd""role";"#), "{sql}");
        assert!(grant_sql("").is_err());
        assert!(grant_retention_sql("a\0b").is_err());
    }

    #[test]
    fn logging_alone_gives_no_right_to_read_or_change() {
        let sql = grant_sql("server").unwrap();
        for right in ["SELECT", "UPDATE", "DELETE", "ALL"] {
            assert!(!sql.contains(right), "{sql}");
        }
    }
}
