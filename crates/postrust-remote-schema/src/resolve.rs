//! Answering a remote's fields: one request for each root field, and the
//! fields below it read from what came back.

use crate::client::Failure;
use crate::document::{self, Operation, TYPENAME_KEY};
use crate::headers;
use crate::introspection::{Kind, Model};
use crate::lookup::{self, Outcome};
use crate::plugin::Remote;
use crate::relationship::Bound;
use postrust_server::graphql::async_graphql::dynamic::{
    FieldFuture, FieldValue, ResolverContext, TypeRef,
};
use postrust_server::graphql::async_graphql::parser::types::{
    FragmentDefinition, OperationType, Selection, SelectionSet,
};
use postrust_server::graphql::async_graphql::{
    Error, ErrorExtensionValues, Name, Positioned, QueryPathSegment, ServerError,
    Value as ConstValue,
};
use postrust_server::graphql::context::GraphQLContext;
use serde_json::Value as Json;
use std::collections::HashMap;
use std::sync::Arc;

/// Resolve a root field: `ty` is its type by the remote's names, and `None`
/// for the namespace.
pub(crate) fn root<'a>(
    remote: Arc<Remote>,
    model: Arc<Model>,
    operation: OperationType,
    ty: Option<TypeRef>,
    ctx: ResolverContext<'a>,
) -> FieldFuture<'a> {
    FieldFuture::new(async move {
        let key = ctx.item.node.response_key().node.as_str();
        let error = |code, message: String| error(code, &ctx, message);

        let caller = ctx.data_opt::<GraphQLContext>();
        permitted(&remote, &model, caller).map_err(|e| error("access-denied", e))?;

        let env = ctx.query_env;
        if operation == OperationType::Mutation
            && times_selected(&env.operation.node.selection_set.node, &env.fragments, key) > 1
        {
            return Err(error(
                "validation-failed",
                format!(
                    "{key:?} is selected more than once, and would be run once for each; \
                     select it once, or give each its own alias"
                ),
            ));
        }

        let given = Operation {
            ty: operation,
            fragments: &env.fragments,
            definitions: &env.operation.node.variable_definitions,
            variables: &env.variables,
            session: caller.map_or(Json::Null, GraphQLContext::hasura_session),
        };
        let refused = |e: String| {
            error(
                "validation-failed",
                format!("remote schema {:?}: {e}", remote.name()),
            )
        };
        let outgoing = document::outgoing(&model, &given, &ctx.item.node, ty.is_none())
            .map_err(|e| refused(e.to_string()))?;
        let headers = headers::outgoing(&remote.config, remote.endpoint.headers(), caller)
            .map_err(refused)?;

        let answered = remote
            .endpoint
            .execute(&outgoing.query, outgoing.variables, headers)
            .await;
        let mut data = match answered {
            Ok(data) => data,
            // The remote's own errors, as they are: they are about the
            // client's query, and were written for whoever sent it.
            Err(Failure::Errors(messages)) => {
                let mut errors = messages
                    .into_iter()
                    .map(|message| error("remote-schema-error", message));
                let first = errors.next();
                for other in errors {
                    add_error(&ctx, other);
                }
                return Err(first.unwrap_or_else(|| Error::new("the remote schema failed")));
            }
            Err(failure) => {
                tracing::warn!(
                    "Remote schema {:?} {failure} {}",
                    remote.name(),
                    failure.detail()
                );
                return Err(error(
                    "remote-schema-error",
                    format!("remote schema {:?} {failure}", remote.name()),
                ));
            }
        };

        let Some(ty) = ty else {
            return Ok(Some(FieldValue::owned_any(Json::Object(data))));
        };
        let value = data.remove(key).ok_or_else(|| "is missing".to_string());
        value
            .and_then(|value| {
                // Copied once here, to be owned by the value it becomes.
                // Everything below borrows from it.
                convert(&model, &ty, &value, &|object| {
                    FieldValue::owned_any(object.clone())
                })
            })
            .map_err(|e| error("remote-schema-error", unusable(&remote, key, &e)))
    })
}

/// Whether the caller may use the remote's fields as `model` has them: asked in
/// each request, because one schema may answer callers who may not.
fn permitted(
    remote: &Remote,
    model: &Model,
    caller: Option<&GraphQLContext>,
) -> Result<(), String> {
    let role = caller.and_then(|caller| caller.hasura_role.as_deref());
    if remote.config.allows(role, model.role.as_deref()) {
        return Ok(());
    }
    let mut message = format!("remote schema {:?} is not open to this role", remote.name());
    if role.is_some_and(|role| remote.config.has_part(role)) {
        message.push_str(
            " here: it may use a part of it, which takes a permission document that names the \
             role",
        );
    }
    Err(message)
}

/// Resolve a relationship for one row of a table, whose columns are `row`, or
/// for one object of a remote and those of its fields.
///
/// `remote` is the one that answers it. What it is sent is what a query of the
/// caller's own to it would be, and nothing of wherever the row is from.
pub(crate) fn related<'a>(
    remote: Arc<Remote>,
    model: Arc<Model>,
    bound: Arc<Bound>,
    row: Vec<(String, Json)>,
    ctx: ResolverContext<'a>,
) -> FieldFuture<'a> {
    FieldFuture::new(async move {
        let key = ctx.item.node.response_key().node.as_str();
        let error = |code, message: String| error(code, &ctx, message);
        let refused = |e: String| {
            error(
                "validation-failed",
                format!("remote schema {:?}: {e}", remote.name()),
            )
        };

        let caller = ctx.data_opt::<GraphQLContext>();
        permitted(&remote, &model, caller).map_err(|e| error("access-denied", e))?;
        let Some(arguments) = bound.values(&model, &row).map_err(refused)? else {
            return Ok(None);
        };

        let env = ctx.query_env;
        let given = Operation {
            // Under a mutation or a subscription as well.
            ty: OperationType::Query,
            fragments: &env.fragments,
            definitions: &env.operation.node.variable_definitions,
            variables: &env.variables,
            session: caller.map_or(Json::Null, GraphQLContext::hasura_session),
        };
        let lookup = document::lookup(&model, &given, &ctx.item.node, &bound).map_err(refused)?;
        let (outcomes, at) = lookup::ask(&remote, caller, lookup, arguments)
            .await
            .map_err(refused)?;
        match outcomes.get(at) {
            Some(Outcome::Found(value)) => convert(&model, &bound.ty, value, &|object| {
                FieldValue::owned_any(object.clone())
            })
            .map_err(|e| error("remote-schema-error", unusable(&remote, key, &e))),
            // Added rather than returned: an error that is returned ends the
            // other rows too, before they have said what is wrong with them.
            Some(Outcome::Refused(messages)) => {
                for message in messages {
                    add_error(&ctx, error("remote-schema-error", message.clone()));
                }
                Ok(None)
            }
            // This one is every row's, and once is enough.
            Some(Outcome::Failed(failure)) => Err(error(
                "remote-schema-error",
                format!("remote schema {:?} {failure}", remote.name()),
            )),
            None => Err(error(
                "remote-schema-error",
                unusable(&remote, key, "is missing"),
            )),
        }
    })
}

/// Report an error beside whatever the resolver answers.
fn add_error(ctx: &ResolverContext<'_>, error: Error) {
    let mut server_error = ServerError::new(error.message, Some(ctx.item.pos));
    server_error.extensions = error.extensions;
    ctx.add_error(server_error);
}

/// Resolve a field below a root, from its parent as the remote gave it.
pub(crate) fn child<'a>(
    remote: &Arc<Remote>,
    model: &Arc<Model>,
    ty: &TypeRef,
    ctx: ResolverContext<'a>,
) -> FieldFuture<'a> {
    let key = ctx.item.node.response_key().node.as_str();
    let value = ctx
        .parent_value
        .downcast_ref::<Json>()
        .and_then(|parent| parent.get(key))
        .ok_or_else(|| "is missing".to_string())
        .and_then(|value| convert(model, ty, value, &|object| FieldValue::borrowed_any(object)));
    match value {
        Ok(value) => FieldFuture::Value(value),
        Err(e) => failed(&ctx, unusable(remote, key, &e)),
    }
}

/// Fail a field for what a remote answered.
pub(crate) fn failed<'a>(ctx: &ResolverContext<'_>, message: String) -> FieldFuture<'a> {
    let e = error("remote-schema-error", ctx, message);
    FieldFuture::new(async move { Err::<Option<FieldValue<'a>>, _>(e) })
}

pub(crate) fn unusable(remote: &Remote, key: &str, reason: &str) -> String {
    format!(
        "remote schema {:?} gave an answer in which {key:?} {reason}",
        remote.name()
    )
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

/// What the remote answered for something of type `ty`, as async-graphql takes
/// it. `object` makes a value of an object, which it goes on to select from.
pub(crate) fn convert<'j, 'v>(
    model: &Model,
    ty: &TypeRef,
    json: &'j Json,
    object: &impl Fn(&'j Json) -> FieldValue<'v>,
) -> Result<Option<FieldValue<'v>>, String> {
    if let TypeRef::NonNull(ty) = ty {
        return match json {
            Json::Null => Err("is null, against its type".to_string()),
            _ => convert(model, ty, json, object),
        };
    }
    if json.is_null() {
        return Ok(None);
    }
    let name = match ty {
        TypeRef::List(item) => {
            let Json::Array(items) = json else {
                return Err("is not a list, against its type".to_string());
            };
            let items = items
                .iter()
                .map(|json| match convert(model, item, json, object)? {
                    Some(value) => Ok(value),
                    None if is_scalar(model, item) => Ok(FieldValue::NULL),
                    // async-graphql has no way to say it: it would answer an
                    // object with null fields instead. Failing is worse to
                    // meet and better than an answer that is not true.
                    None => {
                        Err("has a null in a list, which this server cannot pass on".to_string())
                    }
                })
                .collect::<Result<Vec<_>, String>>()?;
            return Ok(Some(FieldValue::list(items)));
        }
        _ => ty.type_name(),
    };
    let not_an_object = || "is not an object, against its type".to_string();
    match model.get(name).map(|ty| &ty.kind) {
        // The built-in scalars are not in the model.
        None | Some(Kind::Scalar) => Ok(Some(FieldValue::value(document::from_json(json)))),
        Some(Kind::Enum { values }) => match json {
            // Which one is not said: it may be one this role does not have.
            Json::String(value) if !values.contains_key(value) => {
                Err("is a value its enum does not have".to_string())
            }
            Json::String(value) => Ok(Some(FieldValue::value(ConstValue::Enum(Name::new(value))))),
            _ => Err("is not an enum value, against its type".to_string()),
        },
        Some(Kind::Object { .. }) => match json {
            Json::Object(_) => Ok(Some(object(json))),
            _ => Err(not_an_object()),
        },
        Some(Kind::Interface { possible, .. } | Kind::Union { possible }) => {
            let Json::Object(fields) = json else {
                return Err(not_an_object());
            };
            let is = fields
                .get(TYPENAME_KEY)
                .and_then(Json::as_str)
                .filter(|is| possible.contains(*is))
                .ok_or("is of a type its schema does not allow there")?;
            let here = model.local_name(is).to_string();
            Ok(Some(object(json).with_type(here)))
        }
        Some(Kind::Input { .. }) => Err("is of an input type".to_string()),
    }
}

fn is_scalar(model: &Model, ty: &TypeRef) -> bool {
    matches!(
        (ty, model.get(ty.type_name()).map(|ty| &ty.kind)),
        (TypeRef::Named(_), None | Some(Kind::Scalar))
    )
}
