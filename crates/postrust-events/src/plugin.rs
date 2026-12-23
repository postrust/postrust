//! The plugin a binary adds.

use crate::config::{ConfigError, EventTrigger};
use crate::preflight;
use crate::worker::Worker;
use postrust_server::plugin::{BackgroundTask, Init, Plugin, PluginContext};

/// Event triggers, as a [`Plugin`].
///
/// ```no_run
/// # async fn run(triggers: Vec<postrust_events::EventTrigger>) -> anyhow::Result<()> {
/// use postrust_events::EventTriggers;
/// use postrust_server::{Builder, Host};
///
/// let config = postrust_core::AppConfig::try_from_env()?;
/// let app = Builder::new(config, Host::SERVER)
///     .plugin(EventTriggers::new(triggers)?)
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
pub struct EventTriggers {
    triggers: Vec<EventTrigger>,
    worker: Worker,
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
        })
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

    fn init<'a>(&'a self, ctx: &'a PluginContext) -> Init<'a> {
        Box::pin(preflight::check(&ctx.state.pool, &self.triggers))
    }

    fn background(&self, ctx: PluginContext) -> Option<BackgroundTask> {
        Some(Box::pin(self.worker.clone().run(ctx.state.pool.clone())))
    }
}
