//! Arguments a role's schema fixes with `@preset`, and what is sent for them.
//!
//! Read against the argument's type when the role's schema is, so that all that is left to go wrong in a request is the caller's
//! session.

use crate::document;
use crate::introspection::{Kind, TypeDef, BUILT_IN};
use indexmap::{IndexMap, IndexSet};
use postrust_server::graphql::async_graphql::dynamic::TypeRef;
use postrust_server::graphql::async_graphql::Value as ConstValue;
use serde_json::Value as Json;
use std::fmt;

/// What a string has to start with, in any case, to name a session variable.
const SESSION_PREFIX: &str = "x-hasura-";

/// What an argument is preset to.
#[derive(Clone, PartialEq)]
pub(crate) enum Preset {
    Literal(ConstValue),
    Session { variable: String, becomes: Becomes },
    List(Vec<Preset>),
    Object(IndexMap<String, Preset>),
}

/// What a session variable, always text, is turned into.
#[derive(Clone, PartialEq)]
pub(crate) enum Becomes {
    Int,
    Float,
    Boolean,
    /// A string, an ID, or any scalar of the remote's own.
    Text,
    Enum(IndexSet<String>),
}

/// The value may be a credential for the remote.
impl fmt::Debug for Preset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<preset>")
    }
}

/// The session variable `text` names, spelled as the session document has it.
fn session_variable(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    lower
        .starts_with(SESSION_PREFIX)
        .then(|| lower.replace('_', "-"))
}

impl Preset {
    /// `value` as a preset for an argument of type `ty`.
    ///
    /// `types` are the role's own and not all the remote's, as in Hasura: a
    /// session variable is then never an enum value the role does not have.
    ///
    /// With `is_static` no string in it names a session variable. An error
    /// does not repeat the value.
    pub(crate) fn read(
        types: &IndexMap<String, TypeDef>,
        ty: &TypeRef,
        value: &ConstValue,
        is_static: bool,
    ) -> Result<Self, String> {
        let name = match (ty, value) {
            (TypeRef::NonNull(ty), ConstValue::Null) => return Err(format!("null is not a {ty}!")),
            (TypeRef::NonNull(ty), _) => return Self::read(types, ty, value, is_static),
            (_, ConstValue::Null) => return Ok(Preset::Literal(ConstValue::Null)),
            (TypeRef::List(ty), ConstValue::List(items)) => {
                return items
                    .iter()
                    .map(|item| Self::read(types, ty, item, is_static))
                    .collect::<Result<_, _>>()
                    .map(Preset::List);
            }
            // Whether it would be one item or a list written as text is not
            // something to guess at.
            (TypeRef::List(_), ConstValue::String(text))
                if !is_static && session_variable(text).is_some() =>
            {
                return Err("a session variable cannot be a list; put it inside one".to_string());
            }
            (TypeRef::List(ty), _) => return Self::read(types, ty, value, is_static),
            (TypeRef::Named(name), _) => name.as_ref(),
        };

        let variable = match value {
            ConstValue::String(text) if !is_static => session_variable(text),
            _ => None,
        };
        let session = |becomes| {
            variable
                .clone()
                .map(|variable| Preset::Session { variable, becomes })
        };
        let wrong = || format!("it is not a value of type {name}");
        match types.get(name).map(|ty| &ty.kind) {
            None if !BUILT_IN.contains(&name) => Err(format!("type {name} is not declared")),
            Some(Kind::Enum { values }) => match value {
                ConstValue::Enum(given) if values.contains_key(&**given) => {
                    Ok(Preset::Literal(value.clone()))
                }
                _ => session(Becomes::Enum(values.keys().cloned().collect())).ok_or_else(wrong),
            },
            Some(Kind::Input { fields }) => {
                let ConstValue::Object(given) = value else {
                    return Err(wrong());
                };
                if let Some((missing, _)) = fields.iter().find(|(name, def)| {
                    matches!(def.ty, TypeRef::NonNull(_))
                        && def.default.is_none()
                        && !given.contains_key(name.as_str())
                }) {
                    return Err(format!("{name} needs the field {missing:?}"));
                }
                given
                    .iter()
                    .map(|(field, value)| {
                        let def = fields
                            .get(&**field)
                            .ok_or_else(|| format!("{name} has no field \"{field}\""))?;
                        let value = Self::read(types, &def.ty, value, is_static)?;
                        Ok((field.to_string(), value))
                    })
                    .collect::<Result<_, String>>()
                    .map(Preset::Object)
            }
            // The built-in ones are not among the types.
            None | Some(Kind::Scalar) => {
                let becomes = match name {
                    "Int" => Becomes::Int,
                    "Float" => Becomes::Float,
                    "Boolean" => Becomes::Boolean,
                    _ => Becomes::Text,
                };
                if let Some(preset) = session(becomes) {
                    return Ok(preset);
                }
                let fits = match (name, value) {
                    ("Int", ConstValue::Number(n)) => {
                        n.as_i64().is_some_and(|n| i32::try_from(n).is_ok())
                    }
                    ("ID", ConstValue::Number(n)) => n.is_i64() || n.is_u64(),
                    ("Float", ConstValue::Number(_)) => true,
                    ("Boolean", ConstValue::Boolean(_)) => true,
                    ("String" | "ID", ConstValue::String(_)) => true,
                    ("Int" | "Float" | "Boolean" | "String" | "ID", _) => false,
                    // An object or a list would be for a scalar of the
                    // remote's own, and a session variable named inside one
                    // would go to the remote as its name.
                    (_, ConstValue::String(_) | ConstValue::Number(_) | ConstValue::Boolean(_)) => {
                        true
                    }
                    _ => false,
                };
                match fits {
                    true => Ok(Preset::Literal(value.clone())),
                    false => Err(wrong()),
                }
            }
            Some(_) => Err(format!("{name} is not an input type")),
        }
    }

    /// Write it as GraphQL, with the caller's session variables in it.
    ///
    /// One the caller does not have is an error and never a null, which most
    /// remotes would take as no restriction at all.
    pub(crate) fn write(&self, session: &Json, out: &mut String) -> Result<(), String> {
        let becomes = match self {
            Preset::Literal(value) => {
                return document::value(&value.clone().into_value(), out, &mut |_| {});
            }
            Preset::List(items) => {
                out.push('[');
                for item in items {
                    item.write(session, out)?;
                    out.push(' ');
                }
                out.push(']');
                return Ok(());
            }
            Preset::Object(fields) => {
                out.push('{');
                for (name, field) in fields {
                    out.push_str(name);
                    out.push_str(": ");
                    field.write(session, out)?;
                    out.push(' ');
                }
                out.push('}');
                return Ok(());
            }
            Preset::Session { variable, becomes } => {
                let text = session
                    .get(variable)
                    .and_then(Json::as_str)
                    .ok_or_else(|| format!("the session variable {variable:?} is needed"))?;
                becomes.read(text).ok_or_else(|| {
                    format!("the session variable {variable:?} is not of the type needed")
                })?
            }
        };
        out.push_str(&becomes);
        Ok(())
    }
}

impl Becomes {
    /// `text` as a GraphQL literal, or nothing if it is not of this type.
    fn read(&self, text: &str) -> Option<String> {
        match self {
            Becomes::Int => text.parse::<i32>().ok().map(|n| n.to_string()),
            Becomes::Float => serde_json::from_str::<serde_json::Number>(text)
                .ok()
                .map(|n| n.to_string()),
            Becomes::Boolean => matches!(text, "true" | "false").then(|| text.to_string()),
            Becomes::Text => Some(Json::from(text).to_string()),
            Becomes::Enum(values) => values.get(text).cloned(),
        }
    }
}
