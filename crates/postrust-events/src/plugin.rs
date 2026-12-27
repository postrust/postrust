//! The plugin a binary adds.

use crate::admin;
use crate::config::{ConfigError, EventTrigger};
use crate::delivery::Kind;
use crate::metrics;
use crate::preflight;
use crate::retention::{self, Retention};
use crate::schedule::CronTrigger;
use crate::scheduler::Scheduler;
use crate::worker::Worker;
use axum::Router;
use postrust_server::plugin::{BackgroundTask, Init, Plugin, PluginContext};
use postrust_server::AppState;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

/// Event triggers, cron triggers and one-off scheduled events, as a [`Plugin`].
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
/// # Scheduled deliveries
///
/// [`EventTriggers::cron_triggers`] adds webhooks called on a schedule, and
/// [`EventTriggers::scheduled_events`] has one-off events delivered. They are
/// independent of the event triggers, of which there may be none, and are
/// delivered by the same background task in the same way:
///
/// - **Each slot of a cron trigger is delivered at least once and is one
///   delivery**, however many servers run the trigger: two slots are never
///   merged into one, and a repeat has the `id` of the first.
/// - **An occurrence missed while every server was down is delivered late**, if
///   it is no later than the trigger's `tolerance_seconds` (6 hours unless
///   given) and was among the 100 next ones when the last server stopped. One
///   that is later is dropped, as `dead`. Those beyond the 100 never were.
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
/// With [`EventTriggers::manual_invocation`] also:
///
/// | route | |
/// |---|---|
/// | `POST /_/events/invoke` | fire a trigger with a payload given in the request. The body is the arguments of Hasura's `invoke_event_trigger`, `{"name": ..., "payload": ...}`, and the answer its `event_id` |
///
/// With cron triggers or [`EventTriggers::scheduled_events`] also:
///
/// | route | |
/// |---|---|
/// | `GET /_/events/scheduled` | occurrences and one-off events, latest scheduled first. Filtered as events are, and by `type` (`cron`, `one_off`); `status` may be `cancelled` too |
/// | `GET /_/events/scheduled/{id}` | one of them, with its payload, comment and latest 100 attempts |
/// | `POST /_/events/scheduled` | create a one-off event. The body is the arguments of Hasura's `create_scheduled_event`, and the answer its `event_id` |
/// | `POST /_/events/scheduled/{id}/cancel` | have a one-off event not delivered |
///
/// The last two only with [`EventTriggers::scheduled_events`]. No answer holds a
/// webhook's URL or a header's value, those of a one-off event included.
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
    manual: bool,
    cron: Vec<CronTrigger>,
    /// The variables one-off events may name, or `None` if there are to be no
    /// such events.
    one_off: Option<BTreeSet<String>>,
    scheduler: Scheduler,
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
            manual: false,
            cron: Vec::new(),
            one_off: None,
            scheduler: Scheduler::new(&[], None)?,
        })
    }

    /// Also call webhooks on a schedule. Added to those given before.
    ///
    /// Fails as [`Self::new`] does, and on a schedule that cannot be read or
    /// never comes due.
    ///
    /// The server's role needs [`crate::sql::grant_scheduled_sql`]. Nothing
    /// has to be created for a trigger, and to take one away it is enough to
    /// take it out of the configuration: a server delivers only for the
    /// triggers it has. See [`crate::sql::drop_cron_trigger_sql`] for what is
    /// left in the table, and [`crate::schedule`] for what a schedule may be.
    pub fn cron_triggers(mut self, triggers: Vec<CronTrigger>) -> Result<Self, ConfigError> {
        self.cron.extend(triggers);
        self.scheduler = Scheduler::new(&self.cron, self.one_off.clone())?;
        Ok(self)
    }

    /// Also deliver one-off events, those created by
    /// [`ScheduledEvent::create`](crate::ScheduledEvent#method.create) and over
    /// the admin routes.
    ///
    /// Off unless asked for, because it lets an administrator do more than look:
    /// have this server send a request to any address it can reach, one behind
    /// the firewall included, and read the start of the answer. With
    /// `PGRST_OUTBOUND_DENY_PRIVATE` set, to any public address.
    ///
    /// The server's role needs [`crate::sql::grant_scheduled_sql`].
    pub fn scheduled_events(mut self) -> Self {
        let variables = self.one_off.take().unwrap_or_default();
        self.one_off = Some(variables.clone());
        self.scheduler.deliver_one_off(variables);
        self
    }

    /// Deliver one-off events, as [`Self::scheduled_events`] does, and let them
    /// take a webhook or a header's value from the environment variable
    /// `name`, whole or as a `{{NAME}}` template in it.
    ///
    /// Each has to be named here. An event says where it goes, so one that
    /// could name any variable would send the database's password there.
    pub fn scheduled_event_variable(mut self, name: impl Into<String>) -> Self {
        self.one_off.get_or_insert_default().insert(name.into());
        self.scheduled_events()
    }

    /// Let an administrator fire a trigger that has
    /// [`enable_manual`](EventTrigger::enable_manual) without a change to its
    /// table, as Hasura's `invoke_event_trigger` does. The event has the
    /// operation `MANUAL` and the administrator's payload as its new row, and is
    /// delivered, retried and logged like any other.
    ///
    /// Off unless asked for, because the server has to be able to write to the
    /// outbox then: its role needs [`crate::sql::grant_manual_sql`], and an
    /// outbox from before this [`crate::sql::install_sql`] again.
    pub fn manual_invocation(mut self) -> Self {
        self.manual = true;
        self
    }

    /// Delete an event, and the log of its attempts, once it was delivered
    /// this long ago. Looked for every ten minutes, in small batches.
    ///
    /// Without this nothing is deleted and the outbox grows with every event.
    /// That is the default because deleting is the surprise that cannot be
    /// taken back.
    ///
    /// Occurrences of cron triggers and one-off events go the same way, one that
    /// was cancelled as one that was delivered.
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

    fn has_scheduled(&self) -> bool {
        !self.cron.is_empty() || self.one_off.is_some()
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
                manual: self.manual.then(|| {
                    let invocable = |t: &EventTrigger| admin::Invocable {
                        schema: t.schema.clone(),
                        table: t.table.clone(),
                        enabled: t.enable_manual,
                    };
                    let triggers = self.triggers.iter();
                    triggers.map(|t| (t.name.clone(), invocable(t))).collect()
                }),
                scheduled: self.has_scheduled(),
                one_off: self.one_off.clone(),
            };
            (admin::PREFIX.to_string(), admin::router(settings))
        })
    }

    fn init<'a>(&'a self, ctx: &'a PluginContext) -> Init<'a> {
        // Here and not in `new`, which may well run before there is a meter.
        metrics::start();
        let deny = ctx.state.config.outbound_deny_private;
        self.scheduler.deny_private(deny);
        let worker = self.worker.clone().deny_private(deny);
        Box::pin(async move {
            worker.check()?;
            self.scheduler.check()?;
            preflight::check(
                &ctx.state.pool,
                &self.triggers,
                &self.retention,
                self.has_scheduled(),
                self.manual,
            )
            .await
        })
    }

    fn background(&self, ctx: PluginContext) -> Option<BackgroundTask> {
        let pool = ctx.state.pool.clone();
        let worker = self.worker.clone();
        let deliver = worker
            .listen_on(ctx.state.session_pool().clone())
            .run(pool.clone());
        let schedule = self.scheduler.clone().run(pool.clone());
        let events = self.names().into_iter();
        let cron = self.cron.iter().map(|trigger| trigger.name.clone());
        let one_off = self.one_off.iter().map(|_| String::new());
        let queues: Vec<(Kind, String)> = events
            .map(|name| (Kind::Event, name))
            .chain(cron.map(|name| (Kind::Cron, name)))
            .chain(one_off.map(|name| (Kind::OneOff, name)))
            .collect();
        let count = metrics::watch(pool.clone(), queues.clone());
        let clean = retention::run(pool, queues, self.retention);
        Some(Box::pin(async move {
            // Each ends when the pool is closed, or at once when there is
            // nothing for it to do.
            tokio::join!(deliver, schedule, clean, count);
        }))
    }
}
