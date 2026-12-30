//! What a handler is sent.

use crate::config::Resolved;
use crate::custom::{is_built_in, Kind, Types};
use crate::headers::plain;
use async_graphql_value::Value;
use postrust_server::graphql::async_graphql::dynamic::TypeRef;
use postrust_server::graphql::async_graphql::parser::types::{
    Directive, Field, FragmentDefinition, OperationDefinition, Selection, SelectionSet,
    VariableDefinition,
};
use postrust_server::graphql::async_graphql::{Name, Positioned, Value as ConstValue, Variables};
use postrust_server::graphql::context::GraphQLContext;
use serde_json::{Map, Value as Json};
use std::collections::HashMap;

/// The key serde_json wraps a number in to keep its digits. A fractional
/// number in a variable reaches async-graphql as an object with this one key,
/// as the comment on the same constant in postrust-graphql explains.
const NUMBER_AS_TEXT: &str = "$serde_json::private::Number";

/// What proves a caller is this server's administrator, and its old name. The
/// server keeps them out of a session, but not in every spelling: a claim
/// called `x-hasura-admin_secret` gets here.
const SECRETS: &[&str] = &["x-hasura-admin-secret", "x-hasura-access-key"];

/// The operation being answered, as far as this crate reads it.
pub(crate) struct Operation<'a> {
    pub(crate) name: Option<&'a str>,
    pub(crate) definition: &'a OperationDefinition,
    pub(crate) fragments: &'a HashMap<Name, Positioned<FragmentDefinition>>,
    pub(crate) variables: &'a Variables,
}

/// The session this server verified, under the names Hasura sends.
pub(crate) fn session(caller: &GraphQLContext) -> Json {
    let mut session = caller.hasura_session();
    if let Some(session) = session.as_object_mut() {
        session.retain(|name, _| !SECRETS.contains(&plain(name).as_str()));
    }
    session
}

/// The arguments given to `field`, as JSON of the types `action` declares.
///
/// Read from the query and not from async-graphql's arguments, which have a
/// null for a variable the client left out. Left out and null are different
/// things to tell a handler, and Hasura tells them apart.
pub(crate) fn input(
    types: &Types,
    action: &Resolved,
    operation: &Operation<'_>,
    field: &Field,
) -> Result<Json, String> {
    let reader = Reader { types, operation };
    let mut input = Map::new();
    for (name, value) in &field.arguments {
        let name = name.node.as_str();
        let argument = action
            .arguments
            .get(name)
            .ok_or_else(|| format!("there is no argument {name:?}"))?;
        let read = reader
            .read(&argument.ty, &value.node)
            .map_err(|e| format!("the argument {name:?}{e}"))?;
        if let Some(value) = read {
            input.insert(name.to_string(), value);
        }
    }
    let missing = action.arguments.iter().find(|(name, argument)| {
        matches!(argument.ty, TypeRef::NonNull(_)) && !input.contains_key(*name)
    });
    match missing {
        Some((name, _)) => Err(format!("the argument {name:?} is required")),
        None => Ok(Json::Object(input)),
    }
}

struct Reader<'a> {
    types: &'a Types,
    operation: &'a Operation<'a>,
}

impl Reader<'_> {
    /// What the client gave for a variable, or its default.
    fn variable(&self, name: &Name) -> Option<Value> {
        let default = || {
            self.operation
                .definition
                .variable_definitions
                .iter()
                .find(|definition| definition.node.name.node == *name)
                .and_then(|definition| definition.node.default_value.as_ref())
                .map(|value| &value.node)
        };
        let given = self.operation.variables.get(name).or_else(default)?;
        Some(given.clone().into_value())
    }

    /// `value` as JSON, or nothing for a variable that was left out.
    ///
    /// Validation has refused a value of another type before a resolver runs,
    /// so an error here is not expected. It is here because async-graphql's
    /// passes over an argument when a variable inside it was not given.
    fn read(&self, ty: &TypeRef, value: &Value) -> Result<Option<Json>, String> {
        if let Value::Variable(name) = value {
            return match self.variable(name) {
                Some(value) => self.read(ty, &value),
                None => Ok(None),
            };
        }
        let ty = match (ty, value) {
            (TypeRef::NonNull(_), Value::Null) => {
                return Err(" is null, against its type".to_string())
            }
            (TypeRef::NonNull(ty), _) => ty,
            (_, Value::Null) => return Ok(Some(Json::Null)),
            _ => ty,
        };
        let name = match (ty, value) {
            (TypeRef::List(item), Value::List(values)) => {
                let items = values
                    .iter()
                    .map(|value| match self.read(item, value)? {
                        Some(value) => Ok(value),
                        None if matches!(**item, TypeRef::NonNull(_)) => {
                            Err(" has an item missing".to_string())
                        }
                        None => Ok(Json::Null),
                    })
                    .collect::<Result<_, String>>()?;
                return Ok(Some(Json::Array(items)));
            }
            // One value stands for a list of it.
            (TypeRef::List(item), _) => {
                return Ok(self
                    .read(item, value)?
                    .map(|value| Json::Array(vec![value])))
            }
            _ => ty.type_name(),
        };
        let mismatch = || Err(format!(" is not of the type {name}"));
        if is_built_in(name) {
            return match (name, plain_json(value)?) {
                // An ID is text, however it was written.
                ("ID", Json::Number(number)) => Ok(Some(Json::String(number.to_string()))),
                ("Int" | "Float", value @ Json::Number(_))
                | ("String" | "ID", value @ Json::String(_))
                | ("Boolean", value @ Json::Bool(_)) => Ok(Some(value)),
                _ => mismatch(),
            };
        }
        match (self.types.get(name).map(|def| &def.kind), value) {
            (Some(Kind::Scalar { .. }), _) => self.any(value).map(Some),
            (Some(Kind::Enum(values)), Value::Enum(given)) if values.contains_key(&**given) => {
                Ok(Some(Json::String(given.to_string())))
            }
            // How an enum is written in the variables.
            (Some(Kind::Enum(values)), Value::String(given)) if values.contains_key(given) => {
                Ok(Some(Json::String(given.clone())))
            }
            (Some(Kind::Input(fields)), Value::Object(given)) => {
                let mut object = Map::new();
                for (name, value) in given {
                    let field = fields
                        .get(&**name)
                        .ok_or_else(|| format!(" has no field \"{name}\""))?;
                    let read = self
                        .read(&field.ty, value)
                        .map_err(|e| format!(".{name}{e}"))?;
                    if let Some(value) = read {
                        object.insert(name.to_string(), value);
                    }
                }
                let missing = fields.iter().find(|(name, field)| {
                    matches!(field.ty, TypeRef::NonNull(_)) && !object.contains_key(*name)
                });
                match missing {
                    Some((name, _)) => Err(format!(".{name} is required")),
                    None => Ok(Some(Json::Object(object))),
                }
            }
            _ => mismatch(),
        }
    }

    /// A value of a scalar whose insides nobody declared, which may be an
    /// object written in the query with variables in it.
    fn any(&self, value: &Value) -> Result<Json, String> {
        match value {
            Value::Variable(name) => match self.variable(name) {
                Some(value) => plain_json(&value),
                None => Ok(Json::Null),
            },
            Value::List(items) => Ok(Json::Array(
                items
                    .iter()
                    .map(|item| self.any(item))
                    .collect::<Result<_, _>>()?,
            )),
            Value::Object(fields) if number(value).is_none() => fields
                .iter()
                .map(|(name, value)| Ok((name.to_string(), self.any(value)?)))
                .collect::<Result<Map<_, _>, _>>()
                .map(Json::Object),
            _ => plain_json(value),
        }
    }
}

/// The number in the object described at [`NUMBER_AS_TEXT`].
fn number(value: &Value) -> Option<serde_json::Number> {
    let Value::Object(fields) = value else {
        return None;
    };
    match (fields.len(), fields.get(NUMBER_AS_TEXT)) {
        (1, Some(Value::String(digits))) => digits.parse().ok(),
        _ => None,
    }
}

/// A value with no variable in it as JSON, with every digit of its numbers.
fn plain_json(value: &Value) -> Result<Json, String> {
    if let Some(number) = number(value) {
        return Ok(Json::Number(number));
    }
    Ok(match value {
        Value::Null => Json::Null,
        Value::Number(number) => Json::Number(number.clone()),
        Value::String(text) => Json::String(text.clone()),
        Value::Boolean(given) => Json::Bool(*given),
        Value::Enum(name) => Json::String(name.to_string()),
        Value::Binary(_) => return Err(" is a file, which cannot be sent".to_string()),
        Value::Variable(name) => return Err(format!(" has the variable ${name} in it")),
        Value::List(items) => Json::Array(items.iter().map(plain_json).collect::<Result<_, _>>()?),
        Value::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(name, field)| Ok((name.to_string(), plain_json(field)?)))
                .collect::<Result<_, String>>()?,
        ),
    })
}

/// JSON as a GraphQL value.
///
/// Not `ConstValue::from_json`, which goes through serde and so makes the
/// object [`NUMBER_AS_TEXT`] describes of a fractional number.
pub(crate) fn from_json(json: &Json) -> ConstValue {
    match json {
        Json::Null => ConstValue::Null,
        Json::Bool(given) => ConstValue::Boolean(*given),
        Json::Number(number) => ConstValue::Number(number.clone()),
        Json::String(text) => ConstValue::String(text.clone()),
        Json::Array(items) => ConstValue::List(items.iter().map(from_json).collect()),
        Json::Object(fields) => ConstValue::Object(
            fields
                .iter()
                .map(|(name, field)| (Name::new(name), from_json(field)))
                .collect(),
        ),
    }
}

/// The operation as a query, for `request_query`.
///
/// Written again from what was parsed, because the text the client sent is
/// not kept anywhere a resolver can see. It asks for the same things in the
/// same order; the spacing and the comments are not the client's, and what
/// `@skip` and `@include` left out is not there.
pub(crate) fn query(operation: &Operation<'_>) -> String {
    let mut out = operation.definition.ty.to_string();
    if let Some(name) = operation.name {
        out.push(' ');
        out.push_str(name);
    }
    definitions(&operation.definition.variable_definitions, &mut out);
    directives(&operation.definition.directives, &mut out);
    out.push(' ');
    selection_set(&operation.definition.selection_set.node, &mut out);
    // By name, since they are kept in no order.
    let mut fragments: Vec<_> = operation.fragments.iter().collect();
    fragments.sort_by_key(|(name, _)| name.as_str());
    for (name, fragment) in fragments {
        let on = &fragment.node.type_condition.node.on.node;
        out.push_str(&format!(" fragment {name} on {on}"));
        directives(&fragment.node.directives, &mut out);
        out.push(' ');
        selection_set(&fragment.node.selection_set.node, &mut out);
    }
    out
}

fn definitions(definitions: &[Positioned<VariableDefinition>], out: &mut String) {
    if definitions.is_empty() {
        return;
    }
    out.push('(');
    for (at, definition) in definitions.iter().enumerate() {
        if at > 0 {
            out.push_str(", ");
        }
        let definition = &definition.node;
        out.push_str(&format!(
            "${}: {}",
            definition.name.node, definition.var_type.node
        ));
        if let Some(default) = &definition.default_value {
            out.push_str(" = ");
            value(&default.node.clone().into_value(), out);
        }
        directives(&definition.directives, out);
    }
    out.push(')');
}

fn directives(directives: &[Positioned<Directive>], out: &mut String) {
    for directive in directives {
        out.push_str(&format!(" @{}", directive.node.name.node));
        arguments(&directive.node.arguments, out);
    }
}

fn arguments(arguments: &[(Positioned<Name>, Positioned<Value>)], out: &mut String) {
    if arguments.is_empty() {
        return;
    }
    out.push('(');
    for (at, (name, given)) in arguments.iter().enumerate() {
        if at > 0 {
            out.push_str(", ");
        }
        out.push_str(&name.node);
        out.push_str(": ");
        value(&given.node, out);
    }
    out.push(')');
}

fn selection_set(set: &SelectionSet, out: &mut String) {
    out.push('{');
    // Everything in it was skipped. Braces with nothing between them are not
    // GraphQL.
    if set.items.is_empty() {
        out.push_str(" __typename");
    }
    for selection in &set.items {
        out.push(' ');
        match &selection.node {
            Selection::Field(field) => {
                let field = &field.node;
                if let Some(alias) = &field.alias {
                    out.push_str(&alias.node);
                    out.push_str(": ");
                }
                out.push_str(&field.name.node);
                arguments(&field.arguments, out);
                directives(&field.directives, out);
                if !field.selection_set.node.items.is_empty() {
                    out.push(' ');
                    selection_set(&field.selection_set.node, out);
                }
            }
            Selection::FragmentSpread(spread) => {
                out.push_str("...");
                out.push_str(&spread.node.fragment_name.node);
                directives(&spread.node.directives, out);
            }
            Selection::InlineFragment(fragment) => {
                out.push_str("...");
                if let Some(condition) = &fragment.node.type_condition {
                    out.push_str(" on ");
                    out.push_str(&condition.node.on.node);
                }
                directives(&fragment.node.directives, out);
                out.push(' ');
                selection_set(&fragment.node.selection_set.node, out);
            }
        }
    }
    out.push_str(" }");
}

fn value(given: &Value, out: &mut String) {
    match given {
        Value::Variable(name) => {
            out.push('$');
            out.push_str(name);
        }
        // A file has no form in a query. One can only be in a variable, whose
        // value is not written here.
        Value::Null | Value::Binary(_) => out.push_str("null"),
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::Boolean(given) => out.push_str(if *given { "true" } else { "false" }),
        // JSON's escapes are among GraphQL's.
        Value::String(text) => out.push_str(&Json::from(text.as_str()).to_string()),
        Value::Enum(name) => out.push_str(name),
        Value::List(items) => {
            out.push('[');
            for (at, item) in items.iter().enumerate() {
                if at > 0 {
                    out.push_str(", ");
                }
                value(item, out);
            }
            out.push(']');
        }
        Value::Object(fields) => {
            out.push('{');
            for (at, (name, field)) in fields.iter().enumerate() {
                if at > 0 {
                    out.push_str(", ");
                }
                out.push_str(name);
                out.push_str(": ");
                value(field, out);
            }
            out.push('}');
        }
    }
}
