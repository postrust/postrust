//! The plugin a binary adds, and the fields it adds to a schema.

use crate::answer;
use crate::client::{self, Direction, Endpoint, Failure};
use crate::config::{Action, ActionKind, ConfigError, Resolved};
use crate::custom::TableRelationship;
use crate::custom::{CustomType, FieldDef, Kind, Types, RESULT_ID};
use crate::headers;
use crate::log;
use crate::metrics::{self, Call, Outcome};
use crate::payload::{self, Operation};
use crate::preflight;
use crate::worker;
use indexmap::IndexSet;
use postrust_server::graphql::async_graphql::dynamic::{
    Enum, EnumItem, Field, FieldFuture, FieldValue, InputObject, InputValue, Object,
    ResolverContext, Scalar, Schema, SubscriptionFieldFuture, Type, TypeRef,
};
use postrust_server::graphql::async_graphql::futures_util::stream;
use postrust_server::graphql::async_graphql::parser::types::{
    FragmentDefinition, Selection, SelectionSet,
};
use postrust_server::graphql::async_graphql::{
    Error, ErrorExtensionValues, Name, Positioned, QueryPathSegment,
};
use postrust_server::graphql::context::GraphQLContext;
use postrust_server::graphql::{
    RootField, Rows, RowsKey, SchemaExtender, SchemaExtension, Scope, SubscriptionRootField,
};
use postrust_server::plugin::{BackgroundTask, Init, Plugin, PluginContext};
use reqwest::header::{HeaderMap, HeaderValue, SET_COOKIE};
use serde_json::{json, Map, Value as Json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

/// `$item`, with a description where there is one. A macro because the
/// builders share the method and no trait.
macro_rules! described {
    ($item:expr, $description:expr) => {{
        let item = $item;
        match $description {
            Some(text) => item.description(text.clone()),
            None => item,
        }
    }};
}

/// One action, checked: how it is configured and where its handler is.
pub(crate) struct Bound {
    pub(crate) config: Action,
    resolved: Resolved,
    pub(crate) endpoint: Endpoint,
    types: Arc<Types>,
}

/// Actions, as a [`Plugin`].
///
/// ```no_run
/// # async fn run() -> anyhow::Result<()> {
/// use postrust_actions::{Action, Actions, ObjectType};
/// use postrust_server::{Builder, Host};
///
/// let config = postrust_core::AppConfig::try_from_env()?;
/// let actions = Actions::new(
///     [Action::mutation("login", "https://auth.example.com/login")
///         .argument("email", "String!")
///         .argument("password", "String!")
///         .returns("Session!")
///         .roles(["anonymous"])],
///     [ObjectType::new("Session").field("token", "String!").into()],
/// )?;
/// let app = Builder::new(config, Host::SERVER)
///     .plugin(actions)
///     .build()
///     .await?;
/// # let _ = app;
/// # Ok(())
/// # }
/// ```
///
/// # Who may use an action
///
/// An administrator, and the roles given to [`Action::roles`]. Another role's
/// schema has neither the field nor the types only such fields name.
///
/// On a server **with no permission document** everybody is answered from one
/// schema, so everybody can *see* every action there. Using one still takes a
/// caller the server knows as an administrator or as one of the roles given:
/// anyone else is refused before the handler is called.
///
/// # Asynchronous actions
///
/// With one or more of them the application is not built on a host that runs
/// no background work, nor when the table of [`crate::sql`] is not in the
/// database or the server's role may not use it; the error names the SQL to
/// apply. Synchronous actions need neither.
pub struct Actions {
    all: Bindings,
    keep: Option<Duration>,
}

impl Actions {
    /// Serve these actions, whose arguments and answers may be of these types.
    ///
    /// Fails on anything that is not configured correctly, on two of one name,
    /// and on an environment variable that is not set. Nothing is sent.
    pub fn new(
        actions: impl IntoIterator<Item = Action>,
        types: impl IntoIterator<Item = CustomType>,
    ) -> Result<Self, ConfigError> {
        let client = client::http_client()?;
        let mut types = Types::new(types)?;
        let mut seen = HashSet::new();
        let resolved = actions
            .into_iter()
            .map(|config| {
                let resolved = config.resolve(&types)?;
                match seen.insert(config.name.clone()) {
                    true => Ok((config, resolved)),
                    false => Err(ConfigError::DuplicateAction(config.name)),
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        // After every action was read, so that none can name one of these as
        // a type of its own.
        for (config, resolved) in &resolved {
            if config.kind == ActionKind::Asynchronous {
                types.add_result(&config.name, &resolved.output)?;
            }
        }
        let types = Arc::new(types);
        let all = resolved
            .into_iter()
            .map(|(config, mut resolved)| {
                let endpoint = Endpoint {
                    client: client.clone(),
                    url: resolved.url.clone(),
                    base_url: resolved.base_url.clone(),
                    request: resolved.request.take(),
                    response: resolved.response.take(),
                    headers: resolved.headers.clone(),
                    timeout: config.timeout,
                    max_bytes: config.max_response_bytes,
                };
                Arc::new(Bound {
                    config,
                    resolved,
                    endpoint,
                    types: Arc::clone(&types),
                })
            })
            .collect();
        let all = Bindings { all, types };
        all.check().map_err(ConfigError::Schema)?;
        Ok(Actions { all, keep: None })
    }

    /// Delete the result of an asynchronous action, with its input and the
    /// session it was called with, once it was settled this long ago, whether
    /// or not anybody read it. Looked for every ten minutes, in small batches.
    ///
    /// Without this nothing is deleted and the table grows with every call, as
    /// in Hasura. Only results of this plugin's actions are deleted, and none
    /// of a call still to be made.
    ///
    /// The server's role needs
    /// [`grant_retention_sql`](crate::sql::grant_retention_sql).
    pub fn keep_results_for(mut self, keep: Duration) -> Self {
        self.keep = Some(keep);
        self
    }

    /// Whether to refuse handlers at addresses that are not public, and an
    /// error if one's URL is such an address. A name is looked up at each
    /// call, and what a transform makes of the URL is checked then.
    pub(crate) fn deny_private(&self, deny: bool) -> Result<(), String> {
        for action in self.all.all.iter() {
            let Endpoint { client, url, .. } = &action.endpoint;
            client.deny_private(deny);
            client
                .check(url)
                .map_err(|e| format!("action {:?}: {e}", action.config.name))?;
        }
        Ok(())
    }

    fn asynchronous(&self) -> Vec<Arc<Bound>> {
        let all = self.all.all.iter();
        all.filter(|action| action.config.kind == ActionKind::Asynchronous)
            .cloned()
            .collect()
    }

    pub(crate) fn extension(&self) -> Arc<dyn SchemaExtension> {
        Arc::new(self.all.clone())
    }
}

impl Plugin for Actions {
    fn name(&self) -> &'static str {
        "actions"
    }

    fn graphql(&self) -> Option<Arc<dyn SchemaExtension>> {
        Some(self.extension())
    }

    /// Without a worker an asynchronous action is only ever written down.
    fn requires_background(&self) -> bool {
        !self.asynchronous().is_empty()
    }

    fn init<'a>(&'a self, ctx: &'a PluginContext) -> Init<'a> {
        // Here and not in `new`, which may well run before there is a meter.
        // Also on a host that runs no background work.
        metrics::start();
        let deny = ctx.state.config.outbound_deny_private;
        Box::pin(async move {
            self.deny_private(deny).map_err(anyhow::Error::msg)?;
            match self.asynchronous().is_empty() {
                true => Ok(()),
                false => preflight::check(&ctx.state.pool, self.keep.is_some()).await,
            }
        })
    }

    fn background(&self, ctx: PluginContext) -> Option<BackgroundTask> {
        let actions = self.asynchronous();
        (!actions.is_empty()).then(|| -> BackgroundTask {
            Box::pin(worker::run(ctx.state.pool.clone(), actions, self.keep))
        })
    }
}

#[derive(Clone)]
struct Bindings {
    all: Arc<[Arc<Bound>]>,
    types: Arc<Types>,
}

impl Bindings {
    /// The names of the types that `actions` name, and that those lead to.
    fn reached<'a>(&'a self, actions: &[&Arc<Bound>]) -> IndexSet<&'a str> {
        let mut found = IndexSet::new();
        for action in actions {
            let named = action.resolved.arguments.values().map(|def| &def.ty);
            for ty in named.chain([&action.resolved.output]) {
                self.types.reach(ty.type_name(), &mut found);
            }
            // Of its own name, and leads to the rest.
            if action.config.kind == ActionKind::Asynchronous {
                self.types.reach(&action.config.name, &mut found);
            }
        }
        found
    }

    /// Build a schema of these actions and nothing else, so that one
    /// async-graphql will not have is found here rather than by a role's whole
    /// schema failing to build.
    fn check(&self) -> Result<(), String> {
        // Names no field or type here can have: they are not GraphQL's.
        const ROOT: &str = "query root";
        let root = Object::new(ROOT).field(Field::new("no actions", TypeRef::named("Int"), |_| {
            FieldFuture::Value(None)
        }));
        let actions: Vec<_> = self.all.iter().collect();
        let root = actions.iter().fold(root, |root, action| {
            let ty = action.resolved.output.clone();
            let field = Field::new(action.config.name.clone(), ty, |_| FieldFuture::Value(None));
            let root = root.field(action.configure(field));
            match action.config.kind {
                ActionKind::Asynchronous => {
                    let name = format!("result of {}", action.config.name);
                    let ty = TypeRef::named(action.config.name.clone());
                    root.field(Field::new(name, ty, |_| FieldFuture::Value(None)))
                }
                _ => root,
            }
        });
        self.reached(&actions)
            .into_iter()
            .filter_map(|name| {
                let is_of_tables =
                    matches!(self.types.get(name)?.kind, Kind::Scalar { of_tables: true });
                match is_of_tables {
                    true => Some(Scalar::new(name).into()),
                    // Without its relationships: this schema has no tables.
                    false => register(&self.types, name, &|_| Ok(None)).ok().flatten(),
                }
            })
            .fold(Schema::build(ROOT, None, None), |builder, ty| {
                builder.register(ty)
            })
            .register(root)
            .finish()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

impl SchemaExtension for Bindings {
    // The server puts this in front of a clash it finds, and is the only one
    // to find a clash with a table. So it says what to do.
    fn name(&self) -> &str {
        "actions (a scalar the tables have already is named with `ScalarType::of_tables`)"
    }

    fn extend(&self, scope: Scope<'_>, schema: &mut SchemaExtender) -> Result<(), String> {
        let open: Vec<_> = self
            .all
            .iter()
            .filter(|action| action.config.in_scope(scope.role))
            .collect();
        for name in self.reached(&open) {
            let related = |relationship: &TableRelationship| related(schema, relationship);
            let registered = register(&self.types, name, &related)
                .map_err(|e| format!("the type {name:?}: {e}"))?;
            match registered {
                Some(ty) => {
                    schema.register(ty);
                }
                // One the tables may have: there for a role only when a
                // column it may read is of the type, so added where it is not.
                None if self.types.get(name).is_some() => {
                    schema.scalar(name);
                }
                None => {}
            }
        }
        for action in open {
            let bound = Arc::clone(action);
            let ty = match action.config.kind {
                ActionKind::Asynchronous => TypeRef::named_nn(RESULT_ID),
                _ => action.resolved.output.clone(),
            };
            let field = RootField::new(action.config.name.clone(), ty, move |ctx| {
                resolve(Arc::clone(&bound), ctx)
            })
            .with(|field| action.configure(field));
            match action.config.kind {
                ActionKind::Query => schema.query_field(field),
                ActionKind::Mutation => schema.mutation_field(field),
                ActionKind::Asynchronous => {
                    let bound = Arc::clone(action);
                    let result = RootField::new(
                        action.config.name.clone(),
                        TypeRef::named(action.config.name.clone()),
                        move |ctx| result(Arc::clone(&bound), ctx),
                    );
                    let id = InputValue::new("id", TypeRef::named_nn(RESULT_ID))
                        .description("the unique id of an action");
                    let bound = Arc::clone(action);
                    let watched = SubscriptionRootField::new(
                        action.config.name.clone(),
                        TypeRef::named(action.config.name.clone()),
                        move |ctx| watch(Arc::clone(&bound), ctx),
                    );
                    let watched_id = InputValue::new("id", TypeRef::named_nn(RESULT_ID))
                        .description("the unique id of an action");
                    schema
                        .mutation_field(field)
                        .query_field(
                            result.with(|field| {
                                described!(field, &action.config.comment).argument(id)
                            }),
                        )
                        .subscription_field(watched.with(|field| {
                            let field = field.argument(watched_id);
                            match &action.config.comment {
                                Some(comment) => field.description(comment),
                                None => field,
                            }
                        }))
                }
            };
        }
        Ok(())
    }
}

impl Bound {
    fn configure(&self, field: Field) -> Field {
        self.resolved.arguments.iter().fold(
            described!(field, &self.config.comment),
            |field, (name, def)| field.argument(input_value(name, def)),
        )
    }

    /// Ask the handler, and check its answer. What cannot be told to the
    /// client goes to the log here.
    pub(crate) async fn ask(
        &self,
        payload: &Json,
        headers: HeaderMap,
    ) -> Result<(Json, Vec<HeaderValue>), Refusal> {
        let name = self.config.name.as_str();
        let call = Call::start(&self.config);
        let message = match self.endpoint.call(payload, headers).await {
            Ok((value, cookies)) => {
                let output = &self.resolved.output;
                let Err(e) = answer::check(&self.types, output, &value) else {
                    call.end(Outcome::Ok);
                    return Ok((value, cookies));
                };
                call.end(Outcome::BadAnswer);
                tracing::warn!("Action {name:?} was answered against its type {output}: {e}");
                format!("action {name:?} was answered against its output type: {e}")
            }
            // The handler's own words, for whoever sent the query.
            Err(Failure::Refused {
                message,
                extensions,
            }) => {
                call.end(Outcome::Refused);
                return Err(Refusal {
                    message,
                    extensions: Some(extensions),
                });
            }
            Err(failure) => {
                match failure {
                    Failure::Transform(Direction::Request, _) => call.not_sent(),
                    _ => call.end(failure.outcome()),
                }
                tracing::warn!("Action {name:?}: {failure}: {}", failure.detail());
                format!("action {name:?}: {failure}")
            }
        };
        Err(Refusal {
            message,
            extensions: None,
        })
    }

    /// Who is asking, if they may use the action. Asked in each request,
    /// because one schema may answer callers who may not.
    fn caller<'a>(&self, ctx: &ResolverContext<'a>) -> Result<&'a GraphQLContext, Error> {
        ctx.data_opt::<GraphQLContext>()
            .filter(|caller| self.config.allows(caller.hasura_role.as_deref()))
            .ok_or_else(|| {
                let message = format!("action {:?} is not open to this role", self.config.name);
                error("access-denied", ctx, message)
            })
    }
}

/// Why there is no answer, as the client may be told.
pub(crate) struct Refusal {
    pub(crate) message: String,
    /// The handler's own, where the refusal is.
    pub(crate) extensions: Option<Map<String, Json>>,
}

/// An error as an asynchronous action's `errors` has it: in Hasura's shape,
/// which is not the one errors have in a response.
///
/// Hasura drops the handler's `extensions`, a code among them. They were
/// written for the client, so the code is used and any others are added.
pub(crate) fn stored_error(message: &str, extensions: Option<&Map<String, Json>>) -> Json {
    let code = extensions
        .and_then(|extensions| extensions.get("code"))
        .and_then(Json::as_str)
        .unwrap_or("unexpected");
    let mut error = json!({"error": message, "path": "$", "code": code});
    if let Some(all) = extensions.filter(|all| all.keys().any(|key| key != "code")) {
        error["extensions"] = json!(all);
    }
    error
}

fn input_value(name: &str, def: &FieldDef) -> InputValue {
    described!(InputValue::new(name, def.ty.clone()), &def.description)
}

/// The type called `name` as async-graphql has it. `None` for one that the
/// schema has already.
/// The field of a relationship to a table, in the schema being built: `None`
/// where whoever that schema is for may not read the rows.
fn related(
    schema: &SchemaExtender,
    relationship: &TableRelationship,
) -> Result<Option<Field>, String> {
    let fields: Vec<String> = relationship
        .on
        .iter()
        .map(|(field, _)| field.clone())
        .collect();
    let columns: Vec<String> = relationship
        .on
        .iter()
        .map(|(_, column)| column.clone())
        .collect();
    // What the handler answered for the fields joined on, whether or not the
    // query selected them.
    let key: RowsKey = Arc::new(move |ctx| {
        Ok(ctx.parent_value.downcast_ref::<Json>().map(|parent| {
            fields
                .iter()
                .map(|field| parent.get(field).cloned().unwrap_or(Json::Null))
                .collect()
        }))
    });
    let rows = match relationship.many {
        true => Rows::Many,
        false => Rows::One,
    };
    schema.rows_field(
        &relationship.schema,
        &relationship.table,
        &relationship.name,
        rows,
        &columns,
        key,
    )
}

fn register(
    types: &Arc<Types>,
    name: &str,
    related: &dyn Fn(&TableRelationship) -> Result<Option<Field>, String>,
) -> Result<Option<Type>, String> {
    let Some(def) = types.get(name) else {
        return Ok(None);
    };
    Ok(Some(match &def.kind {
        Kind::Scalar { of_tables: true } => return Ok(None),
        Kind::Scalar { of_tables: false } => described!(Scalar::new(name), &def.description).into(),
        Kind::Enum(values) => values
            .values()
            .fold(
                described!(Enum::new(name), &def.description),
                |ty, value| {
                    let item = described!(EnumItem::new(&value.name), &value.description);
                    ty.item(match value.is_deprecated {
                        true => item.deprecation(None),
                        false => item,
                    })
                },
            )
            .into(),
        Kind::Input(fields) => fields
            .iter()
            .fold(
                described!(InputObject::new(name), &def.description),
                |ty, (name, def)| ty.field(input_value(name, def)),
            )
            .into(),
        Kind::Object(fields) => {
            let mut object = fields.iter().fold(
                described!(Object::new(name), &def.description),
                |ty, (name, def)| ty.field(object_field(types, name, def)),
            );
            for relationship in &def.relationships {
                if let Some(field) = related(relationship)? {
                    object = object.field(field);
                }
            }
            object.into()
        }
    }))
}

/// A field below an action's: its value is already in what the handler
/// answered, which was checked when it came.
fn object_field(types: &Arc<Types>, name: &str, def: &FieldDef) -> Field {
    let (types, key, ty) = (Arc::clone(types), name.to_string(), def.ty.clone());
    let field = Field::new(name, def.ty.clone(), move |ctx| {
        let value = ctx
            .parent_value
            .downcast_ref::<Json>()
            .and_then(|parent| parent.get(&key));
        FieldFuture::Value(value.and_then(|value| {
            answer::convert(&types, &ty, value, &|object| {
                FieldValue::borrowed_any(object)
            })
        }))
    });
    described!(field, &def.description)
}

/// Answer an action's field.
fn resolve<'a>(action: Arc<Bound>, ctx: ResolverContext<'a>) -> FieldFuture<'a> {
    FieldFuture::new(async move {
        let name = action.config.name.as_str();
        let caller = action.caller(&ctx)?;

        let env = ctx.query_env;
        let key = ctx.item.node.response_key().node.as_str();
        if action.config.kind != ActionKind::Query
            && times_selected(&env.operation.node.selection_set.node, &env.fragments, key) > 1
        {
            return Err(error(
                "validation-failed",
                &ctx,
                format!(
                    "{key:?} is selected more than once, and would be run once for each; \
                     select it once, or give each its own alias"
                ),
            ));
        }

        let refused = |e: String| error("validation-failed", &ctx, format!("action {name:?}: {e}"));
        let operation = Operation {
            name: env.operation_name.as_deref(),
            definition: &env.operation.node,
            fragments: &env.fragments,
            variables: &env.variables,
        };
        let input = payload::input(&action.types, &action.resolved, &operation, &ctx.item.node)
            .map_err(refused)?;
        let session = payload::session(caller);
        let configured = &action.endpoint.headers;
        let ignored = &action.config.ignored_headers;
        if action.config.kind == ActionKind::Asynchronous {
            // Only what the handler will be sent is stored. Hasura stores
            // every header of the request, the admin secret among them.
            let stored: Vec<_> = match action.config.client_headers {
                false => Vec::new(),
                true => headers::passed_on(configured, ignored, &caller.client_headers)
                    .map_err(refused)?
                    .iter()
                    .filter(|(name, _)| action.endpoint.keeps(name))
                    .map(|(name, value)| {
                        let value = String::from_utf8_lossy(value.as_bytes());
                        (name.to_string(), value.into_owned())
                    })
                    .collect(),
            };
            let id = log::enqueue(caller, name, &input, &stored, &session)
                .await
                .map_err(|e| {
                    tracing::error!("Action {name:?} could not be queued: {e}");
                    let message = format!("action {name:?} could not be queued");
                    error("unexpected", &ctx, message)
                })?;
            return Ok(Some(FieldValue::value(id.to_string())));
        }
        let payload = json!({
            "action": {"name": name},
            "input": input,
            "session_variables": session,
            "request_query": payload::query(&operation),
        });
        let outgoing = match action.config.client_headers {
            false => configured.clone(),
            true => headers::with_clients(configured, ignored, &caller.client_headers)
                .map_err(refused)?,
        };

        let answered = action.ask(&payload, outgoing).await;
        let (value, cookies) = answered.map_err(|refusal| failed(refusal, &ctx))?;
        // The handler's cookies are the client's, as in Hasura. Over a
        // WebSocket there is no response to carry them, and they are dropped.
        for cookie in cookies {
            ctx.ctx.append_http_header(SET_COOKIE, cookie);
        }
        let output = &action.resolved.output;
        // Copied once here, to be owned by the value it becomes. Everything
        // below borrows from it.
        Ok(answer::convert(&action.types, output, &value, &|object| {
            FieldValue::owned_any(object.clone())
        }))
    })
}

/// Answer the query field of an asynchronous action: what became of one call.
fn result<'a>(action: Arc<Bound>, ctx: ResolverContext<'a>) -> FieldFuture<'a> {
    FieldFuture::new(async move {
        let name = action.config.name.as_str();
        let caller = action.caller(&ctx)?;
        let id = ctx.args.try_get("id")?;
        let id = id.string().ok().and_then(|id| id.parse().ok());
        let id = id.ok_or_else(|| {
            let message = "the argument \"id\" is not a uuid".to_string();
            error("validation-failed", &ctx, message)
        })?;
        let is_admin = caller.hasura_role.as_deref() == Some(postrust_auth::hasura::ADMIN_ROLE);
        let session = (!is_admin).then(|| payload::session(caller));
        let unreadable = |e: String| {
            tracing::error!("The result of action {name:?} could not be read: {e}");
            let message = format!("the result of action {name:?} could not be read");
            error("unexpected", &ctx, message)
        };
        let found = log::read(&caller.pool, name, id, session.as_ref())
            .await
            .map_err(unreadable)?;
        let Some(found) = found else {
            return Ok(None);
        };
        // It was checked when it came, and the type may have changed since.
        answer::check(&action.types, &TypeRef::named(name), &found).map_err(unreadable)?;
        Ok(Some(FieldValue::owned_any(found)))
    })
}

/// How often a subscription looks for what became of a call. The worker's
/// own interval: looking more often would find nothing sooner.
const WATCH_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

/// Answer the subscription field of an asynchronous action: what became of
/// one call, now and each time that changes.
///
/// Who may read a call is decided as for the query field, at every look. A
/// call that is not this caller's to read ends the stream without an answer,
/// as one that never was does. Once a call is settled the last answer stands
/// and the database is not asked again.
fn watch<'a>(action: Arc<Bound>, ctx: ResolverContext<'a>) -> SubscriptionFieldFuture<'a> {
    SubscriptionFieldFuture::new(async move {
        let name = action.config.name.clone();
        let caller = action.caller(&ctx)?;
        let id = ctx.args.try_get("id")?;
        let id: Option<uuid::Uuid> = id.string().ok().and_then(|id| id.parse().ok());
        let id = id.ok_or_else(|| {
            let message = "the argument \"id\" is not a uuid".to_string();
            error("validation-failed", &ctx, message)
        })?;
        let is_admin = caller.hasura_role.as_deref() == Some(postrust_auth::hasura::ADMIN_ROLE);
        let session = (!is_admin).then(|| payload::session(caller));
        let pool = caller.pool.clone();
        // Made while the place in the query is known; why goes to the log.
        let message = format!("the result of action {name:?} could not be read");
        let unreadable = error("unexpected", &ctx, message);

        struct Watch {
            looked: bool,
            done: bool,
            last: Option<Json>,
        }
        let watch = Watch {
            looked: false,
            done: false,
            last: None,
        };
        Ok(stream::unfold(watch, move |mut watch| {
            let (action, pool, name) = (Arc::clone(&action), pool.clone(), name.clone());
            let (session, unreadable) = (session.clone(), unreadable.clone());
            async move {
                loop {
                    if watch.done {
                        // Open for as long as the client keeps it, as a live
                        // query is, with nothing left to look for.
                        return std::future::pending().await;
                    }
                    if watch.looked {
                        tokio::time::sleep(WATCH_EVERY).await;
                    }
                    watch.looked = true;
                    let found = log::read(&pool, &name, id, session.as_ref())
                        .await
                        .and_then(|found| match &found {
                            Some(call) => {
                                answer::check(&action.types, &TypeRef::named(&name), call)
                                    .map(|()| found)
                            }
                            None => Ok(found),
                        });
                    let found = match found {
                        Ok(found) => found,
                        Err(e) => {
                            tracing::error!("The result of action {name:?} could not be read: {e}");
                            watch.done = true;
                            return Some((Err(unreadable), watch));
                        }
                    };
                    // Not a call this caller may read, or not a call at all:
                    // the stream ends having said nothing, the same for
                    // both. A stream cannot say null for an object.
                    let call = found?;
                    watch.done = !call["output"].is_null() || !call["errors"].is_null();
                    if watch.last.as_ref() != Some(&call) {
                        watch.last = Some(call.clone());
                        return Some((Ok(FieldValue::owned_any(call)), watch));
                    }
                }
            }
        }))
    })
}

/// The error for a call that gave no answer.
fn failed(refusal: Refusal, ctx: &ResolverContext<'_>) -> Error {
    let mut error = error("unexpected", ctx, refusal.message);
    let Some(extensions) = refusal.extensions else {
        return error;
    };
    // Laid over this server's: the handler may have a path of its own to
    // report.
    let all = error.extensions.get_or_insert_with(Default::default);
    for (key, value) in &extensions {
        all.set(key, payload::from_json(value));
    }
    // Last, so that it is not the handler's to take away.
    all.set(postrust_server::graphql::hasura::EXTENSIONS_VERBATIM, true);
    error
}

/// An error on the field being resolved.
fn error(code: &'static str, ctx: &ResolverContext<'_>, message: String) -> Error {
    // Hasura's spelling of the path, which the server's envelope passes on: a
    // step for each field, and none for a place in a list.
    let mut fields = Vec::new();
    let mut node = ctx.path_node.as_ref();
    while let Some(at) = node {
        if let QueryPathSegment::Name(name) = at.segment {
            fields.push(name);
        }
        node = at.parent;
    }
    let path = fields.iter().rev().fold("$".to_string(), |path, field| {
        format!("{path}.selectionSet.{field}")
    });
    let mut extensions = ErrorExtensionValues::default();
    extensions.set("code", code);
    extensions.set("path", path);
    let mut error = Error::new(message);
    error.extensions = Some(extensions);
    error
}

/// How many times a selection set gives the answer `key`, up to two.
///
/// GraphQL merges fields of one name and runs them once. async-graphql runs
/// each, which for a mutation would do the thing twice.
fn times_selected(
    set: &SelectionSet,
    fragments: &HashMap<Name, Positioned<FragmentDefinition>>,
    key: &str,
) -> usize {
    let mut times = 0;
    for selection in &set.items {
        times += match &selection.node {
            Selection::Field(field) => usize::from(field.node.response_key().node == *key),
            Selection::InlineFragment(fragment) => {
                times_selected(&fragment.node.selection_set.node, fragments, key)
            }
            Selection::FragmentSpread(spread) => {
                match fragments.get(&spread.node.fragment_name.node) {
                    Some(fragment) => {
                        times_selected(&fragment.node.selection_set.node, fragments, key)
                    }
                    None => 0,
                }
            }
        };
        if times > 1 {
            break;
        }
    }
    times
}
