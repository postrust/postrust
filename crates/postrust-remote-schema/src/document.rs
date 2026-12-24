//! The part of a client's query under one root field, as a query of its own
//! under the remote's names.
//!
//! Written out from the parsed query rather than cut from its text: types are
//! called something else by the remote, `@include` and `@skip` were applied
//! before any resolver ran, and only the variables and fragments this part
//! uses may go along. Values are written by this module, so nothing a client
//! sends can end one and start something else.

use crate::introspection::{FieldDef, Kind, Model};
use crate::relationship::Bound;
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

/// What the fields asked for to join a relationship on are aliased with, before
/// their own names. The one alias a client can write that starts with this is
/// the one that would be written here for the same field, so whatever comes
/// back under it is that field.
///
/// Refused rather than made longer than all the client's: a server like this
/// one in front of this one writes the same aliases, and they arrive here as a
/// client's.
const JOIN_KEY: &str = "postrust__join_";

/// Where the answer has the field `field` if it was asked for to join on.
pub(crate) fn join_key(field: &str) -> String {
    format!("{JOIN_KEY}{field}")
}

/// The key serde_json wraps a number in to keep its digits. A fractional
/// number in a variable reaches async-graphql as an object with this one key,
/// as the comment on the same constant in postrust-graphql explains.
const NUMBER_AS_TEXT: &str = "$serde_json::private::Number";

/// What the variables this crate adds for a relationship start with. No
/// variable of the client's that is sent along may.
const OWN_VARIABLE: &str = "postrust__";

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
    let mut writer = Writer::new(model, operation);
    writer.out.push('{');
    if is_namespace {
        writer.selection_set(&field.selection_set.node, root)?;
    } else {
        writer.field(field, root)?;
    }
    writer.out.push('}');
    writer.fragments()?;
    let (definitions, variables) = writer.definitions()?;
    let definitions = match definitions.is_empty() {
        true => String::new(),
        false => format!(" ({})", definitions.join(", ")),
    };
    Ok(Outgoing {
        query: format!("{keyword}{definitions} {}", writer.out),
        variables,
    })
}

/// The query that answers one relationship for any number of rows, but for
/// the values each row gives it.
///
/// Two are equal where everything else that is sent would be, so rows with
/// equal ones can go in one request.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Lookup {
    /// The root field, cut where a row's values go: one more than there are of
    /// those.
    parts: Vec<String>,
    /// The type of each value.
    types: Vec<String>,
    fragments: String,
    /// The client's own variables.
    definitions: Vec<String>,
    variables: Map<String, Json>,
    /// The fields below the root field that lead to the answer.
    below: Vec<String>,
}

/// The query for `field`, a relationship on a table's rows or on the objects of
/// a remote.
pub(crate) fn lookup(
    model: &Model,
    operation: &Operation<'_>,
    field: &Field,
    bound: &Bound,
) -> Result<Lookup, String> {
    let mut writer = Writer::new(model, operation);
    let (mut cuts, mut types) = (Vec::new(), Vec::new());
    let last = bound.steps.len().saturating_sub(1);
    for (at, step) in bound.steps.iter().enumerate() {
        let def = step
            .def(model)
            .ok_or_else(|| format!("type {:?} has no field {:?}", step.parent, step.field))?;
        writer.out.push_str(&step.field);
        // Those the client gives are the last field's.
        let given: &[_] = if at == last { &field.arguments } else { &[] };
        if let Some((name, _)) = given.iter().find(|(name, _)| step.gives(&name.node)) {
            return Err(format!("the argument \"{}\" is not to be given", name.node));
        }
        let has_any =
            step.arguments().next().is_some() || !given.is_empty() || !def.presets.is_empty();
        if has_any {
            writer.out.push('(');
            for (name, ty) in step.arguments() {
                writer.out.push_str(name);
                writer.out.push_str(": $");
                cuts.push(writer.out.len());
                types.push(ty.to_string());
                writer.out.push(' ');
            }
            writer.arguments(&step.field, def, given)?;
            writer.out.push(')');
        }
        if at == last {
            writer.below(def, &field.selection_set.node)?;
        } else {
            writer.out.push('{');
        }
    }
    for _ in 0..last {
        writer.out.push('}');
    }

    let end = writer.out.len();
    writer.fragments()?;
    let (definitions, variables) = writer.definitions()?;
    if let Some(name) = variables_like(&writer.variables, OWN_VARIABLE) {
        return Err(format!(
            "the variable ${name} has a name kept for this server"
        ));
    }
    let mut parts = Vec::with_capacity(cuts.len() + 1);
    let mut from = 0;
    for cut in cuts.into_iter().chain([end]) {
        parts.push(writer.out[from..cut].to_string());
        from = cut;
    }
    Ok(Lookup {
        parts,
        types,
        fragments: writer.out[end..].to_string(),
        definitions,
        variables,
        below: bound
            .steps
            .iter()
            .skip(1)
            .map(|step| step.field.clone())
            .collect(),
    })
}

fn variables_like<'a>(names: &'a IndexSet<Name>, prefix: &str) -> Option<&'a Name> {
    names.iter().find(|name| name.starts_with(prefix))
}

impl Lookup {
    /// What the row in place `at` of a request is answered under.
    pub(crate) fn alias(at: usize) -> String {
        format!("r{at}")
    }

    /// One request for all of `rows`, each the values of one row.
    ///
    /// They go as variables, so that nothing in a row can be read as part of
    /// the query.
    pub(crate) fn write(&self, rows: &[Vec<Json>]) -> Outgoing {
        let mut definitions = self.definitions.clone();
        let mut variables = self.variables.clone();
        let mut fields = String::new();
        for (at, row) in rows.iter().enumerate() {
            fields.push_str(&Self::alias(at));
            fields.push_str(": ");
            for (part, text) in self.parts.iter().enumerate() {
                fields.push_str(text);
                if let (Some(value), Some(ty)) = (row.get(part), self.types.get(part)) {
                    let name = format!("{OWN_VARIABLE}{at}_{part}");
                    fields.push_str(&name);
                    definitions.push(format!("${name}: {ty}"));
                    variables.insert(name, value.clone());
                }
            }
            fields.push(' ');
        }
        let definitions = match definitions.is_empty() {
            true => String::new(),
            false => format!(" ({})", definitions.join(", ")),
        };
        Outgoing {
            query: format!("query{definitions} {{{fields}}}{}", self.fragments),
            variables,
        }
    }

    /// The answer, in what the remote gave for the root field. A null on the
    /// way to it is the answer.
    pub(crate) fn read(&self, mut found: Json) -> Result<Json, &'static str> {
        for field in &self.below {
            found = match found {
                Json::Null => return Ok(Json::Null),
                Json::Object(mut fields) => fields
                    .remove(field)
                    .ok_or("a field that was asked for is missing")?,
                _ => return Err("a field is not an object, against its type"),
            };
        }
        Ok(found)
    }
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

impl<'a> Writer<'a> {
    fn new(model: &'a Model, operation: &'a Operation<'a>) -> Self {
        Writer {
            model,
            operation,
            out: String::new(),
            variables: IndexSet::new(),
            fragments: IndexSet::new(),
        }
    }

    /// Write the fragments spread so far.
    fn fragments(&mut self) -> Result<(), String> {
        // One spread may lead to another, so the list grows while it is
        // walked. Each is written once however often it is spread, which keeps
        // the query no longer than the client's.
        let mut next = 0;
        while let Some(name) = self.fragments.get_index(next).cloned() {
            next += 1;
            let fragment = self
                .operation
                .fragments
                .get(&name)
                .ok_or_else(|| format!("fragment {name:?} is not defined"))?;
            let on = self.condition(&fragment.node.type_condition.node.on.node)?;
            self.out.push_str(&format!(" fragment {name} on {on} {{"));
            self.selection_set(&fragment.node.selection_set.node, &on)?;
            self.out.push('}');
        }
        Ok(())
    }

    /// The client's variables used so far: how each is declared to the remote,
    /// and what those given are.
    fn definitions(&self) -> Result<(Vec<String>, Map<String, Json>), String> {
        let (model, operation) = (self.model, self.operation);
        let mut definitions = Vec::new();
        let mut variables = Map::new();
        for name in &self.variables {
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
            // One the client left out is left out here too: absent and null
            // are different things to give an argument.
            if let Some(given) = operation.variables.get(name) {
                known(model, operation, &ty, &given.clone().into_value())?;
                variables.insert(name.to_string(), to_json(given)?);
            }
        }
        Ok((definitions, variables))
    }

    /// `parent` is the remote's name of the type selected from.
    fn field(&mut self, field: &Field, parent: &str) -> Result<(), String> {
        let name = field.name.node.as_str();
        if let Some(alias) = &field.alias {
            let kept = alias.node.strip_prefix(JOIN_KEY);
            if kept.is_some_and(|of| of != name || !field.arguments.is_empty()) {
                return Err(format!(
                    "the alias \"{}\" has a name kept for this server",
                    alias.node
                ));
            }
            self.out.push_str(&alias.node);
            self.out.push_str(": ");
        }
        self.out.push_str(name);
        if name == "__typename" {
            self.out.push(' ');
            return Ok(());
        }
        let def = self
            .model
            .fields(parent)
            .and_then(|fields| fields.get(name))
            .ok_or_else(|| format!("type {parent:?} has no field {name:?}"))?;

        // Of the directives, `@include` and `@skip` have been applied and
        // taken away. Any other is this server's, and not the remote's to
        // know.
        if !field.arguments.is_empty() || !def.presets.is_empty() {
            self.out.push('(');
            self.arguments(name, def, &field.arguments)?;
            self.out.push(')');
        }
        self.below(def, &field.selection_set.node)
    }

    /// The arguments the client gives the field `name`, and the preset ones.
    fn arguments(
        &mut self,
        field: &str,
        def: &FieldDef,
        given: &[(Positioned<Name>, Positioned<Value>)],
    ) -> Result<(), String> {
        for (name, argument) in given {
            // A preset argument is not in `args`, so one given by the client
            // is refused here too.
            let arg = def
                .args
                .get(name.node.as_str())
                .ok_or_else(|| format!("\"{field}\" has no argument \"{}\"", name.node))?;
            known(self.model, self.operation, &arg.ty, &argument.node)?;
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
        Ok(())
    }

    /// What is selected from a field, if its type has anything to select.
    fn below(&mut self, def: &FieldDef, set: &SelectionSet) -> Result<(), String> {
        let ty = def.ty.type_name();
        let kind = self.model.get(ty).map(|ty| &ty.kind);
        let is_abstract = matches!(kind, Some(Kind::Interface { .. } | Kind::Union { .. }));
        if is_abstract || matches!(kind, Some(Kind::Object { .. })) {
            self.out.push('{');
            if is_abstract {
                self.out.push_str(TYPENAME_KEY);
                self.out.push_str(": __typename ");
            }
            self.selection_set(set, ty)?;
            self.out.push('}');
        }
        self.out.push(' ');
        Ok(())
    }

    /// What is selected, but for the relationships on `parent`: those are this
    /// server's to answer, from a table or another remote. The fields they join on are asked for in their
    /// place, in the same set, so in whichever fragment one is selected its
    /// fields are asked for on the same objects.
    fn selection_set(&mut self, set: &SelectionSet, parent: &str) -> Result<(), String> {
        let model = self.model;
        let mut join_on: IndexSet<&str> = IndexSet::new();
        let start = self.out.len();
        for selection in &set.items {
            match &selection.node {
                Selection::Field(field) => {
                    match model.join(parent, field.node.name.node.as_str()) {
                        Some(join) => join_on.extend(join.fields()),
                        None => self.field(&field.node, parent)?,
                    }
                }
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
        for name in join_on {
            // The client's own will do, where it has its own name -- and no
            // directive, which could leave it out of the answer.
            let is_selected = set.items.iter().any(|selection| {
                matches!(&selection.node, Selection::Field(field)
                    if field.node.name.node == *name
                        && field.node.response_key().node == *name
                        && field.node.arguments.is_empty()
                        && field.node.directives.is_empty())
            });
            if !is_selected {
                self.out.push_str(&format!("{}: {name} ", join_key(name)));
            }
        }
        // Everything in it was skipped, or is a relationship that joins on
        // nothing. Braces with nothing between them are not GraphQL.
        if self.out.len() == start {
            self.out.push_str("__typename ");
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

/// The number in the object described at [`NUMBER_AS_TEXT`], for JSON that has
/// been through async-graphql.
pub(crate) fn number(json: &Json) -> Option<serde_json::Number> {
    let fields = json.as_object().filter(|fields| fields.len() == 1)?;
    fields.get(NUMBER_AS_TEXT)?.as_str()?.parse().ok()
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
