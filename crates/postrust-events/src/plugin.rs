//! The plugin a binary adds.

use crate::admin;
use crate::config::{ConfigError, EventTrigger};
use crate::preflight;
use crate::retention::{self, Retention};
use crate::worker::Worker;
use axum::Router;
use postrust_server::plugin::{BackgroundTask, Init, Plugin, PluginContext};
use postrust_server::AppState;
use std::sync::Arc;
use std::time::Duration;

/// Event triggers, as a [`Plugin`].
///
/// ```no_run
/// # async fn run(triggers: Vec<postrust_events::EventTrigger>) -> anyhow::Result<()> {
/// use postrust_events::EventTriggers;
/// use postrust_server::{Builder, Host};
/// use std::time::Duration;
///
/// let config = postrust_core::AppConfig::try_from_env()?;
/// let events = EventTriggers::new(triggers)?
///     // Without this, delivered events are kept for ever.
///     .keep_delivered_for(Duration::from_secs(7 * 24 * 60 * 60));
/// let app = Builder::new(config, Host::SERVER)
///     .plugin(events)
///     .build()
///     .await?;
/// # let _ = app;
/// # Ok(())
/// # }
/// ```
///
/// Building the application fails when the outbox is not in the database, or
/// the role the server connects as may not use it, with an error naming the
/// SQL to apply. A capture trigger that is missing is only warned about, so
/// the migration adding one may land after the binary that delivers for it.
///
/// # Admin routes
///
/// Served at `/_/events` to an administrator, and to nobody else: they show
/// the rows and claims in every event.
///
/// | route | |
/// |---|---|
/// | `GET /_/events` | events, newest first. Filtered by `trigger` and `status` (`pending`, `retrying`, `delivered`, `dead`); `limit` is 50 unless given and at most 200; `before` takes the `next` of the page before |
/// | `GET /_/events/{id}` | one event, with its rows, session variables and latest 100 attempts |
/// | `POST /_/events/{id}/redeliver` | deliver it again |
///
/// An administrator is a caller with the Hasura admin secret
/// (`PGRST_HASURA_ADMIN_SECRET`) in `x-hasura-admin-secret`, or one with a
/// token for the role given to [`EventTriggers::admin_role`]. With neither
/// configured every request is refused. [`EventTriggers::without_admin_routes`]
/// takes them away altogether.
///
/// Redelivering makes an event as it was when it was captured: `pending`, due
/// now, and with `tries` back at 0, so that it has every retry its trigger
/// allows again. The attempts already logged are kept, and the new ones are
/// numbered from 1 again. The event keeps its `id`, which a webhook that
/// deduplicates will have seen. It is refused with 409 while the event is being
/// delivered, and for a trigger this server does not have.
pub struct EventTriggers {
    triggers: Vec<EventTrigger>,
    worker: Worker,
    retention: Retention,
    admin_routes: bool,
    admin_role: Option<String>,
}

impl EventTriggers {
    /// Deliver events for `triggers`. The outbox must already be in the
    /// database, and nothing is captured until their capture triggers are; see
    /// [`crate::sql`].
    ///
    /// Fails on a trigger that is not valid, and on one naming an environment
    /// variable that is not set. The variables are read here and not when the
    /// background task starts because a task has nobody to return an error to:
    /// the server would come up and deliver nothing.
    pub fn new(triggers: Vec<EventTrigger>) -> Result<Self, ConfigError> {
        Ok(EventTriggers {
            worker: Worker::new(triggers.clone())?,
            triggers,
            retention: Retention::default(),
            admin_routes: true,
            admin_role: None,
        })
    }

    /// Delete an event, and the log of its attempts, once it was delivered
    /// this long ago. Looked for every ten minutes, in small batches.
    ///
    /// Without this nothing is deleted and the outbox grows with every event.
    /// That is the default because deleting is the surprise that cannot be
    /// taken back.
    ///
    /// Only events of this plugin's triggers are deleted. Those of a trigger
    /// taken out of the configuration stay until somebody deletes them.
    ///
    /// The server's role needs [`crate::sql::grant_retention_sql`], without
    /// which building the application fails.
    pub fn keep_delivered_for(mut self, keep: Duration) -> Self {
        self.retention.delivered = Some(keep);
        self
    }

    /// The same for an event that ran out of retries, counted from its last
    /// attempt. Apart from [`Self::keep_delivered_for`], which leaves these
    /// alone: a dead event is a change its webhook never heard of, and once it
    /// is gone it cannot be redelivered.
    pub fn keep_dead_for(mut self, keep: Duration) -> Self {
        self.retention.dead = Some(keep);
        self
    }

    /// Also take a verified token whose database role is `role` for an
    /// administrator's on the admin routes. Beside the Hasura admin secret,
    /// not instead of it.
    ///
    /// Name a role that exists for this. Whoever has it reads every event,
    /// whatever that role may do in the database. A request with no token is
    /// never an administrator's, even where `role` is the anonymous role.
    pub fn admin_role(mut self, role: impl Into<String>) -> Self {
        self.admin_role = Some(role.into());
        self
    }

    /// Serve no admin routes.
    pub fn without_admin_routes(mut self) -> Self {
        self.admin_routes = false;
        self
    }

    fn names(&self) -> Vec<String> {
        self.triggers.iter().map(|t| t.name.clone()).collect()
    }
}

impl Plugin for EventTriggers {
    fn name(&self) -> &'static str {
        "events"
    }

    /// Without a worker nothing is delivered, and the outbox only grows.
    fn requires_background(&self) -> bool {
        true
    }

    fn routes(&self) -> Option<(String, Router<Arc<AppState>>)> {
        self.admin_routes.then(|| {
            let settings = admin::Settings {
                admin_role: self.admin_role.clone(),
                triggers: self.names(),
            };
            (admin::PREFIX.to_string(), admin::router(settings))
        })
    }

    fn init<'a>(&'a self, ctx: &'a PluginContext) -> Init<'a> {
        Box::pin(preflight::check(
            &ctx.state.pool,
            &self.triggers,
            &self.retention,
        ))
    }

    fn background(&self, ctx: PluginContext) -> Option<BackgroundTask> {
        let pool = ctx.state.pool.clone();
        let deliver = self.worker.clone().run(pool.clone());
        let clean = retention::run(pool, self.names(), self.retention);
        Some(Box::pin(async move {
            // Each ends when the pool is closed, and cleaning up at once when
            // there is no limit.
            tokio::join!(deliver, clean);
        }))
    }
}
