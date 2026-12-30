//! Reading JSON the way the metadata means it.
//!
//! Hasura writes "nothing" several ways: the key left out, `null`, and an
//! empty list or object. These helpers answer all of them alike, so that the
//! translation asks one question.

use serde_json::{Map, Value};

/// The object under `key`, if there is one.
pub(crate) fn object<'a>(of: &'a Value, key: &str) -> Option<&'a Map<String, Value>> {
    of.get(key).and_then(Value::as_object)
}

/// The list under `key`; no list is an empty one.
pub(crate) fn list<'a>(of: &'a Value, key: &str) -> &'a [Value] {
    of.get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

/// The text under `key`. An empty string is text: for a comment it says "no
/// description", which is not the same as saying nothing.
pub(crate) fn text<'a>(of: &'a Value, key: &str) -> Option<&'a str> {
    of.get(key).and_then(Value::as_str)
}

/// The name under `key`. An empty one names nothing.
pub(crate) fn name<'a>(of: &'a Value, key: &str) -> Option<&'a str> {
    text(of, key).filter(|name| !name.is_empty())
}

/// Whether a value says anything: not `null`, `false`, zero or empty.
pub(crate) fn says_something(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// A table or function, which Hasura writes as a bare name or as
/// `{schema, name}`. `None` where it names nothing.
pub(crate) fn qualified(value: Option<&Value>, default_schema: &str) -> Option<(String, String)> {
    let value = value?;
    let (schema, name) = match value {
        Value::String(bare) => (default_schema, bare.as_str()),
        Value::Object(_) => (
            name(value, "schema").unwrap_or(default_schema),
            name(value, "name")?,
        ),
        _ => return None,
    };
    (!name.is_empty()).then(|| (schema.to_string(), name.to_string()))
}
