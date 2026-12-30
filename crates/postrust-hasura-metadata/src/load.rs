//! Reading and converting in one step, which is what a server does with
//! metadata. [`source`] and [`convert`](crate::convert()) are the two halves.

use crate::source::{self, Reading};
use crate::{convert, Converted, Error};
use std::path::PathBuf;

/// Metadata on disk, and which of its two layouts it is in.
///
/// Metadata in a database is not one of these: reading it needs a connection
/// and is asynchronous, so it is `load_from_database` (`database` feature).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Source {
    /// One file, JSON or YAML: see [`source::from_export`].
    Export(PathBuf),
    /// The Hasura CLI's layout: see [`source::from_directory`].
    Directory(PathBuf),
}

impl Source {
    /// A directory is a [`Directory`](Self::Directory), and anything else an
    /// [`Export`](Self::Export).
    ///
    /// This does not fail. A path with nothing at it is an `Export`, and
    /// [`load`] then reports the missing file by name.
    pub fn from_path(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        if path.is_dir() {
            Self::Directory(path)
        } else {
            Self::Export(path)
        }
    }
}

/// Read metadata and convert it into the document the GraphQL layer takes.
///
/// [`Converted::warnings`] holds the reader's warnings (a file in a metadata
/// directory that was ignored) and then the converter's, so a caller has one
/// list to report. It should be reported: some of what is in it means the
/// document grants something other than what Hasura did.
///
/// `default_schema` is the schema of a table named without one; Hasura's is
/// `public`.
pub fn load(source: &Source, default_schema: &str) -> Result<Converted, Error> {
    let reading = match source {
        Source::Export(path) => Reading {
            metadata: source::from_export(path)?,
            warnings: Vec::new(),
        },
        Source::Directory(path) => source::from_directory(path)?,
    };
    let converted = convert(&reading.metadata, default_schema)?;
    let mut warnings = reading.warnings;
    warnings.extend(converted.warnings);
    Ok(Converted {
        document: converted.document,
        warnings,
    })
}

/// [`load`], from the database Hasura keeps its metadata in.
///
/// `pool` is that database, which need not be the one the tables are in:
/// Hasura's `HASURA_GRAPHQL_METADATA_DATABASE_URL` names it, or, where that is
/// not set, `HASURA_GRAPHQL_DATABASE_URL`. One row is read and nothing is
/// written.
#[cfg(feature = "database")]
pub async fn load_from_database(
    pool: &sqlx::PgPool,
    default_schema: &str,
) -> Result<Converted, Error> {
    // This reader has no warnings of its own: the row is there or it is not.
    convert(&source::from_database(pool).await?, default_schema)
}
