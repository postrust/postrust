//! The part of a client's query under one root field, as a query of its own
//! under the remote's names.
//!
//! Written out from the parsed query rather than cut from its text: types are
//! called something else by the remote, `@include` and `@skip` were applied
//! before any resolver ran, and only the variables and fragments this part
//! uses may go along. Values are written by this module, so nothing a client
//! sends can end one and start something else.

use crate::introspection::{Kind, Model};
use async_graphql_value::Value;
use indexmap::IndexSet;
use postrust_server::graphql::async_graphql::dynamic::TypeRef;
use postrust_server::graphql::async_graphql::parser::types::{
    BaseType, Field, FragmentDefinition, OperationType, Selection, SelectionSet, Type,
    VariableDefinition,
};
use postrust_server::graphql::async_graphql::{Name, Positioned, Value as ConstValue, Variables};
use serde_json::{Map, Value as Json};
use std::collections::HashMap;

/// What the type of an object behind an interface or a union is asked for as.
/// An alias, so that a client's own `__typename` is untouched.
pub(crate) const TYPENAME_KEY: &str = "postrust__typename";

/// The key serde_json wraps a number in to keep its digits. A fractional
/// number in a variable reaches async-graphql as an object with this one key,
/// as the comment on the same constant in postrust-graphql explains.
const NUMBER_AS_TEXT: &str = "$serde_json::private::Number";

/// A client's operation, as far as writing part of it needs.
pub(crate) struct Operation<'a> {
    pub(crate) ty: OperationType,
    pub(crate) fragments: &'a HashMap<Name, Positioned<FragmentDefinition>>,
    pub(crate) definitions: &'a [Positioned<VariableDefinition>],
    pub(crate) variables: &'a Variables,
    /// The caller's session variables by the names they arrive as, for
    /// presets.
    pub(crate) session: Json,
}

/// What to send.
#[derive(Debug)]
pub(crate) struct Outgoing {
    pub(crate) query: String,
    pub(crate) variables: Map<String, Json>,
}

/// The query for `field`, a root field here: one of the remote's own, or the
/// namespace that holds them.
pub(crate) fn outgoing(
    model: &Model,
    operation: &Operation<'_>,
    field: &Field,
    is_namespace: bool,
) -> Result<Outgoing, String> {
    let (keyword, root) = match operation.ty {
        OperationType::Query => ("query", &model.query),
        OperationType::Mutation => (
            "mutation",
            model.mutation.as_ref().ok_or("it has no mutations")?,
        ),
        OperationType::Subscription => return Err("subscriptions are not forwarded".to_string()),
    };
    let mut writer = Writer {
        model,
        operation,
        out: String::new(),
        variables: IndexSet::new(),
        fragments: IndexSet::new(),
    };
    writer.out.push('{');
    if is_namespace {
        writer.selection_set(&field.selection_set.node, root)?;
    } else {
        writer.field(field, root)?;
    }
    writer.out.push('}');

    // One spread may lead to another, so the list grows while it is walked.
    // Each is written once however often it is spread, which keeps the query
    // no longer than the client's.
    let mut next = 0;
    while let Some(name) = writer.fragments.get_index(next).cloned() {
        next += 1;
        let fragment = operation
            .fragments
            .get(&name)
            .ok_or_else(|| format!("fragment {name:?} is not defined"))?;
        let on = writer.condition(&fragment.node.type_condition.node.on.node)?;
        writer.out.push_str(&format!(" fragment {name} on {on} {{"));
        writer.selection_set(&fragment.node.selection_set.node, &on)?;
        writer.out.push('}');
    }

    let mut definitions = Vec::new();
    let mut variables = Map::new();
    for name in &writer.variables {
        let definition = operation
            .definitions
            .iter()
            .map(|definition| &definition.node)
            .find(|definition| definition.name.node == *name)
            .ok_or_else(|| format!("variable ${name} is not defined"))?;
        let ty = remote_type(model, &definition.var_type.node, name)?;
        let mut text = format!("${name}: {ty}");
        if let Some(default) = &definition.default_value {
            let default = default.node.clone().into_value();
            known(model, operation, &ty, &default)?;
            text.push_str(" = ");
            value(&default, &mut text, &mut |_| {})?;
        }
        definitions.push(text);
        // One the client left out is left out here too: absent and null are
        // different things to give an argument.
        if let Some(given) = operation.variables.get(name) {
            known(model, operation, &ty, &given.clone().into_value())?;
            variables.insert(name.to_string(), to_json(given)?);
        }
    }
    let definitions = match definitions.is_empty() {
        true => String::new(),
        false => format!(" ({})", definitions.join(", ")),
    };
    Ok(Outgoing {
        query: format!("{keyword}{definitions} {}", writer.out),
        variables,
    })
}

/// A variable's type as the remote knows it.
fn remote_type(model: &Model, ty: &Type, variable: &str) -> Result<TypeRef, String> {
    let base = match &ty.base {
        BaseType::Named(name) => TypeRef::named(model.remote_name(name).ok_or_else(|| {
            format!(
                "variable ${variable} is declared as {name}, which is not a type of the remote \
                 schema"
            )
        })?),
        BaseType::List(inner) => TypeRef::List(Box::new(remote_type(model, inner, variable)?)),
    };
    Ok(match ty.nullable {
        true => base,
        false => TypeRef::NonNull(Box::new(base)),
    })
}

/// Refuse a value that names an input field or an enum value `model` does not
/// have at `ty`.
///
/// Validation refuses these before a resolver runs, so this is not expected to
/// find one. It is here because the model may be a role's part of the remote,
/// and that the query stays within it should not rest on two validators in
/// other crates: async-graphql's own passes over an argument altogether when a
/// variable inside it was not given, and it is the server's that catches it.
/// What else can be wrong with a value is left to them.
fn known(
    model: &Model,
    operation: &Operation<'_>,
    ty: &TypeRef,
    value: &Value,
) -> Result<(), String> {
    let name = match (ty, value) {
        (_, Value::Null) => return Ok(()),
        (TypeRef::NonNull(ty), _) => return known(model, operation, ty, value),
        (TypeRef::List(ty), Value::List(items)) => {
            return items
                .iter()
                .try_for_each(|item| known(model, operation, ty, item));
        }
        // One value stands for a list of it.
        (TypeRef::List(ty), _) => return known(model, operation, ty, value),
        (TypeRef::Named(name), _) => name.as_ref(),
    };
    let here = model.local_name(name);
    let mismatch = || format!("a value given for {here} is not one");
    match (model.get(name).map(|ty| &ty.kind), value) {
        // Its own value is checked against the type it is declared with, so
        // that has to be this one.
        (Some(Kind::Enum { .. } | Kind::Input { .. }), Value::Variable(variable)) => {
            let declared = operation
                .definitions
                .iter()
                .find(|definition| definition.node.name.node == *variable)
                .ok_or_else(|| format!("variable ${variable} is not defined"))?;
            match remote_type(model, &declared.node.var_type.node, variable)?.type_name() == name {
                true => Ok(()),
                false => Err(format!("variable ${variable} is not declared as {here}")),
            }
        }
        (Some(Kind::Enum { values }), Value::Enum(given)) => match values.contains_key(&**given) {
            true => Ok(()),
            false => Err(format!("{here} has no value \"{given}\"")),
        },
        (Some(Kind::Enum { values }), Value::String(given)) => match values.contains_key(given) {
            true => Ok(()),
            false => Err(format!("{here} has no value {given:?}")),
        },
        (Some(Kind::Input { fields }), Value::Object(given)) => {
            given.iter().try_for_each(|(field, value)| {
                let def = fields
                    .get(&**field)
                    .ok_or_else(|| format!("{here} has no field \"{field}\""))?;
                known(model, operation, &def.ty, value)
            })
        }
        (Some(Kind::Enum { .. } | Kind::Input { .. }), _) => Err(mismatch()),
        _ => Ok(()),
    }
}

/// Whether `value`, a default, names only what `model` has at `ty`.
pub(crate) fn has_default(model: &Model, ty: &TypeRef, value: &ConstValue) -> bool {
    let nothing = Operation {
        ty: OperationType::Query,
        fragments: &HashMap::new(),
        definitions: &[],
        variables: &Variables::default(),
        session: Json::Null,
    };
    known(model, &nothing, ty, &value.clone().into_value()).is_ok()
}

struct Writer<'a> {
    model: &'a Model,
    operation: &'a Operation<'a>,
    out: String,
    variables: IndexSet<Name>,
    fragments: IndexSet<Name>,
}

impl Writer<'_> {
    /// `parent` is the remote's name of the type selected from.
    fn field(&mut self, field: &Field, parent: &str) -> Result<(), String> {
        let name = field.name.node.as_str();
        if let Some(alias) = &field.alias {
            self.out.push_str(&alias.node);
            self.out.push_str(": ");
        }
        self.out.push_str(name);
        if name == "__typename" {
            self.out.push(' ');
            return Ok(());
        }
        let model = self.model;
        let def = model
            .fields(parent)
            .and_then(|fields| fields.get(name))
            .ok_or_else(|| format!("type {parent:?} has no field {name:?}"))?;

        // Of the directives, `@include` and `@skip` have been applied and
        // taken away. Any other is this server's, and not the remote's to
        // know.
        if !field.arguments.is_empty() || !def.presets.is_empty() {
            self.out.push('(');
            for (name, argument) in &field.arguments {
                // A preset argument is not in `args`, so one given by the
                // client is refused here too.
                let arg = def.args.get(name.node.as_str()).ok_or_else(|| {
                    format!("\"{}\" has no argument \"{}\"", field.name.node, name.node)
                })?;
                known(model, self.operation, &arg.ty, &argument.node)?;
                self.out.push_str(&name.node);
                self.out.push_str(": ");
                let used = &mut self.variables;
                value(&argument.node, &mut self.out, &mut |name| {
                    used.insert(name.clone());
                })?;
                self.out.push(' ');
            }
            for (name, preset) in &def.presets {
                self.out.push_str(name);
                self.out.push_str(": ");
                preset.write(&self.operation.session, &mut self.out)?;
                self.out.push(' ');
            }
            self.out.push(')');
        }

        let ty = def.ty.type_name();
        let kind = model.get(ty).map(|ty| &ty.kind);
        let is_abstract = matches!(kind, Some(Kind::Interface { .. } | Kind::Union { .. }));
        if is_abstract || matches!(kind, Some(Kind::Object { .. })) {
            self.out.push('{');
            if is_abstract {
                self.out.push_str(TYPENAME_KEY);
                self.out.push_str(": __typename ");
            }
            self.selection_set(&field.selection_set.node, ty)?;
            self.out.push('}');
        }
        self.out.push(' ');
        Ok(())
    }

    fn selection_set(&mut self, set: &SelectionSet, parent: &str) -> Result<(), String> {
        // Everything in it was skipped. Braces with nothing between them are
        // not GraphQL.
        if set.items.is_empty() {
            self.out.push_str("__typename ");
        }
        for selection in &set.items {
            match &selection.node {
                Selection::Field(field) => self.field(&field.node, parent)?,
                Selection::FragmentSpread(spread) => {
                    let name = &spread.node.fragment_name.node;
                    self.out.push_str(&format!("...{name} "));
                    self.fragments.insert(name.clone());
                }
                Selection::InlineFragment(fragment) => {
                    self.out.push_str("... ");
                    let set = &fragment.node.selection_set.node;
                    match &fragment.node.type_condition {
                        Some(condition) => {
                            let on = self.condition(&condition.node.on.node)?;
                            self.out.push_str(&format!("on {on} {{"));
                            self.selection_set(set, &on)?;
                        }
                        None => {
                            self.out.push('{');
                            self.selection_set(set, parent)?;
                        }
                    }
                    self.out.push_str("} ");
                }
            }
        }
        Ok(())
    }

    /// The type a fragment is on, by the remote's name.
    fn condition(&self, on: &str) -> Result<String, String> {
        let name = self
            .model
            .remote_name(on)
            .ok_or_else(|| format!("{on} is not a type of the remote schema"))?;
        // async-graphql matches a condition against an object's name and its
        // interfaces and not its unions, so the fields inside would be asked
        // for and then left out of the answer without a word.
        if matches!(
            self.model.get(name).map(|ty| &ty.kind),
            Some(Kind::Union { .. })
        ) {
            return Err(format!(
                "a fragment on the union {on} is not supported; put its fragments on the \
                 union's members directly in the selection"
            ));
        }
        Ok(name.to_string())
    }
}

/// Write `value` as GraphQL, telling `used` of each variable in it.
pub(crate) fn value(
    value_: &Value,
    out: &mut String,
    used: &mut impl FnMut(&Name),
) -> Result<(), String> {
    match value_ {
        Value::Variable(name) => {
            used(name);
            out.push('$');
            out.push_str(name);
        }
        Value::Null => out.push_str("null"),
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::Boolean(given) => out.push_str(if *given { "true" } else { "false" }),
        // JSON's escapes are among GraphQL's.
        Value::String(text) => out.push_str(&Json::from(text.as_str()).to_string()),
        Value::Enum(name) => out.push_str(name),
        Value::Binary(_) => return Err("a file cannot be forwarded".to_string()),
        Value::List(items) => {
            out.push('[');
            for item in items {
                value(item, out, used)?;
                out.push(' ');
            }
            out.push(']');
        }
        Value::Object(fields) => {
            out.push('{');
            for (name, field) in fields {
                out.push_str(name);
                out.push_str(": ");
                value(field, out, used)?;
                out.push(' ');
            }
            out.push('}');
        }
    }
    Ok(())
}

/// A variable's value as JSON, with every digit of its numbers.
fn to_json(value: &ConstValue) -> Result<Json, String> {
    Ok(match value {
        ConstValue::Null => Json::Null,
        ConstValue::Number(number) => Json::Number(number.clone()),
        ConstValue::String(text) => Json::String(text.clone()),
        ConstValue::Boolean(given) => Json::Bool(*given),
        ConstValue::Enum(name) => Json::String(name.to_string()),
        ConstValue::Binary(_) => return Err("a file cannot be forwarded".to_string()),
        ConstValue::List(items) => {
            Json::Array(items.iter().map(to_json).collect::<Result<_, _>>()?)
        }
        ConstValue::Object(fields) => {
            if let (1, Some(ConstValue::String(digits))) =
                (fields.len(), fields.get(NUMBER_AS_TEXT))
            {
                if let Ok(number) = digits.parse() {
                    return Ok(Json::Number(number));
                }
            }
            Json::Object(
                fields
                    .iter()
                    .map(|(name, field)| Ok((name.to_string(), to_json(field)?)))
                    .collect::<Result<_, String>>()?,
            )
        }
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
