//! What is checked in the database before anything is served.

use crate::{PRIVATE_SCHEMA, SCHEMA};
use postrust_server::AppState;
use sqlx::PgPool;
use tracing::warn;

/// A table, the columns used here, and what the server's role needs on it.
struct Needed {
    schema: &'static str,
    table: &'static str,
    columns: &'static [&'static str],
    rights: &'static [&'static str],
}

const TABLES: [Needed; 3] = [
    Needed {
        schema: SCHEMA,
        table: "buckets",
        columns: &[
            "id",
            "min_upload_file_size",
            "max_upload_file_size",
            "presigned_urls_enabled",
            "download_expiration",
            "cache_control",
        ],
        rights: &["SELECT"],
    },
    Needed {
        schema: SCHEMA,
        table: "files",
        columns: &[
            "id",
            "created_at",
            "updated_at",
            "bucket_id",
            "name",
            "size",
            "mime_type",
            "etag",
            "is_uploaded",
        ],
        rights: &["SELECT", "DELETE"],
    },
    Needed {
        schema: PRIVATE_SCHEMA,
        table: "storage_objects",
        columns: &[
            "object_key",
            "kind",
            "file_id",
            "token_hash",
            "size",
            "mime_type",
            "delete_after",
            "condemned_until",
        ],
        rights: &["SELECT", "INSERT", "UPDATE", "DELETE"],
    },
];

pub(crate) async fn check(state: &AppState) -> anyhow::Result<()> {
    let served = |schema: &str| state.schemas().iter().any(|s| s == schema);
    if !served(SCHEMA) {
        anyhow::bail!(
            "the API does not serve the schema {SCHEMA:?}, and who may have a file is decided by \
             the permissions on its table storage.files. Add it to PGRST_DB_SCHEMAS"
        );
    }
    if served(PRIVATE_SCHEMA) {
        anyhow::bail!(
            "the API serves the schema {PRIVATE_SCHEMA:?}, which says where each file is. Take it \
             out of PGRST_DB_SCHEMAS"
        );
    }
    for needed in &TABLES {
        let found = found(&state.pool, needed).await?;
        if let Some(problem) = found.problem(needed) {
            anyhow::bail!(problem);
        }
    }
    let may_finish: bool = sqlx::query_scalar(
        "SELECT bool_and(has_column_privilege('storage.files', name, 'UPDATE'))
         FROM unnest(ARRAY['size', 'etag', 'is_uploaded', 'updated_at']) AS name",
    )
    .fetch_one(&state.pool)
    .await?;
    if !may_finish {
        anyhow::bail!(
            "the server's role may not complete an upload: it needs UPDATE on columns of \
             storage.files. Apply the SQL from postrust_storage::sql::grant_sql"
        );
    }
    warn_of_rights(&state.pool).await?;
    Ok(())
}

/// What is allowed, and is probably not meant.
async fn warn_of_rights(pool: &PgPool) -> sqlx::Result<()> {
    let open_to: Vec<String> = sqlx::query_scalar(
        "SELECT r.rolname::text
         FROM pg_catalog.pg_roles r
         WHERE NOT r.rolsuper
           AND r.rolname <> current_user
           AND r.rolname !~ '^pg_'
           AND pg_has_role(r.oid, 'MEMBER')
           AND has_schema_privilege(r.oid, 'postrust', 'USAGE')
           AND (has_any_column_privilege(r.oid, 'postrust.storage_objects',
                                         'SELECT, INSERT, UPDATE')
                OR has_table_privilege(r.oid, 'postrust.storage_objects', 'DELETE, TRUNCATE'))
         ORDER BY 1",
    )
    .fetch_all(pool)
    .await?;
    if !open_to.is_empty() {
        warn!(
            "Storage: postrust.storage_objects is open to roles a caller may be given: {}. Who can \
             write to it can make any file theirs. Revoke their rights on it",
            open_to.join(", ")
        );
    }
    let secured: bool = sqlx::query_scalar(
        "SELECT relrowsecurity FROM pg_catalog.pg_class WHERE oid = 'storage.files'::regclass",
    )
    .fetch_one(pool)
    .await?;
    if !secured {
        warn!(
            "Storage: storage.files has no row-level security. The row filters of a permission \
             document apply to GraphQL and to the storage routes and not to REST, where a role \
             with rights on the table has them on every row. See the README of postrust-storage"
        );
    }
    Ok(())
}

/// A table as the server's role finds it.
#[derive(Debug, Clone, sqlx::FromRow)]
struct Found {
    role: String,
    there: bool,
    missing: Vec<String>,
    usage: bool,
    lacking: Vec<String>,
}

/// Read from the catalog, which every role may do: a trial query fails alike
/// for a table that is missing and a schema that is closed.
async fn found(pool: &PgPool, needed: &Needed) -> sqlx::Result<Found> {
    sqlx::query_as(
        "SELECT current_user::text AS role,
                c.oid IS NOT NULL AS there,
                ARRAY(
                    SELECT name FROM unnest($3::text[]) AS name
                    WHERE NOT EXISTS (
                        SELECT FROM pg_catalog.pg_attribute a
                        WHERE a.attrelid = c.oid AND a.attname = name AND NOT a.attisdropped
                    )
                ) AS missing,
                coalesce(has_schema_privilege(n.oid, 'USAGE'), false) AS usage,
                ARRAY(
                    SELECT wanted FROM unnest($4::text[]) AS wanted
                    WHERE NOT coalesce(has_table_privilege(c.oid, wanted), false)
                ) AS lacking
         FROM (SELECT) AS always
         LEFT JOIN pg_catalog.pg_namespace n ON n.nspname = $1
         LEFT JOIN pg_catalog.pg_class c ON c.relnamespace = n.oid AND c.relname = $2",
    )
    .bind(needed.schema)
    .bind(needed.table)
    .bind(needed.columns)
    .bind(needed.rights)
    .fetch_one(pool)
    .await
}

impl Found {
    /// What is wrong and what to do about it, or `None` if nothing is.
    fn problem(&self, needed: &Needed) -> Option<String> {
        let name = format!("{}.{}", needed.schema, needed.table);
        let role = &self.role;
        if !self.there {
            return Some(format!(
                "{name} is not in this database. Apply the SQL from \
                 postrust_storage::sql::install_sql(), then \
                 postrust_storage::sql::grant_sql({role:?})"
            ));
        }
        if !self.missing.is_empty() {
            return Some(format!(
                "{name} is not the table this version of postrust-storage uses (missing: {}). \
                 Compare it with postrust_storage::sql::install_sql()",
                self.missing.join(", ")
            ));
        }
        (!self.usage || !self.lacking.is_empty()).then(|| {
            format!(
                "role {role:?} needs USAGE on schema {} and {} on {name}. Apply the SQL from \
                 postrust_storage::sql::grant_sql({role:?})",
                needed.schema,
                needed.rights.join(", ")
            )
        })
    }
}
