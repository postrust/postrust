//! The functions every template has: `Kriti/CustomFunctions.hs`.

use crate::eval::{Budget, Fault};
use crate::number::Decimal;
use serde_json::{Map, Value};

/// What `value` is called in a message.
pub(crate) fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

fn needs<T>(needed: &str, value: &Value) -> Result<T, Fault> {
    Err(Fault::Message(format!(
        "it takes {needed} and was given {}",
        kind_of(value)
    )))
}

/// Call the function `name`. `None` if there is no such function.
///
/// What a function goes through or makes is paid for out of `budget` first,
/// since a template can call one for each item of a list.
pub(crate) fn call(name: &str, value: &Value, budget: &Budget) -> Option<Result<Value, Fault>> {
    Some(match name {
        "not" => match value {
            Value::Bool(value) => Ok(Value::Bool(!value)),
            _ => needs("a boolean", value),
        },
        "empty" => empty(value, budget),
        "size" => size(value, budget),
        "inverse" => inverse(value, budget),
        "head" => head(value, budget),
        "tail" => tail(value, budget),
        "toCaseFold" => text(value, budget, |text| {
            let mut folded = String::with_capacity(text.len());
            text.chars().for_each(|c| fold(c, &mut folded));
            folded
        }),
        // By character and not with `str::to_lowercase`, which writes a sigma
        // at the end of a word in another way than Haskell's `toLower`.
        "toLower" => text(value, budget, |text| {
            text.chars().flat_map(char::to_lowercase).collect()
        }),
        "toUpper" => text(value, budget, |text| {
            text.chars().flat_map(char::to_uppercase).collect()
        }),
        "toTitle" => text(value, budget, title),
        "escapeUri" => text(value, budget, escape_uri),
        "fromPairs" => from_pairs(value, budget),
        "toPairs" => to_pairs(value, budget),
        "removeNulls" => remove_nulls(value, budget),
        "concat" => concat(value, budget),
        _ => return None,
    })
}

fn text(value: &Value, budget: &Budget, make: impl FnOnce(&str) -> String) -> Result<Value, Fault> {
    let Value::String(text) = value else {
        return needs("a string", value);
    };
    budget.spend(text.len())?;
    let made = make(text);
    budget.spend(made.len())?;
    Ok(Value::String(made))
}

fn empty(value: &Value, budget: &Budget) -> Result<Value, Fault> {
    let is_empty = match value {
        Value::Null => true,
        Value::Bool(_) => return needs("anything but a boolean", value),
        Value::Number(number) => Decimal::of(number).is_zero(),
        Value::String(text) => {
            budget.spend(text.len())?;
            text.trim().is_empty()
        }
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
    };
    Ok(Value::Bool(is_empty))
}

fn size(value: &Value, budget: &Budget) -> Result<Value, Fault> {
    let size = match value {
        Value::Null => 0,
        Value::Bool(value) => usize::from(*value),
        Value::Number(_) => return Ok(value.clone()),
        Value::String(text) => {
            budget.spend(text.len())?;
            text.chars().count()
        }
        Value::Array(items) => items.len(),
        Value::Object(fields) => fields.len(),
    };
    Ok(Value::from(size as u64))
}

fn inverse(value: &Value, budget: &Budget) -> Result<Value, Fault> {
    budget.spend_on(value)?;
    Ok(match value {
        Value::Null | Value::Object(_) => value.clone(),
        Value::Bool(value) => Value::Bool(!value),
        Value::Number(number) => match Decimal::of(number).inverse() {
            Some(inverse) => Value::Number(inverse),
            None => {
                let message = "one divided by this number has no end";
                return Err(Fault::Message(message.to_string()));
            }
        },
        Value::String(text) => Value::String(text.chars().rev().collect()),
        Value::Array(items) => Value::Array(items.iter().rev().cloned().collect()),
    })
}

fn head(value: &Value, budget: &Budget) -> Result<Value, Fault> {
    let first = match value {
        Value::Array(items) => items.first().cloned(),
        Value::String(text) => text.chars().next().map(|c| Value::String(c.to_string())),
        _ => return needs("an array or a string", value),
    };
    match first {
        Some(first) => {
            budget.spend_on(&first)?;
            Ok(first)
        }
        None => Err(nothing_in(value)),
    }
}

/// Kriti fails on an empty one with an exception rather than an error.
fn tail(value: &Value, budget: &Budget) -> Result<Value, Fault> {
    budget.spend_on(value)?;
    match value {
        Value::Array(items) => match items.split_first() {
            Some((_, rest)) => Ok(Value::Array(rest.to_vec())),
            None => Err(nothing_in(value)),
        },
        Value::String(text) => {
            let mut chars = text.chars();
            match chars.next() {
                Some(_) => Ok(Value::String(chars.as_str().to_string())),
                None => Err(nothing_in(value)),
            }
        }
        _ => needs("an array or a string", value),
    }
}

fn nothing_in(value: &Value) -> Fault {
    Fault::Message(format!(
        "it was given {} with nothing in it",
        kind_of(value)
    ))
}

/// In the order of the keys, which is not the order `serde_json` has them in
/// if it is built to keep the document's.
pub(crate) fn sorted(fields: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut fields: Vec<_> = fields.iter().collect();
    fields.sort_by_key(|(key, _)| *key);
    fields
}

fn to_pairs(value: &Value, budget: &Budget) -> Result<Value, Fault> {
    let Value::Object(fields) = value else {
        return needs("an object", value);
    };
    budget.spend_on(value)?;
    let pair = |(key, value): (&String, &Value)| {
        Value::Array(vec![Value::String(key.clone()), value.clone()])
    };
    Ok(Value::Array(sorted(fields).into_iter().map(pair).collect()))
}

fn from_pairs(value: &Value, budget: &Budget) -> Result<Value, Fault> {
    let Value::Array(pairs) = value else {
        return needs("an array of pairs", value);
    };
    budget.spend_on(value)?;
    let mut fields = Map::new();
    for pair in pairs {
        match pair.as_array().map(Vec::as_slice) {
            Some([Value::String(key), value]) => {
                fields.insert(key.clone(), value.clone());
            }
            _ => {
                let message = "it takes an array of pairs, each an array of a string and a value";
                return Err(Fault::Message(message.to_string()));
            }
        }
    }
    Ok(Value::Object(fields))
}

fn remove_nulls(value: &Value, budget: &Budget) -> Result<Value, Fault> {
    let Value::Array(items) = value else {
        return needs("an array", value);
    };
    budget.spend_on(value)?;
    let left = items.iter().filter(|item| !item.is_null()).cloned();
    Ok(Value::Array(left.collect()))
}

/// Arrays, strings or objects, whichever they all are. Of a key that more
/// than one object has, the last counts.
fn concat(value: &Value, budget: &Budget) -> Result<Value, Fault> {
    let Value::Array(all) = value else {
        return needs("an array", value);
    };
    budget.spend_on(value)?;
    // None at all are none of any type, and Kriti tries arrays first.
    if let Some(arrays) = all.iter().map(Value::as_array).collect::<Option<Vec<_>>>() {
        return Ok(Value::Array(
            arrays.into_iter().flatten().cloned().collect(),
        ));
    }
    if let Some(texts) = all.iter().map(Value::as_str).collect::<Option<Vec<_>>>() {
        return Ok(Value::String(texts.concat()));
    }
    if let Some(objects) = all.iter().map(Value::as_object).collect::<Option<Vec<_>>>() {
        let fields = objects.into_iter().flatten();
        let fields = fields.map(|(key, value)| (key.clone(), value.clone()));
        return Ok(Value::Object(fields.collect()));
    }
    let message = "it takes an array of only arrays, only strings or only objects";
    Err(Fault::Message(message.to_string()))
}

/// Everything but RFC 3986's unreserved characters, as UTF-8.
fn escape_uri(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                escaped.push(char::from(byte));
            }
            _ => escaped.push_str(&format!("%{byte:02X}")),
        }
    }
    escaped
}

/// Unicode's full case folding, which the standard library does not have:
/// upper case and then lower case, but for the characters where that is not
/// it. Compared with Python's `str.casefold` for every character of Unicode 15.
fn fold(c: char, out: &mut String) {
    match c {
        // A dotless i is not an i.
        '\u{131}' => out.push(c),
        // The capital of the sharp s, whose own capital is two letters.
        '\u{1e9e}' => out.push_str("ss"),
        // Cherokee folds to its capitals, which were there first.
        '\u{13a0}'..='\u{13f5}' => out.push(c),
        '\u{13f8}'..='\u{13fd}' | '\u{ab70}'..='\u{abbf}' => out.extend(c.to_uppercase()),
        _ => out.extend(c.to_uppercase().flat_map(char::to_lowercase)),
    }
}

/// Haskell's `Data.Text.toTitle`: of what stands between spaces, everything up
/// to the first letter in title case, and the rest in lower case.
fn title(text: &str) -> String {
    let mut after_letter = false;
    let mut titled = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_whitespace() {
            after_letter = false;
            titled.push(c);
        } else if after_letter {
            titled.extend(c.to_lowercase());
        } else {
            after_letter = c.is_alphabetic();
            title_case(c, &mut titled);
        }
    }
    titled
}

fn title_case(c: char, out: &mut String) {
    match c {
        // Two letters in one character, of which there is one with only the
        // first a capital.
        '\u{1c4}'..='\u{1c6}' => out.push('\u{1c5}'),
        '\u{1c7}'..='\u{1c9}' => out.push('\u{1c8}'),
        '\u{1ca}'..='\u{1cc}' => out.push('\u{1cb}'),
        '\u{1f1}'..='\u{1f3}' => out.push('\u{1f2}'),
        '\u{149}' => out.extend(c.to_uppercase()),
        // Greek with an iota below, which stays below a first letter.
        '\u{1f80}'..='\u{1faf}' => out.extend(char::from_u32(u32::from(c) | 8)),
        '\u{1fb3}' | '\u{1fbc}' => out.push('\u{1fbc}'),
        '\u{1fc3}' | '\u{1fcc}' => out.push('\u{1fcc}'),
        '\u{1ff3}' | '\u{1ffc}' => out.push('\u{1ffc}'),
        '\u{1fb2}' | '\u{1fb4}' | '\u{1fb7}' | '\u{1fc2}' | '\u{1fc4}' | '\u{1fc7}'
        | '\u{1ff2}' | '\u{1ff4}' | '\u{1ff7}' => {
            let below = |c| if c == '\u{399}' { '\u{345}' } else { c };
            out.extend(c.to_uppercase().map(below));
        }
        // Georgian has capitals and does not start words with them.
        '\u{10d0}'..='\u{10fa}' | '\u{10fd}'..='\u{10ff}' => out.push(c),
        _ => {
            let mut upper = c.to_uppercase();
            out.extend(upper.next());
            out.extend(upper.flat_map(char::to_lowercase));
        }
    }
}
