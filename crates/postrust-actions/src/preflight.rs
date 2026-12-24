//! What is checked in the database before a server with asynchronous actions
//! starts. Found here, a missing table stops the start and says what to run;
//! found by the worker, it would be an error a second from a server that
//! otherwise looks healthy.

use sqlx::PgPool;

/// Check that the log is there and that the server's role may use it, and
/// delete from it if `deletes`.
pub(crate) async fn check(pool: &PgPool, deletes: bool) -> anyhow::Result<()> {
    // From the catalog, which every role may read. A missing table and a
    // closed schema fail alike in a trial query, and need different things.
    let (role, exists, lacking): (String, bool, Vec<String>) = sqlx::query_as(
        "SELECT current_user::text,
                c.oid IS NOT NULL,
                ARRAY(
                    SELECT needed FROM unnest($1::text[]) AS needed
                    WHERE has_table_privilege(c.oid, needed) IS NOT TRUE
                ) || CASE WHEN has_schema_privilege(n.oid, 'USAGE')
                     THEN '{}' ELSE ARRAY['USAGE on the schema'] END
         FROM (SELECT) AS always
         LEFT JOIN pg_catalog.pg_namespace n ON n.nspname = 'postrust'
         LEFT JOIN pg_catalog.pg_class c
             ON c.relnamespace = n.oid AND c.relname = 'action_log'",
    )
    .bind(match deletes {
        true => vec!["SELECT", "INSERT", "UPDATE", "DELETE"],
        false => vec!["SELECT", "INSERT", "UPDATE"],
    })
    .fetch_one(pool)
    .await?;
    if !exists {
        anyhow::bail!(
            "the log of asynchronous actions is not in this database (missing: \
             postrust.action_log). Apply the SQL from postrust_actions::sql::install_sql(), \
             then postrust_actions::sql::grant_sql({role:?}) unless that role owns it"
        );
    }
    if !lacking.is_empty() {
        anyhow::bail!(
            "role {role:?} may not run asynchronous actions (lacking on postrust.action_log: \
             {}). Apply the SQL from postrust_actions::sql::grant_sql({role:?}){}",
            lacking.join(", "),
            match deletes {
                true => format!(" and postrust_actions::sql::grant_retention_sql({role:?})"),
                false => String::new(),
            }
        );
    }
    Ok(())
}
