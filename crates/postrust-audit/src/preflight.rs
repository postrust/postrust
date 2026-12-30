//! What is checked in the database before anything is served.
//!
//! A log that cannot be written to would be found out from an error in the
//! server's own log, by whoever looks there, on a server that otherwise seems
//! healthy. Found here, it stops the start and says what to run.

use postrust_server::AppState;
use sqlx::PgPool;
use tracing::warn;

/// The columns of [`crate::sql::install_sql`], with their types as
/// `format_type` spells them.
const COLUMNS: [(&str, &str); 19] = [
    ("id", "uuid"),
    ("at", "timestamp with time zone"),
    ("transport", "text"),
    ("kind", "text"),
    ("method", "text"),
    ("path", "text"),
    ("operation_name", "text"),
    ("root_fields", "text[]"),
    ("database_role", "text"),
    ("hasura_role", "text"),
    ("user_id", "text"),
    ("subject", "text"),
    ("admin_secret", "boolean"),
    ("outcome", "text"),
    ("status", "integer"),
    ("duration_ms", "double precision"),
    ("client_addr", "inet"),
    ("request_id", "text"),
    ("trace_id", "text"),
];

pub(crate) async fn check(state: &AppState, retention: bool) -> anyhow::Result<()> {
    // Rights on the table are what keeps callers out; not offering it to them
    // is the other half, and the one a server can see to by itself.
    if state.schemas().iter().any(|schema| schema == crate::SCHEMA) {
        anyhow::bail!(
            "the API serves the schema {:?}, which the audit log is in. Take it out of \
             PGRST_DB_SCHEMAS",
            crate::SCHEMA
        );
    }
    let table = table(&state.pool).await?;
    if let Some(problem) = table.problem(retention) {
        anyhow::bail!(problem);
    }
    let open_to = match table.oid {
        Some(oid) => open_to(&state.pool, oid).await?,
        None => Vec::new(),
    };
    if !open_to.is_empty() {
        warn!(
            "The audit log is open to roles a caller may be given: {}. They could read or change \
             it from a function the API serves. Revoke their rights on postrust.audit_log",
            open_to.join(", ")
        );
    }
    Ok(())
}

/// The log as the server's role finds it.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
struct Table {
    role: String,
    oid: Option<sqlx::postgres::types::Oid>,
    missing: Vec<String>,
    usage: bool,
    may_insert: bool,
    may_delete: bool,
}

/// Read from the catalog, which every role may do: a trial query fails alike
/// for a table that is missing and a schema that is closed.
async fn table(pool: &PgPool) -> Result<Table, sqlx::Error> {
    let (names, types): (Vec<&str>, Vec<&str>) = COLUMNS.into_iter().unzip();
    sqlx::query_as(
        "SELECT current_user::text AS role,
                c.oid,
                ARRAY(
                    SELECT expected.name || ' ' || expected.type
                    FROM unnest($2::text[], $3::text[]) WITH ORDINALITY
                        AS expected(name, type, position)
                    WHERE NOT EXISTS (
                        SELECT FROM pg_catalog.pg_attribute a
                        WHERE a.attrelid = c.oid AND a.attname = expected.name
                          AND NOT a.attisdropped
                          AND format_type(a.atttypid, a.atttypmod) = expected.type
                    )
                    ORDER BY expected.position
                ) AS missing,
                coalesce(has_schema_privilege(n.oid, 'USAGE'), false) AS usage,
                coalesce(has_table_privilege(c.oid, 'INSERT'), false) AS may_insert,
                coalesce(has_table_privilege(c.oid, 'DELETE')
                         AND has_column_privilege(c.oid, 'id', 'SELECT')
                         AND has_column_privilege(c.oid, 'at', 'SELECT'), false) AS may_delete
         FROM (SELECT) AS always
         LEFT JOIN pg_catalog.pg_namespace n ON n.nspname = $1
         LEFT JOIN pg_catalog.pg_class c
             ON c.relnamespace = n.oid AND c.relname = 'audit_log'",
    )
    .bind(crate::SCHEMA)
    .bind(names)
    .bind(types)
    .fetch_one(pool)
    .await
}

/// The roles the server can become, other than its own and superusers, that
/// have any right on the log.
async fn open_to(
    pool: &PgPool,
    table: sqlx::postgres::types::Oid,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT r.rolname::text
         FROM pg_catalog.pg_roles r
         WHERE NOT r.rolsuper
           AND r.rolname <> current_user
           AND r.rolname !~ '^pg_'
           AND pg_has_role(r.oid, 'MEMBER')
           AND has_schema_privilege(r.oid, 'postrust', 'USAGE')
           AND (has_any_column_privilege(r.oid, $1, 'SELECT, INSERT, UPDATE')
                OR has_table_privilege(r.oid, $1, 'DELETE, TRUNCATE'))
         ORDER BY 1",
    )
    .bind(table)
    .fetch_all(pool)
    .await
}

impl Table {
    /// What is wrong and what to do about it, or `None` if nothing is.
    fn problem(&self, retention: bool) -> Option<String> {
        let role = &self.role;
        if self.oid.is_none() {
            return Some(format!(
                "the audit log is not in this database (missing: postrust.audit_log). Apply the \
                 SQL from postrust_audit::sql::install_sql(), then \
                 postrust_audit::sql::grant_sql({role:?})"
            ));
        }
        if !self.missing.is_empty() {
            return Some(format!(
                "postrust.audit_log is not the table this version of postrust-audit writes to \
                 (missing: {}). Compare it with postrust_audit::sql::install_sql()",
                self.missing.join(", ")
            ));
        }
        if !self.usage || !self.may_insert {
            return Some(format!(
                "role {role:?} may not write to the audit log: it needs USAGE on schema postrust \
                 and INSERT on postrust.audit_log. Apply the SQL from \
                 postrust_audit::sql::grant_sql({role:?})"
            ));
        }
        (retention && !self.may_delete).then(|| {
            format!(
                "role {role:?} may not delete from the audit log, and a retention limit is set. \
                 Apply the SQL from postrust_audit::sql::grant_retention_sql({role:?})"
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usable() -> Table {
        Table {
            role: "server".into(),
            oid: Some(sqlx::postgres::types::Oid(1)),
            missing: vec![],
            usage: true,
            may_insert: true,
            may_delete: false,
        }
    }

    #[test]
    fn each_problem_names_the_sql_that_solves_it() {
        assert_eq!(usable().problem(false), None);
        let cases = [
            (
                Table {
                    oid: None,
                    ..usable()
                },
                "install_sql",
            ),
            (
                Table {
                    missing: vec!["path text".into()],
                    ..usable()
                },
                "path text",
            ),
            (
                Table {
                    usage: false,
                    ..usable()
                },
                "grant_sql(\"server\")",
            ),
            (
                Table {
                    may_insert: false,
                    ..usable()
                },
                "grant_sql(\"server\")",
            ),
            (usable(), "grant_retention_sql(\"server\")"),
        ];
        for (table, expected) in cases {
            let problem = table.problem(true).unwrap();
            assert!(problem.contains(expected), "{problem}");
        }
    }

    #[test]
    fn the_columns_checked_are_those_installed() {
        let sql = crate::sql::install_sql();
        for (name, _) in COLUMNS {
            assert!(sql.contains(&format!("\n    {name} ")), "{name}");
        }
    }
}
