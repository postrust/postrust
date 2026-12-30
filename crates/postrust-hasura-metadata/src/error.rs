/// Why metadata could not be read or translated.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The file or directory could not be read.
    #[error("{path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    /// What was read is not JSON (or not the YAML subset a metadata directory
    /// uses).
    #[error("{origin}: {message}")]
    Parse { origin: String, message: String },
    /// It parsed, and is not Hasura metadata: the wrong version, or a shape
    /// this crate does not know.
    #[error("not Hasura metadata this crate can read: {0}")]
    Shape(String),
    /// Something the metadata asks for that the document cannot express, where
    /// carrying on would produce a weaker permission than the one written.
    #[error("{0}")]
    Unsupported(String),
    /// Inherited roles that inherit from each other, as `a -> b -> a`. Hasura
    /// refuses these as well.
    #[error("inherited roles form a cycle: {0}")]
    InheritedRoleCycle(String),
    /// The database has no `hdb_catalog.hdb_metadata`.
    #[cfg(feature = "database")]
    #[error(
        "there is no hdb_catalog.hdb_metadata in this database; Hasura keeps its metadata in the \
         one HASURA_GRAPHQL_METADATA_DATABASE_URL names, or HASURA_GRAPHQL_DATABASE_URL ({0})"
    )]
    NoCatalog(#[source] sqlx::Error),
    /// `hdb_catalog.hdb_metadata` is there with no metadata in it.
    #[cfg(feature = "database")]
    #[error(
        "hdb_catalog.hdb_metadata has no row with id 1, so there is no metadata to read; Hasura \
         writes that row when it first starts"
    )]
    NoMetadata,
    /// The database could not be reached, or refused.
    #[cfg(feature = "database")]
    #[error("reading hdb_catalog.hdb_metadata: {0}")]
    Database(#[from] sqlx::Error),
}
