//! The DDL an operator applies.
//!
//! Generated, never run from here. A migration applies [`install_sql`], then
//! [`grant_sql`] for the role the server connects as, and [`grant_caller_sql`]
//! for each database role callers run as. Each returns several statements, so
//! run them as a script (`psql`, `sqlx::raw_sql`) and not as one prepared
//! statement.

use postrust_sql::escape_ident;

const INSTALL: &str = r#"-- The tables of postrust-storage.

CREATE SCHEMA IF NOT EXISTS storage;
CREATE SCHEMA IF NOT EXISTS postrust;

-- What files are kept in, and the rules for them. Not a bucket of the object
-- store: all of them are in the one the server is configured with.
CREATE TABLE IF NOT EXISTS storage.buckets (
    -- The first part of an object's key, so nothing that means something there.
    id text PRIMARY KEY CHECK (id ~ '^[A-Za-z0-9][A-Za-z0-9_-]{0,62}$'),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    -- In bytes, and inclusive.
    min_upload_file_size bigint NOT NULL DEFAULT 1 CHECK (min_upload_file_size >= 0),
    max_upload_file_size bigint NOT NULL DEFAULT 50000000,
    -- Off, nothing can be uploaded to the bucket or downloaded from it.
    presigned_urls_enabled boolean NOT NULL DEFAULT true,
    -- How long a download URL is good for, in seconds. At most seven days.
    download_expiration integer NOT NULL DEFAULT 30
        CHECK (download_expiration BETWEEN 1 AND 604800),
    -- The Cache-Control of a download.
    cache_control text DEFAULT 'max-age=3600'
);

INSERT INTO storage.buckets (id) VALUES ('default') ON CONFLICT DO NOTHING;

-- One row per file. The permissions on this table are the permissions on files.
CREATE TABLE IF NOT EXISTS storage.files (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    bucket_id text NOT NULL DEFAULT 'default'
        REFERENCES storage.buckets (id) ON UPDATE CASCADE ON DELETE CASCADE,
    -- What the client called it. Never part of an object's key.
    name text NOT NULL,
    size bigint NOT NULL,
    mime_type text NOT NULL,
    -- Both are the server's to write, when an upload is complete.
    etag text,
    is_uploaded boolean NOT NULL DEFAULT false,
    -- For a column preset to fill in from the session.
    uploaded_by_user_id uuid
);

-- Which object of the store is which file. The server's alone: whoever could
-- write here could make any object theirs.
CREATE TABLE IF NOT EXISTS postrust.storage_objects (
    object_key text PRIMARY KEY,
    -- 'upload': what a client may PUT to. 'stored': what is served.
    kind text NOT NULL CHECK (kind IN ('upload', 'stored')),
    -- Emptied when the file's row goes, however it goes. That is how an object
    -- nobody has a row for is found.
    file_id uuid REFERENCES storage.files (id) ON UPDATE CASCADE ON DELETE SET NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    -- Of an upload: what completes it, as a SHA-256, and what was promised.
    token_hash bytea,
    size bigint,
    mime_type text,
    -- When the object is to be deleted. Null for a file's own, which is kept
    -- for as long as the file is.
    delete_after timestamptz,
    -- Being deleted, by a server that has until then to do it.
    condemned_until timestamptz
);

DO $postrust$ BEGIN
    -- One upload and one object to a file.
    IF to_regclass('postrust.storage_objects_file_idx') IS NULL THEN
        CREATE UNIQUE INDEX storage_objects_file_idx
            ON postrust.storage_objects (file_id, kind) WHERE file_id IS NOT NULL;
    END IF;
    -- What there is to delete.
    IF to_regclass('postrust.storage_objects_due_idx') IS NULL THEN
        CREATE INDEX storage_objects_due_idx
            ON postrust.storage_objects (delete_after)
            WHERE delete_after IS NOT NULL OR file_id IS NULL;
    END IF;
    IF to_regclass('storage.files_unfinished_idx') IS NULL THEN
        CREATE INDEX files_unfinished_idx
            ON storage.files (created_at) WHERE NOT is_uploaded;
    END IF;
END $postrust$;

-- Nobody has them unless given them, but ALTER DEFAULT PRIVILEGES may have.
REVOKE ALL ON postrust.storage_objects, storage.files, storage.buckets FROM PUBLIC;
"#;

/// A role name that cannot be one.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0:?} cannot be the name of a role: it is empty, or has a NUL in it")]
#[non_exhaustive]
pub struct InvalidRole(pub String);

/// The tables `storage.buckets`, `storage.files` and
/// `postrust.storage_objects`, and a bucket called `default`. Idempotent.
pub fn install_sql() -> String {
    INSTALL.to_string()
}

/// What `role`, the one the server connects as, needs of its own: to read the
/// buckets, to finish and tidy away files, and all of `storage_objects`.
pub fn grant_sql(role: &str) -> Result<String, InvalidRole> {
    let role = quoted(role)?;
    Ok(format!(
        "GRANT USAGE ON SCHEMA storage, postrust TO {role};\n\
         GRANT SELECT ON storage.buckets TO {role};\n\
         GRANT SELECT, DELETE, UPDATE (size, etag, is_uploaded, updated_at)\n    \
             ON storage.files TO {role};\n\
         GRANT SELECT, INSERT, UPDATE, DELETE ON postrust.storage_objects TO {role};\n"
    ))
}

/// What `role`, a database role callers run as, needs to be able to have
/// files at all.
///
/// **These are rights on every row.** Under a permission document GraphQL and
/// the routes here narrow them to the caller's own; REST does not. See the
/// README on row-level security.
///
/// On the whole table and not on the columns a client is meant to give: the
/// server offers an insert only where the whole table may be inserted into.
/// Which columns a role may give is the permission document's to say, and a
/// row that claims to be uploaded leads to no object whatever it says.
///
/// For a role that is only to add files, give `INSERT` alone, by hand.
pub fn grant_caller_sql(role: &str) -> Result<String, InvalidRole> {
    let role = quoted(role)?;
    Ok(format!(
        "GRANT USAGE ON SCHEMA storage TO {role};\n\
         GRANT SELECT, INSERT, DELETE ON storage.files TO {role};\n"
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
        for sql in [grant_sql, grant_caller_sql] {
            assert!(sql(r#"odd"role"#).unwrap().contains(r#"TO "odd""role";"#));
            assert!(sql("").is_err());
            assert!(sql("a\0b").is_err());
        }
    }

    #[test]
    fn callers_get_nothing_of_the_servers() {
        let sql = grant_caller_sql("user").unwrap();
        for not in ["postrust.", "UPDATE", "ALL"] {
            assert!(!sql.contains(not), "{not}: {sql}");
        }
    }
}
