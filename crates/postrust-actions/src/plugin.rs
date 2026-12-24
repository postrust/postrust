//! The plugin a binary adds, and the fields it adds to a schema.

use crate::answer;
use crate::client::{self, Endpoint, Failure};
use crate::config::{Action, ActionKind, ConfigError, Resolved};
use crate::custom::{CustomType, FieldDef, Kind, Types};
use crate::headers;
use crate::payload::{self, Operation};
use indexmap::IndexSet;
use postrust_server::graphql::async_graphql::dynamic::{
    Enum, EnumItem, Field, FieldFuture, FieldValue, InputObject, InputValue, Object,
    ResolverContext, Scalar, Schema, Type, TypeRef,
};
use postrust_server::graphql::async_graphql::parser::types::{
    FragmentDefinition, Selection, SelectionSet,
};
use postrust_server::graphql::async_graphql::{
    Error, ErrorExtensionValues, Name, Positioned, QueryPathSegment,
};
use postrust_server::graphql::context::GraphQLContext;
use postrust_server::graphql::{RootField, SchemaExtender, SchemaExtension, Scope};
use postrust_server::plugin::Plugin;
use serde_json::{json, Value as Json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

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
struct Bound {
    config: Action,
    resolved: Resolved,
    endpoint: Endpoint,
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
pub struct Actions {
    all: Bindings,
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
        let types = Arc::new(Types::new(types)?);
        let mut seen = HashSet::new();
        let all = actions
            .into_iter()
            .map(|config| {
                let resolved = config.resolve(&types)?;
                if !seen.insert(config.name.clone()) {
                    return Err(ConfigError::DuplicateAction(config.name));
                }
                let endpoint = Endpoint {
                    client: client.clone(),
                    url: resolved.url.clone(),
                    headers: resolved.headers.clone(),
                    timeout: config.timeout,
                    max_bytes: config.max_response_bytes,
                };
                Ok(Arc::new(Bound {
                    config,
                    resolved,
                    endpoint,
                    types: Arc::clone(&types),
                }))
            })
            .collect::<Result<_, _>>()?;
        let all = Bindings { all, types };
        all.check().map_err(ConfigError::Schema)?;
        Ok(Actions { all })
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
            root.field(action.configure(field))
        });
        self.reached(&actions)
            .into_iter()
            .filter_map(|name| {
                let is_of_tables =
                    matches!(self.types.get(name)?.kind, Kind::Scalar { of_tables: true });
                match is_of_tables {
                    true => Some(Scalar::new(name).into()),
                    false => register(&self.types, name),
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
            match register(&self.types, name) {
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
            let field = RootField::new(
                action.config.name.clone(),
                action.resolved.output.clone(),
                move |ctx| resolve(Arc::clone(&bound), ctx),
            )
            .with(|field| action.configure(field));
            match action.config.kind {
                ActionKind::Query => schema.query_field(field),
                ActionKind::Mutation => schema.mutation_field(field),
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
}

fn input_value(name: &str, def: &FieldDef) -> InputValue {
    described!(InputValue::new(name, def.ty.clone()), &def.description)
}

/// The type called `name` as async-graphql has it. `None` for one that the
/// schema has already.
fn register(types: &Arc<Types>, name: &str) -> Option<Type> {
    let def = types.get(name)?;
    Some(match &def.kind {
        Kind::Scalar { of_tables: true } => return None,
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
        Kind::Object(fields) => fields
            .iter()
            .fold(
                described!(Object::new(name), &def.description),
                |ty, (name, def)| ty.field(object_field(types, name, def)),
            )
            .into(),
    })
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
        // Asked in each request, because one schema may answer callers who
        // may not.
        let caller = ctx
            .data_opt::<GraphQLContext>()
            .filter(|caller| action.config.allows(caller.hasura_role.as_deref()))
            .ok_or_else(|| {
                let message = format!("action {name:?} is not open to this role");
                error("access-denied", &ctx, message)
            })?;

        let env = ctx.query_env;
        let key = ctx.item.node.response_key().node.as_str();
        if action.config.kind == ActionKind::Mutation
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
        let payload = json!({
            "action": {"name": name},
            "input": input,
            "session_variables": payload::session(caller),
            "request_query": payload::query(&operation),
        });
        let mut outgoing = action.endpoint.headers.clone();
        if action.config.client_headers {
            outgoing = headers::with_clients(&outgoing, &action.config.ignored_headers, caller)
                .map_err(refused)?;
        }

        let answered = action.endpoint.call(&payload, outgoing).await;
        let value = answered.map_err(|failure| failed(name, failure, &ctx))?;
        let output = &action.resolved.output;
        answer::check(&action.types, output, &value).map_err(|e| {
            tracing::warn!("Action {name:?} was answered against its type {output}: {e}");
            let message = format!("action {name:?} was answered against its output type: {e}");
            error("unexpected", &ctx, message)
        })?;
        // Copied once here, to be owned by the value it becomes. Everything
        // below borrows from it.
        Ok(answer::convert(&action.types, output, &value, &|object| {
            FieldValue::owned_any(object.clone())
        }))
    })
}

/// The error for a call that gave no answer.
fn failed(name: &str, failure: Failure, ctx: &ResolverContext<'_>) -> Error {
    let Failure::Refused {
        message,
        extensions,
    } = failure
    else {
        tracing::warn!("Action {name:?}: {failure}: {}", failure.detail());
        return error("unexpected", ctx, format!("action {name:?}: {failure}"));
    };
    // The handler's own words, for whoever sent the query. Its extensions are
    // laid over this server's: it may have a path of its own to report.
    let mut error = error("unexpected", ctx, message);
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
