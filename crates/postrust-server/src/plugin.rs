//! Plugins: units of behaviour added to the application at build time.
//!
//! A plugin is a Rust value linked into the binary and handed to
//! [`Builder::plugin`](crate::Builder::plugin). Nothing is loaded at run time:
//! a stable ABI is a promise this crate is not ready to make, and its semver
//! already covers a trait.
//!
//! [`Builder::nest`](crate::Builder::nest) answers "serve these routes too".
//! A plugin is for what a router alone cannot be: something that also works
//! while no request is being answered (delivering events, running a schedule)
//! and that needs to hear when the schema cache was reloaded.
//!
//! Every method but [`Plugin::name`] has a default, so a hook added in a later
//! minor release breaks no plugin written against this one.
//!
//! # Stopping
//!
//! Nothing tells a plugin that the server is stopping, because nothing tells
//! the server: it ends with its process. Work that must survive that belongs
//! in the database, claimed under a lease that runs out, not in a task.
//!
//! # What a plugin is not
//!
//! Not a place for access control over tables. What a role may see is decided
//! where the GraphQL schema is built, from a cache already reduced to that
//! role, and a plugin runs beside that rather than inside it. A binary built
//! without some plugin must not be one that serves more than it should.

use crate::build::Host;
use crate::state::AppState;
use axum::Router;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::watch;

/// What [`Plugin::init`] returns: a check made once, before serving.
pub type Init<'a> = Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>;

/// Work a plugin does for as long as the server runs.
pub type BackgroundTask = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// What a plugin is given to work with.
///
/// Cheap to clone: a plugin's background task usually keeps one.
#[derive(Clone)]
#[non_exhaustive]
pub struct PluginContext {
    /// The state every route shares: the pool, the schema cache, the
    /// configuration. For a `LISTEN`, or anything else that needs one
    /// connection for longer than a transaction, take it from
    /// [`AppState::session_pool`].
    pub state: Arc<AppState>,
    /// What the host can do. A plugin that behaves differently on a host with
    /// no background work reads it here.
    pub host: Host,
    reloads: watch::Receiver<u64>,
}

impl PluginContext {
    pub(crate) fn new(state: Arc<AppState>, host: Host, reloads: watch::Receiver<u64>) -> Self {
        PluginContext {
            state,
            host,
            reloads,
        }
    }

    /// Resolves each time the schema cache has been reloaded, and never on a
    /// host that does not reload it.
    ///
    /// For a background task that is already a loop and wants reloads as one
    /// more thing to `select!` on. A plugin with no task of its own implements
    /// [`Plugin::on_reload`] instead.
    ///
    /// Reloads are counted, not queued: two in quick succession may be seen as
    /// one, which is right for "read the cache again" and wrong for anything
    /// that needs each one.
    pub async fn reloaded(&mut self) {
        if self.reloads.changed().await.is_err() {
            // The sender is gone, so no reload will ever come. Waiting forever
            // is the honest answer; returning would spin the caller's loop.
            std::future::pending::<()>().await;
        }
    }
}

/// A unit of behaviour added to the application.
///
/// ```no_run
/// # async fn run() -> anyhow::Result<()> {
/// use axum::{routing::get, Router};
/// use postrust_server::plugin::{BackgroundTask, Plugin, PluginContext};
/// use postrust_server::{AppState, Builder, Host};
/// use std::sync::Arc;
///
/// struct Heartbeat;
///
/// impl Plugin for Heartbeat {
///     fn name(&self) -> &'static str {
///         "heartbeat"
///     }
///
///     fn routes(&self) -> Option<(String, Router<Arc<AppState>>)> {
///         let router = Router::new().route("/", get(|| async { "beating" }));
///         Some(("/heartbeat".to_string(), router))
///     }
///
///     fn background(&self, _ctx: PluginContext) -> Option<BackgroundTask> {
///         Some(Box::pin(async {
///             loop {
///                 tokio::time::sleep(std::time::Duration::from_secs(60)).await;
///                 tracing::info!("still here");
///             }
///         }))
///     }
/// }
///
/// let config = postrust_core::AppConfig::try_from_env()?;
/// let app = Builder::new(config, Host::SERVER)
///     .plugin(Heartbeat)
///     .build()
///     .await?;
/// # let _ = app;
/// # Ok(())
/// # }
/// ```
pub trait Plugin: Send + Sync + 'static {
    /// What the plugin is called in logs and errors. Lowercase, and unique
    /// among the plugins of one application: two of one name are refused.
    fn name(&self) -> &'static str;

    /// Whether the plugin is useless without background work.
    ///
    /// `true` makes [`Builder::build`](crate::Builder::build) refuse a host
    /// that runs none (AWS Lambda), with an error naming the plugin. The
    /// alternative is a plugin that is accepted, never runs, and is found out
    /// from the events it did not deliver.
    ///
    /// Leave it `false` for a plugin whose routes are worth serving on their
    /// own; its [`background`](Plugin::background) task is then skipped on
    /// such a host.
    fn requires_background(&self) -> bool {
        false
    }

    /// Routes served beside the API, as a prefix and a router.
    ///
    /// Exactly as [`Builder::nest`](crate::Builder::nest): the prefix is
    /// checked against the server's own paths, the caller's nests and every
    /// other plugin's, and the router is served inside the same CORS policy,
    /// body limit and `OPTIONS` handling.
    fn routes(&self) -> Option<(String, Router<Arc<AppState>>)> {
        None
    }

    /// Wrap the whole application, as [`Builder::layer`](crate::Builder::layer)
    /// does, for a plugin that has to see every request: a rate limit, an
    /// audit log.
    ///
    /// Here rather than left to a second call on the builder so that a plugin
    /// made of a layer and something else cannot be added by halves. Plugins'
    /// layers go on in the order the plugins were added, inside any layer the
    /// caller gave to `Builder::layer`.
    ///
    /// What a layer sees is the request as it arrived. The verified role and
    /// claims are not on it: verification happens further in. A layer that
    /// wants to be told who the caller turned out to be, once the request was
    /// answered, asks with [`observe`](crate::observe::observe).
    fn layer(&self, router: Router) -> Router {
        router
    }

    /// Checked once, after the database is connected and the schema cache is
    /// loaded, and before anything is served.
    ///
    /// For what a constructor cannot know: that the tables the plugin needs
    /// are there, that the role the server connects as may read them. An
    /// error stops [`Builder::build`](crate::Builder::build), named after the
    /// plugin, which is the point -- a plugin that cannot work is better
    /// refused at start-up than found out from what it never did.
    ///
    /// Called on every host, in the order the plugins were added.
    fn init<'a>(&'a self, ctx: &'a PluginContext) -> Init<'a> {
        let _ = ctx;
        Box::pin(async { Ok(()) })
    }

    /// Work done for as long as the server runs.
    ///
    /// Called once, after the database is connected and the schema cache is
    /// loaded. The future is spawned as given, so it is the plugin's to keep
    /// alive: one that returns or panics is finished and is not restarted,
    /// and either is logged. A panic takes only the task down in a build that
    /// unwinds; the published binaries are built with `panic = "abort"`, where
    /// it takes the process, as a panic anywhere in the server does.
    ///
    /// Not called on a host without background work.
    fn background(&self, ctx: PluginContext) -> Option<BackgroundTask> {
        let _ = ctx;
        None
    }

    /// Root fields this plugin adds to the GraphQL schema: the hook a remote
    /// schema or an action is built on.
    ///
    /// Asked once, after every plugin's [`init`](Plugin::init), so what the
    /// extension needs can be read there. The extension itself is then called
    /// for every schema built, at start-up and on each reload, once for the
    /// unrestricted schema and once per role -- and which roles get a field is
    /// for it to decide, since the permission document knows only tables.
    /// [`postrust_graphql::extension`] says what it may not do. Ignored where
    /// GraphQL is not served.
    #[cfg(feature = "graphql")]
    fn graphql(&self) -> Option<Arc<dyn postrust_graphql::SchemaExtension>> {
        None
    }

    /// Called after each successful reload of the schema cache.
    ///
    /// On the reloader's side of things, one plugin after another, so it
    /// should not block: note what changed and return. Not called on a host
    /// that does not reload. A panic here is caught and logged where the build
    /// unwinds, so the plugins after this one still hear of the reload.
    fn on_reload(&self, ctx: &PluginContext) {
        let _ = ctx;
    }
}

/// The plugins of one application, in the order they were given.
pub(crate) type Plugins = Vec<Arc<dyn Plugin>>;

/// Refuse a set of plugins that cannot all be honoured on `host`.
///
/// Before anything is connected to, like the prefix checks: a plugin that
/// cannot run is a configuration error, and needs no database to find.
pub(crate) fn check(plugins: &Plugins, host: Host) -> anyhow::Result<()> {
    let mut seen: Vec<&str> = Vec::with_capacity(plugins.len());
    for plugin in plugins {
        let name = plugin.name();
        if name.trim().is_empty() {
            anyhow::bail!("a plugin has an empty name");
        }
        if seen.contains(&name) {
            anyhow::bail!("plugin {name:?} was added twice");
        }
        if plugin.requires_background() && !host.background_tasks {
            anyhow::bail!("plugin {name:?} needs background work, which this host does not run");
        }
        seen.push(name);
    }
    Ok(())
}

/// Run every plugin's [`Plugin::init`], then start what the plugins do
/// outside of answering requests.
///
/// Nothing is started on a host without background work: [`check`] has
/// already refused the plugins that cannot do without it.
pub(crate) async fn start(
    plugins: Plugins,
    state: Arc<AppState>,
    host: Host,
    reloads: watch::Receiver<u64>,
) -> anyhow::Result<()> {
    if plugins.is_empty() {
        return Ok(());
    }
    let ctx = PluginContext::new(state, host, reloads);

    for plugin in &plugins {
        plugin
            .init(&ctx)
            .await
            .map_err(|e| anyhow::anyhow!("plugin {:?}: {e:#}", plugin.name()))?;
    }
    if !host.background_tasks {
        return Ok(());
    }

    for plugin in &plugins {
        if let Some(task) = plugin.background(ctx.clone()) {
            let name = plugin.name();
            tracing::info!("Plugin {name}: background task started");
            let running = tokio::spawn(task);
            // Watched, so a task that stops is said to have stopped rather
            // than found out from what it no longer does.
            tokio::spawn(async move {
                match running.await {
                    Ok(()) => tracing::warn!("Plugin {name}: background task finished"),
                    Err(e) => tracing::error!("Plugin {name}: background task failed: {e}"),
                }
            });
        }
    }

    // One task tells every plugin about a reload, rather than one each: the
    // order is then the order they were added in, every time.
    let mut waiting = ctx.clone();
    tokio::spawn(async move {
        loop {
            waiting.reloaded().await;
            for plugin in &plugins {
                let told = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    plugin.on_reload(&ctx)
                }));
                if told.is_err() {
                    tracing::error!("Plugin {}: on_reload panicked", plugin.name());
                }
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Named(&'static str, bool);

    impl Plugin for Named {
        fn name(&self) -> &'static str {
            self.0
        }
        fn requires_background(&self) -> bool {
            self.1
        }
    }

    fn plugins(given: &[(&'static str, bool)]) -> Plugins {
        given
            .iter()
            .map(|&(name, needs)| Arc::new(Named(name, needs)) as Arc<dyn Plugin>)
            .collect()
    }

    #[test]
    fn distinct_plugins_are_accepted() {
        check(&plugins(&[("a", false), ("b", true)]), Host::SERVER).unwrap();
    }

    #[test]
    fn a_name_twice_is_refused() {
        let err = check(&plugins(&[("a", false), ("a", false)]), Host::SERVER).unwrap_err();
        assert!(err.to_string().contains("added twice"), "{err}");
    }

    #[test]
    fn an_empty_name_is_refused() {
        let err = check(&plugins(&[(" ", false)]), Host::SERVER).unwrap_err();
        assert!(err.to_string().contains("empty name"), "{err}");
    }

    #[test]
    fn a_plugin_needing_background_work_is_refused_where_there_is_none() {
        let err = check(&plugins(&[("events", true)]), Host::LAMBDA).unwrap_err();
        assert!(err.to_string().contains("\"events\""), "{err}");
        // One that can do without is fine there.
        check(&plugins(&[("routes", false)]), Host::LAMBDA).unwrap();
    }
}
