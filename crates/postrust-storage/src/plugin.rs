//! The plugin a binary adds.

use crate::caller::{self, GraphqlNames, Inside};
use crate::preflight;
use crate::routes::{self, Settings};
use crate::s3::{MAX_EXPIRY, S3};
use crate::sweep::{self, Swept};
use axum::Router;
use postrust_server::plugin::{BackgroundTask, Init, Plugin, PluginContext};
use postrust_server::AppState;
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;

const PREFIX: &str = "/v1/storage";
const UPLOAD_EXPIRES: Duration = Duration::from_secs(15 * 60);
const ABANDONED_AFTER: Duration = Duration::from_secs(24 * 60 * 60);
const SWEEP_EVERY: Duration = Duration::from_secs(10 * 60);

/// File storage, as a [`Plugin`].
///
/// ```no_run
/// # async fn run() -> anyhow::Result<()> {
/// use postrust_server::{Builder, Host};
/// use postrust_storage::{Storage, S3};
///
/// let config = postrust_core::AppConfig::try_from_env()?;
/// let app = Builder::new(config, Host::SERVER)
///     .plugin(Storage::new(S3::from_env()?))
///     .build()
///     .await?;
/// # let _ = app;
/// # Ok(())
/// # }
/// ```
///
/// Building the application fails when the tables of
/// [`install_sql`](crate::sql::install_sql) are missing or may not be used by
/// the server's role, when the API does not serve the schema `storage`, and
/// when it does serve `postrust`.
///
/// The routes work on a host without background work (AWS Lambda), but
/// nothing is tidied up there: call [`Storage::sweep`] from something
/// scheduled.
///
/// Cheap to clone. The crate's documentation says how access is decided.
#[derive(Debug, Clone)]
pub struct Storage {
    s3: S3,
    prefix: String,
    names: GraphqlNames,
    upload_expires: Duration,
    abandoned_after: Duration,
    sweep_every: Duration,
}

impl Storage {
    /// Files in this bucket, served under `/v1/storage`.
    pub fn new(s3: S3) -> Self {
        Storage {
            s3,
            prefix: PREFIX.into(),
            names: GraphqlNames::default(),
            upload_expires: UPLOAD_EXPIRES,
            abandoned_after: ABANDONED_AFTER,
            sweep_every: SWEEP_EVERY,
        }
    }

    /// Where the routes are served. The rules for a prefix are those of
    /// [`Builder::nest`](postrust_server::Builder::nest).
    pub fn prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = format!("/{}", prefix.into().trim().trim_matches('/'));
        self
    }

    /// What `storage.files` is called in the GraphQL schema, where that is not
    /// `storage_files`.
    pub fn graphql_names(mut self, names: GraphqlNames) -> Self {
        self.names = names;
        self
    }

    /// How long a client has to begin its PUT: fifteen minutes unless given,
    /// and at most seven days. It then has another hour to finish and to
    /// complete the upload.
    pub fn upload_expires(mut self, expires: Duration) -> Self {
        self.upload_expires = expires;
        self
    }

    /// How old a file that was never completed is when its row is deleted: a
    /// day unless given. No shorter than an upload can take.
    pub fn abandoned_after(mut self, age: Duration) -> Self {
        self.abandoned_after = age;
        self
    }

    /// How often to look for what there is to tidy up: every ten minutes
    /// unless given.
    pub fn sweep_every(mut self, every: Duration) -> Self {
        self.sweep_every = every;
        self
    }

    /// The GraphQL documents the routes send, in the order upload, download,
    /// delete. A server that enforces an allowlist has to list them for the
    /// roles that may have files.
    pub fn operations(&self) -> [String; 3] {
        let ops = self.names.operations();
        [ops.insert, ops.select, ops.delete]
    }

    /// Tidy up once, now: delete the rows of uploads nobody finished, and the
    /// objects no row is left for. A server does this by itself; this is for
    /// a host that does no background work.
    ///
    /// `pool` connects as a role with [`grant_sql`](crate::sql::grant_sql).
    pub async fn sweep(&self, pool: &PgPool) -> Result<Swept, sqlx::Error> {
        sweep::pass(pool, &self.s3, self.abandoned_after).await
    }

    fn check(&self) -> Result<(), String> {
        self.names.check()?;
        if self.upload_expires < Duration::from_secs(1) || self.upload_expires > MAX_EXPIRY {
            return Err("upload_expires must be between a second and seven days".into());
        }
        if self.abandoned_after < self.upload_expires + Duration::from_secs(60 * 60) {
            return Err(
                "abandoned_after must be at least an hour more than upload_expires, or files \
                 would be deleted while they are being uploaded"
                    .into(),
            );
        }
        // A century, past which adding to a timestamp is an error.
        if self.abandoned_after > Duration::from_secs(100 * 365 * 24 * 60 * 60) {
            return Err("abandoned_after is more than a century".into());
        }
        if self.sweep_every < Duration::from_secs(1) {
            return Err("sweep_every must be at least a second".into());
        }
        Ok(())
    }
}

impl Plugin for Storage {
    fn name(&self) -> &'static str {
        "storage"
    }

    fn routes(&self) -> Option<(String, Router<Arc<AppState>>)> {
        let settings = Settings {
            s3: self.s3.clone(),
            names: self.names.clone(),
            operations: self.names.operations(),
            upload_expires: self.upload_expires,
        };
        Some((self.prefix.clone(), routes::router(settings)))
    }

    fn layer(&self, router: Router) -> Router {
        let inside = Inside {
            app: router.clone(),
            prefix: self.prefix.as_str().into(),
        };
        router.layer(axum::middleware::from_fn_with_state(inside, caller::attach))
    }

    fn init<'a>(&'a self, ctx: &'a PluginContext) -> Init<'a> {
        Box::pin(async move {
            self.check().map_err(anyhow::Error::msg)?;
            self.s3
                .deny_private(ctx.state.config.outbound_deny_private)?;
            preflight::check(&ctx.state).await
        })
    }

    fn background(&self, ctx: PluginContext) -> Option<BackgroundTask> {
        Some(Box::pin(sweep::run(
            ctx.state.pool.clone(),
            self.s3.clone(),
            self.abandoned_after,
            self.sweep_every,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::s3::Credentials;
    use pretty_assertions::assert_eq;

    fn storage() -> Storage {
        Storage::new(S3::new("files", Credentials::new("the-id", "the-secret")).unwrap())
    }

    #[test]
    fn settings_that_cannot_work_are_refused() {
        let hours = |n: u64| Duration::from_secs(n * 60 * 60);
        assert_eq!(storage().check(), Ok(()));
        for bad in [
            storage().upload_expires(Duration::ZERO),
            storage().upload_expires(hours(8 * 24)),
            storage().upload_expires(hours(24)),
            storage().abandoned_after(hours(1)),
            storage().abandoned_after(Duration::MAX),
            storage().sweep_every(Duration::ZERO),
            storage().graphql_names(GraphqlNames::new("a b")),
        ] {
            assert!(bad.check().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn debug_has_no_credentials_in_it() {
        let shown = format!("{:?}", storage());
        assert!(!shown.contains("the-secret") && !shown.contains("the-id"));
    }

    #[test]
    fn a_prefix_has_one_slash_in_front() {
        for given in ["files", "/files", "/files/"] {
            assert_eq!(storage().prefix(given).prefix, "/files");
        }
    }

    /// What an allowlist is told to list has nothing in it that changes.
    #[test]
    fn the_operations_are_documents() {
        for document in storage().operations() {
            postrust_server::graphql::allowlist::canonical(&document).unwrap();
        }
    }
}
