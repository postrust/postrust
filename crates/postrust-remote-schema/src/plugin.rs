//! The plugin a binary adds.

use crate::client::{self, Endpoint, Failure};
use crate::config::{ConfigError, RemoteSchema};
use crate::introspection::{self, Model};
use crate::joined::{self, OnType};
use crate::lookup::Lookups;
use crate::{subset, types};
use postrust_server::graphql::{SchemaExtender, SchemaExtension, Scope};
use postrust_server::plugin::{BackgroundTask, Init, Plugin, PluginContext};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// How long to wait before asking a remote that was not there again: at
/// first, and at most.
const RETRY: (Duration, Duration) = (Duration::from_secs(5), Duration::from_secs(5 * 60));

/// Why a remote's fields could not be added.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RemoteSchemaError {
    /// The introspection query was not answered.
    #[error("remote schema {remote:?} could not be introspected: it {reason}")]
    Introspection {
        /// The remote.
        remote: String,
        /// What happened.
        reason: String,
    },

    /// It was answered with a schema that cannot be served.
    #[error("remote schema {remote:?} cannot be served: {reason}")]
    Schema {
        /// The remote.
        remote: String,
        /// What is wrong with it.
        reason: String,
    },

    /// The part of it given to a role is not a part of it.
    #[error(
        "the schema for role {role:?} does not fit remote schema {remote:?}, so the role cannot \
         be served: {reason}"
    )]
    RoleSchema {
        /// The remote.
        remote: String,
        /// The role.
        role: String,
        /// What does not fit.
        reason: String,
    },

    /// A relationship to it that it does not have the field for, or one from
    /// a type of its that it does not have, that cannot be joined so, or that
    /// the remote it leads to does not have the field for.
    #[error("relationship {relationship:?} does not fit remote schema {remote:?}: {reason}")]
    Relationship {
        /// The remote.
        remote: String,
        /// The table, or the remote's type, and the field's name.
        relationship: String,
        /// What does not fit.
        reason: String,
    },

    /// Two remotes have a name in common.
    #[error(
        "remote schemas {first:?} and {second:?} both have {name}; give one of them a type \
         prefix and a namespace"
    )]
    Clash {
        /// The one that has it already.
        first: String,
        /// The one that would add it again.
        second: String,
        /// What they share.
        name: String,
    },
}

/// One remote: how it is configured, how it is reached, and what it has.
pub(crate) struct Remote {
    pub(crate) config: RemoteSchema,
    pub(crate) endpoint: Endpoint,
    pub(crate) lookups: Lookups,
    /// Empty until the remote has been introspected.
    served: OnceLock<Served>,
}

/// What a remote has, and what each role with a part of it has.
struct Served {
    whole: Arc<Model>,
    /// A role whose schema did not fit is not here, and so has nothing.
    parts: HashMap<String, Arc<Model>>,
}

impl Remote {
    pub(crate) fn name(&self) -> &str {
        &self.config.name
    }

    /// Ask the remote for its schema and check it, without keeping it.
    async fn introspect(self: &Arc<Self>) -> Result<Served, RemoteSchemaError> {
        let unusable = |reason| RemoteSchemaError::Schema {
            remote: self.name().to_string(),
            reason,
        };
        let data = self
            .endpoint
            // Nobody is asking yet, so there is no session or client to add.
            .execute(
                introspection::QUERY,
                Map::new(),
                self.endpoint.headers().clone(),
            )
            .await
            .map_err(|failure: Failure| {
                let detail = failure.detail();
                RemoteSchemaError::Introspection {
                    remote: self.name().to_string(),
                    reason: match detail.is_empty() {
                        true => failure.to_string(),
                        false => format!("{failure}: {detail}"),
                    },
                }
            })?;
        let model = Model::read(Value::Object(data), &self.config).map_err(unusable)?;
        let does_not_fit = |relationship: String, reason: String| {
            let e = RemoteSchemaError::Relationship {
                remote: self.name().to_string(),
                relationship,
                reason,
            };
            if !self.config.optional {
                return Err(e);
            }
            tracing::error!("{e}. It is left out");
            Ok(())
        };
        let (mut joined, mut joins) = (Vec::new(), Vec::new());
        for relationship in self.config.on_types() {
            match relationship.bind(&model) {
                Ok(join) => {
                    if !model.registered.contains(relationship.type_name()) {
                        tracing::warn!(
                            "No query or mutation of remote schema {:?} gives the type of the \
                             relationship {:?}, so nobody can ask for it",
                            self.name(),
                            relationship.label()
                        );
                    }
                    joined.push(relationship);
                    joins.push(join);
                }
                Err(reason) => does_not_fit(relationship.label(), reason)?,
            }
        }
        let model = Arc::new(model.with_joins(joins));
        types::check(self, &model).map_err(unusable)?;

        for relationship in &self.config.relationships {
            if let Err(reason) = relationship.bind(&model) {
                does_not_fit(relationship.label(), reason)?;
            }
        }

        let mut parts = HashMap::new();
        for (role, sdl) in &self.config.role_schemas {
            let part = subset::part(&model, role, &sdl.0, self.config.namespace.is_some())
                // Of those that fit the whole, and no others: a part may lack
                // the very thing another clashes with.
                .map(|part| Arc::new(self.joined(role, part, &joined)))
                .and_then(|part| types::check(self, &part).map(|()| part));
            match part {
                Ok(part) => {
                    self.report_withheld(role, &part);
                    parts.insert(role.clone(), part);
                }
                Err(reason) => {
                    let e = RemoteSchemaError::RoleSchema {
                        remote: self.name().to_string(),
                        role: role.clone(),
                        reason,
                    };
                    // One role's mistake does not take a remote that is
                    // there from everyone else.
                    if !self.config.optional {
                        return Err(e);
                    }
                    tracing::error!("{e}. The role has nothing of this remote schema");
                }
            }
        }
        Ok(Served {
            whole: model,
            parts,
        })
    }

    /// `part` with those of `relationships` that fit it, saying which do not
    /// though the type is in it. Nothing else would.
    ///
    /// One that joins on a field the part leaves out does not: which rows
    /// there are would tell the role what is in the field.
    fn joined(&self, role: &str, part: Model, relationships: &[OnType]) -> Model {
        let mut joins = Vec::new();
        for relationship in relationships {
            if part.get(relationship.type_name()).is_none() {
                continue;
            }
            match relationship.bind(&part) {
                Ok(join) => joins.push(join),
                Err(reason) => self.warn_withheld(role, &relationship.label(), &reason),
            }
        }
        part.with_joins(joins)
    }

    fn warn_withheld(&self, role: &str, relationship: &str, reason: &str) {
        tracing::warn!(
            "Role {role:?} does not get the relationship {relationship:?} of remote schema {:?}: \
             {reason}",
            self.name()
        );
    }

    /// Say which relationships a role with a part of the remote does not get
    /// though the root field is in it. Nothing else would.
    fn report_withheld(&self, role: &str, part: &Model) {
        for relationship in &self.config.relationships {
            if !relationship.is_offered(part) {
                continue;
            }
            if let Err(reason) = relationship.bind(part) {
                self.warn_withheld(role, &relationship.label(), &reason);
            }
        }
    }
}

/// Remote schemas, as a [`Plugin`].
///
/// ```no_run
/// # async fn run() -> anyhow::Result<()> {
/// use postrust_remote_schema::{RemoteSchema, RemoteSchemas};
/// use postrust_server::{Builder, Host};
///
/// let config = postrust_core::AppConfig::try_from_env()?;
/// let remotes = RemoteSchemas::new([
///     RemoteSchema::new("countries", "https://countries.example.com/graphql")
///         .type_prefix("Countries_")
///         .roles(["user"]),
/// ])?;
/// let app = Builder::new(config, Host::SERVER)
///     .plugin(remotes)
///     .build()
///     .await?;
/// # let _ = app;
/// # Ok(())
/// # }
/// ```
///
/// Each remote is introspected once, when the application is built, which
/// fails if one cannot be, unless it was configured with
/// [`RemoteSchema::start_without_it`]. A change to a remote's schema is seen
/// on a restart.
///
/// # Who may use a remote
///
/// An administrator, and the roles given to [`RemoteSchema::roles`]. A role
/// given a [`RemoteSchema::role_schema`] may use that part of it. Nobody else,
/// unless [`RemoteSchema::public`] says so.
///
/// On a server **with no permission document** everybody is answered from one
/// schema, so everybody can *see* a remote's fields there. Using one still
/// takes a caller the server knows as an administrator or as one of the roles
/// given: anyone else is refused before the remote is asked.
pub struct RemoteSchemas {
    remotes: Remotes,
}

impl RemoteSchemas {
    /// Serve these remotes' fields.
    ///
    /// Fails on a remote that is not configured correctly, and on one naming
    /// an environment variable that is not set. Nothing is sent yet.
    pub fn new(remotes: impl IntoIterator<Item = RemoteSchema>) -> Result<Self, ConfigError> {
        let client = client::http_client()?;
        let mut seen = HashSet::new();
        let mut related = HashSet::new();
        let remotes = remotes
            .into_iter()
            .map(|config| {
                let endpoint = Endpoint::new(client.clone(), &config)?;
                if !seen.insert(config.name.clone()) {
                    return Err(ConfigError::DuplicateName(config.name));
                }
                for relationship in &config.relationships {
                    if !related.insert(relationship.label()) {
                        return Err(ConfigError::Relationship {
                            remote: config.name.clone(),
                            relationship: relationship.label(),
                            reason: "the table has another of that name".to_string(),
                        });
                    }
                }
                Ok(Arc::new(Remote {
                    config,
                    endpoint,
                    lookups: Lookups::default(),
                    served: OnceLock::new(),
                }))
            })
            .collect::<Result<Vec<_>, _>>()?;
        for remote in &remotes {
            for relationship in &remote.config.remote_relationships {
                if !seen.contains(&relationship.remote) {
                    return Err(ConfigError::Relationship {
                        remote: remote.name().to_string(),
                        relationship: relationship.label(),
                        reason: format!("there is no remote schema {:?}", relationship.remote),
                    });
                }
            }
        }

        // The server puts this in front of a clash it finds, and is the only
        // one to find a clash with a table. So it says which remotes, and
        // what to do.
        let names: Vec<&str> = remotes.iter().map(|remote| remote.name()).collect();
        let label = format!(
            "remote schema {} (where a name is taken, give the remote a type_prefix or a \
             namespace)",
            names.join(", ")
        );
        Ok(RemoteSchemas {
            remotes: Remotes {
                all: remotes.into(),
                label: label.into(),
                adding: Arc::default(),
            },
        })
    }

    /// Whether to refuse remotes at addresses that are not public.
    pub(crate) fn deny_private(&self, deny: bool) {
        for remote in self.remotes.all.iter() {
            remote.endpoint.deny_private(deny);
        }
    }

    /// Introspect every remote.
    pub(crate) async fn load(&self) -> Result<(), RemoteSchemaError> {
        let remotes = &self.remotes;
        let asked = remotes.all.iter().map(|remote| remote.introspect());
        let answers = futures::future::join_all(asked).await;
        for (remote, answer) in remotes.all.iter().zip(answers) {
            match answer {
                Ok(served) => remotes.add(remote, served)?,
                Err(e) if remote.config.optional => {
                    tracing::warn!("{e}. Starting without it");
                }
                Err(e) => return Err(e),
            }
        }
        remotes.check_between(None)
    }

    pub(crate) fn extension(&self) -> Arc<dyn SchemaExtension> {
        Arc::new(self.remotes.clone())
    }

    /// Ask the remotes that are missing until each has answered.
    pub(crate) async fn retry(remotes: Remotes, (first, most): (Duration, Duration)) {
        let mut wait = first;
        loop {
            let missing = remotes.missing();
            if missing.is_empty() {
                return;
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(most);
            for remote in missing {
                let added = match remote.introspect().await {
                    Ok(served) => remotes.add(&remote, served),
                    Err(e) => Err(e),
                };
                match added {
                    Ok(()) => {
                        tracing::info!(
                            "Remote schema {:?} has answered. Its fields are served from the \
                             next schema reload on",
                            remote.name()
                        );
                        // Reports all there is, and gives back none.
                        let _ = remotes.check_between(Some(&remote));
                    }
                    Err(e) => tracing::warn!("{e}. Trying again"),
                }
            }
        }
    }

    /// A remote and what `role` has of it.
    #[cfg(test)]
    pub(crate) fn served_to(&self, role: Option<&str>) -> (Arc<Remote>, Arc<Model>) {
        let remote = &self.remotes.all[0];
        let served = remote.served.get().expect("introspected");
        let part = role.and_then(|role| served.parts.get(role));
        (
            Arc::clone(remote),
            Arc::clone(part.unwrap_or(&served.whole)),
        )
    }

    #[cfg(test)]
    pub(crate) fn remotes(&self) -> Remotes {
        self.remotes.clone()
    }
}

/// The remotes, shared by the plugin, its background task and the schema.
#[derive(Clone)]
pub(crate) struct Remotes {
    all: Arc<[Arc<Remote>]>,
    label: Arc<str>,
    /// Held while one is compared with the others and added.
    adding: Arc<Mutex<()>>,
}

impl Remotes {
    pub(crate) fn missing(&self) -> Vec<Arc<Remote>> {
        self.all
            .iter()
            .filter(|remote| remote.served.get().is_none())
            .cloned()
            .collect()
    }

    /// Keep what a remote answered, if it shares no name with another.
    ///
    /// The whole is compared, which has every name a part of it has.
    ///
    /// Compared here because an administrator's schema has every remote in it,
    /// so two that clash would leave the server with no GraphQL at all.
    fn add(&self, remote: &Arc<Remote>, served: Served) -> Result<(), RemoteSchemaError> {
        let _adding = self.adding.lock().unwrap_or_else(|e| e.into_inner());
        let names: HashSet<String> = types::taken(remote, &served.whole).into_iter().collect();
        for other in self.all.iter() {
            let Some(theirs) = other.served.get() else {
                continue;
            };
            if let Some(name) = types::taken(other, &theirs.whole)
                .into_iter()
                .find(|name| names.contains(name))
            {
                return Err(RemoteSchemaError::Clash {
                    first: other.name().to_string(),
                    second: remote.name().to_string(),
                    name,
                });
            }
        }
        if served.whole.subscription.is_some() {
            tracing::info!(
                "Remote schema {:?} has subscriptions, which are not served",
                remote.name()
            );
        }
        let _ = remote.served.set(served);
        Ok(())
    }

    /// Check the relationships between remotes against the ones they lead to,
    /// which takes both to be there, and say which roles do not get one.
    ///
    /// Those from and to `added` where there is one. The server is running
    /// then, so what does not fit is logged and never an error.
    fn check_between(&self, added: Option<&Arc<Remote>>) -> Result<(), RemoteSchemaError> {
        for remote in self.all.iter() {
            let Some(served) = remote.served.get() else {
                continue;
            };
            for relationship in &remote.config.remote_relationships {
                let label = relationship.label();
                let is_on = |model: &Model| {
                    let mut joins = model.joins().iter();
                    joins.any(|join| join.label() == label)
                };
                let Some(target) = self
                    .all
                    .iter()
                    .find(|other| other.name() == relationship.remote)
                else {
                    continue;
                };
                let is_new = added
                    .is_none_or(|added| Arc::ptr_eq(added, remote) || Arc::ptr_eq(added, target));
                // One that does not fit its type is reported already.
                if !is_new || !is_on(&served.whole) {
                    continue;
                }
                let Some(theirs) = target.served.get() else {
                    tracing::warn!(
                        "The relationship {label:?} of remote schema {:?} is not there while {:?} \
                         is not",
                        remote.name(),
                        target.name()
                    );
                    continue;
                };
                if let Err(reason) = relationship.call.bind(&theirs.whole) {
                    let e = RemoteSchemaError::Relationship {
                        remote: remote.name().to_string(),
                        relationship: label,
                        reason: format!("in remote schema {:?}, {reason}", target.name()),
                    };
                    if added.is_none() && !remote.config.optional {
                        return Err(e);
                    }
                    tracing::error!("{e}. It is left out");
                    continue;
                }
                for (role, part) in &theirs.parts {
                    let has_type = match served.parts.get(role) {
                        Some(part) => is_on(part),
                        None => remote.config.whole_in_scope(Some(role)),
                    };
                    if !has_type || !relationship.call.is_offered(part) {
                        continue;
                    }
                    if let Err(reason) = relationship.call.bind(part) {
                        remote.warn_withheld(role, &label, &reason);
                    }
                }
            }
        }
        Ok(())
    }
}

impl SchemaExtension for Remotes {
    fn name(&self) -> &str {
        &self.label
    }

    fn extend(&self, scope: Scope<'_>, schema: &mut SchemaExtender) -> Result<(), String> {
        // Settled before anything is added: a remote may answer at any moment,
        // and a relationship must not lead to one whose types are not here.
        let served: Vec<joined::Served> = self
            .all
            .iter()
            .filter_map(|remote| {
                let served = remote.served.get()?;
                let model = match remote.config.whole_in_scope(scope.role) {
                    true => &served.whole,
                    false => served.parts.get(scope.role?)?,
                };
                Some((Arc::clone(remote), Arc::clone(model)))
            })
            .collect();
        for (remote, model) in &served {
            types::extend(remote, model, &served, schema)?;
        }
        Ok(())
    }
}

impl Plugin for RemoteSchemas {
    fn name(&self) -> &'static str {
        "remote-schemas"
    }

    fn init<'a>(&'a self, ctx: &'a PluginContext) -> Init<'a> {
        self.deny_private(ctx.state.config.outbound_deny_private);
        Box::pin(async move { Ok(self.load().await?) })
    }

    fn background(&self, _ctx: PluginContext) -> Option<BackgroundTask> {
        if self.remotes.missing().is_empty() {
            return None;
        }
        let remotes = self.remotes.clone();
        Some(Box::pin(async move {
            RemoteSchemas::retry(remotes, RETRY).await;
            // The server warns of a background task that ends, as one that
            // should not have. This one has done what it was for.
            std::future::pending::<()>().await;
        }))
    }

    fn graphql(&self) -> Option<Arc<dyn SchemaExtension>> {
        Some(self.extension())
    }
}
