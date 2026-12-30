//! What a template comes to: `Kriti/Eval.hs`.

use crate::error::{Error, ErrorKind, Position};
use crate::functions::{self, kind_of, sorted};
use crate::number::Decimal;
use crate::parser::{Is, Key, Node, Operator, Step};
use crate::Environment;
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::cell::Cell;
use std::cmp::Ordering;

/// What each value costs beside the text in it.
const VALUE: usize = 8;

/// Why a function has no answer.
#[derive(Debug)]
pub(crate) enum Fault {
    Message(String),
    /// There is nothing left to spend.
    Spent,
}

/// What an evaluation may still go through and make, in bytes or so.
pub(crate) struct Budget(Cell<usize>);

impl Budget {
    pub(crate) fn spend(&self, amount: usize) -> Result<(), Fault> {
        let left = self.0.get().checked_sub(amount).ok_or(Fault::Spent)?;
        self.0.set(left);
        Ok(())
    }

    /// Spend what it costs to copy `value`, before it is copied.
    pub(crate) fn spend_on(&self, value: &Value) -> Result<(), Fault> {
        self.spend(VALUE)?;
        match value {
            Value::Null | Value::Bool(_) => Ok(()),
            Value::Number(number) => self.spend(digits(number)),
            Value::String(text) => self.spend(text.len()),
            Value::Array(items) => items.iter().try_for_each(|item| self.spend_on(item)),
            Value::Object(fields) => fields.iter().try_for_each(|(key, value)| {
                self.spend(key.len())?;
                self.spend_on(value)
            }),
        }
    }
}

/// How long a number is, which `serde_json` may keep whole however many digits
/// a client gave it.
fn digits(number: &serde_json::Number) -> usize {
    match number.is_i64() || number.is_u64() {
        true => 0,
        false => number.to_string().len(),
    }
}

/// The variables of the `range`s around an expression, innermost first.
struct Scope<'s> {
    name: &'s str,
    value: &'s Value,
    outer: Option<&'s Scope<'s>>,
}

struct Evaluation<'s> {
    environment: &'s Environment<'s>,
    budget: Budget,
}

pub(crate) fn evaluate(node: &Node, environment: &Environment<'_>) -> Result<Value, Error> {
    let evaluation = Evaluation {
        environment,
        budget: Budget(Cell::new(environment.limit)),
    };
    let value = evaluation.value(node, None)?;
    evaluation.own(value, node.at)
}

impl<'s> Evaluation<'s> {
    fn fault(&self, fault: Fault, at: Position) -> Error {
        match fault {
            Fault::Message(message) => Error::new(ErrorKind::Function, at, message),
            Fault::Spent => Error::new(
                ErrorKind::Limit,
                at,
                "the template goes through or makes more than is allowed",
            ),
        }
    }

    fn spend(&self, amount: usize, at: Position) -> Result<(), Error> {
        self.budget.spend(amount).map_err(|e| self.fault(e, at))
    }

    fn own(&self, value: Cow<'_, Value>, at: Position) -> Result<Value, Error> {
        match value {
            Cow::Owned(value) => Ok(value),
            Cow::Borrowed(value) => {
                let paid = self.budget.spend_on(value);
                paid.map_err(|e| self.fault(e, at))?;
                Ok(value.clone())
            }
        }
    }

    fn owned(&self, node: &Node, scope: Option<&Scope<'_>>) -> Result<Value, Error> {
        let value = self.value(node, scope)?;
        self.own(value, node.at)
    }

    fn value<'v>(
        &'v self,
        node: &'v Node,
        scope: Option<&'v Scope<'v>>,
    ) -> Result<Cow<'v, Value>, Error> {
        self.spend(VALUE, node.at)?;
        Ok(match &node.is {
            Is::Literal(value) => Cow::Borrowed(value),
            Is::Text(parts) => Cow::Owned(self.text(parts, scope)?),
            Is::Array(items) => {
                let items = items.iter().map(|item| self.owned(item, scope));
                Cow::Owned(Value::Array(items.collect::<Result<_, _>>()?))
            }
            Is::Object(fields) => {
                let mut made = Map::new();
                for (key, value) in fields {
                    self.spend(key.len(), value.at)?;
                    made.insert(key.clone(), self.owned(value, scope)?);
                }
                Cow::Owned(Value::Object(made))
            }
            Is::Variable(name) => Cow::Borrowed(self.variable(name, node.at, scope)?),
            Is::Path(of, steps) => self.path(of, steps, scope)?,
            Is::If(branches, otherwise) => {
                for (condition, then) in branches {
                    let value = self.value(condition, scope)?;
                    match value.as_ref() {
                        Value::Bool(true) => return self.value(then, scope),
                        Value::Bool(false) => {}
                        value => return expected("a boolean", value, condition.at),
                    }
                }
                self.value(otherwise, scope)?
            }
            Is::Range {
                index,
                item,
                over,
                each,
            } => {
                let items = self.value(over, scope)?;
                let Value::Array(items) = items.as_ref() else {
                    return expected("an array", &items, over.at);
                };
                let mut made = Vec::new();
                for (at, value) in items.iter().enumerate() {
                    let at = Value::from(at as u64);
                    let item = Scope {
                        name: item,
                        value,
                        outer: scope,
                    };
                    // Innermost, and so the one that counts if both have one
                    // name.
                    let index = index.as_ref().map(|name| Scope {
                        name,
                        value: &at,
                        outer: Some(&item),
                    });
                    made.push(self.owned(each, Some(index.as_ref().unwrap_or(&item)))?);
                }
                Cow::Owned(Value::Array(made))
            }
            Is::Binary(Operator::Default, sides) => {
                let value = self.value(&sides.0, scope)?;
                match value.is_null() {
                    true => self.value(&sides.1, scope)?,
                    false => value,
                }
            }
            Is::Binary(operator, sides) => {
                Cow::Owned(Value::Bool(self.compare(*operator, sides, scope)?))
            }
            Is::Call(name, of) => {
                let given = self.value(of, scope)?;
                let made = match functions::call(name, &given, &self.budget) {
                    Some(made) => made,
                    None => match self.environment.get_function(name) {
                        Some(function) => function(&given).map_err(Fault::Message),
                        None => {
                            let message = format!("there is no function \"{name}\"");
                            return Err(Error::new(ErrorKind::Name, node.at, message));
                        }
                    },
                };
                let made = made.map_err(|e| match e {
                    Fault::Message(message) => Fault::Message(format!("{name}: {message}")),
                    Fault::Spent => Fault::Spent,
                });
                Cow::Owned(made.map_err(|e| self.fault(e, node.at))?)
            }
        })
    }

    fn variable<'v>(
        &'v self,
        name: &str,
        at: Position,
        mut scope: Option<&'v Scope<'v>>,
    ) -> Result<&'v Value, Error> {
        while let Some(inner) = scope {
            if inner.name == name {
                return Ok(inner.value);
            }
            scope = inner.outer;
        }
        match self.environment.get(name) {
            Some(Some(value)) => Ok(value),
            Some(None) => Err(Error::new(
                ErrorKind::Limit,
                at,
                format!("the value of \"{name}\" is nested too deep"),
            )),
            None => Err(Error::new(
                ErrorKind::Name,
                at,
                format!("there is no variable \"{name}\""),
            )),
        }
    }

    /// A string with templates in it. What is not text goes in as JSON.
    fn text(&self, parts: &[Node], scope: Option<&Scope<'_>>) -> Result<Value, Error> {
        let mut text = String::new();
        for part in parts {
            let value = self.value(part, scope)?;
            match value.as_ref() {
                Value::String(more) => {
                    self.spend(more.len(), part.at)?;
                    text.push_str(more);
                }
                value => {
                    let paid = self.budget.spend_on(value);
                    paid.map_err(|e| self.fault(e, part.at))?;
                    write(value, &mut text);
                }
            }
        }
        Ok(Value::String(text))
    }

    fn path<'v>(
        &'v self,
        of: &'v Node,
        steps: &'v [Step],
        scope: Option<&'v Scope<'v>>,
    ) -> Result<Cow<'v, Value>, Error> {
        let mut found = self.value(of, scope);
        for step in steps {
            found = match step {
                Step::Required(key) => match found {
                    Ok(value) => self.required(value, key, scope),
                    Err(e) => Err(e),
                },
                Step::Optional(at, keys) => {
                    // An error before it is a null, whatever it was. Not one
                    // that says to stop.
                    let value = match found {
                        Err(e) if e.kind == ErrorKind::Limit => return Err(e),
                        Err(_) => Cow::Owned(Value::Null),
                        Ok(value) => value,
                    };
                    self.optional(value, keys, *at, scope)
                }
            };
        }
        found
    }

    fn required<'v>(
        &'v self,
        value: Cow<'v, Value>,
        key: &'v Key,
        scope: Option<&'v Scope<'v>>,
    ) -> Result<Cow<'v, Value>, Error> {
        let missing = |at, message: String| Err(Error::new(ErrorKind::Attribute, at, message));
        let (at, computed);
        let key = match key {
            Key::Named(at, key) => {
                let found = match value.as_ref() {
                    Value::Object(_) => within(value, |value| value.get(key.as_str())),
                    // Kriti asks for a whole number after `['a']` and for an
                    // object after `.a`; either way this is not one.
                    other => return expected("an object", other, *at),
                };
                return match found {
                    Some(found) => Ok(found),
                    None => missing(*at, format!("the object has no \"{key}\"")),
                };
            }
            Key::Computed(node) => {
                at = node.at;
                computed = self.value(node, scope)?;
                computed.as_ref()
            }
        };
        match (value.as_ref(), key) {
            (Value::Object(_), Value::String(key)) => {
                match within(value, |value| value.get(key.as_str())) {
                    Some(found) => Ok(found),
                    // The key may be out of the data, so it is not named.
                    None => missing(at, "the object has no such key".to_string()),
                }
            }
            (Value::Object(_), key) => expected("a string", key, at),
            (Value::Array(_), Value::Number(number)) => {
                let Some(index) = Decimal::of(number).as_index() else {
                    let message = "expected a whole number".to_string();
                    return Err(Error::new(ErrorKind::Type, at, message));
                };
                let index = usize::try_from(index).ok();
                match index.and_then(|index| within(value, |value| value.get(index))) {
                    Some(found) => Ok(found),
                    None => {
                        let message = "the array has no such item".to_string();
                        Err(Error::new(ErrorKind::Index, at, message))
                    }
                }
            }
            (Value::Array(_), key) => expected("a whole number", key, at),
            (other, _) => expected("an object or an array", other, at),
        }
    }

    /// All of `keys` in turn, and null as soon as one is not there.
    fn optional<'v>(
        &'v self,
        value: Cow<'v, Value>,
        keys: &'v [Key],
        at: Position,
        scope: Option<&'v Scope<'v>>,
    ) -> Result<Cow<'v, Value>, Error> {
        // A key that is an error is one even if nothing is looked up by it.
        let mut computed = Vec::with_capacity(keys.len());
        for key in keys {
            computed.push(match key {
                Key::Named(_, key) => Cow::Owned(Value::String(key.clone())),
                Key::Computed(node) => self.value(node, scope)?,
            });
        }
        match value.as_ref() {
            Value::Object(_) | Value::Array(_) | Value::Null => {}
            // Without a key too: `"a"?` is an error in Kriti.
            other => return expected("an object, an array or null", other, at),
        }
        let mut found = value;
        for key in &computed {
            let next = within(found, |value| match (value, key.as_ref()) {
                (Value::Object(fields), Value::String(key)) => fields.get(key),
                (Value::Array(items), Value::Number(index)) => {
                    let index = Decimal::of(index).as_index()?;
                    items.get(usize::try_from(index).ok()?)
                }
                _ => None,
            });
            match next {
                Some(next) => found = next,
                None => return Ok(Cow::Owned(Value::Null)),
            }
        }
        Ok(found)
    }

    fn compare(
        &self,
        operator: Operator,
        sides: &(Node, Node),
        scope: Option<&Scope<'_>>,
    ) -> Result<bool, Error> {
        // Both, always: `false && nonsense` is an error in Kriti.
        let left = self.value(&sides.0, scope)?;
        let right = self.value(&sides.1, scope)?;
        let order = || {
            let order = self.order(&left, &right);
            order.map_err(|e| self.fault(e, sides.0.at))
        };
        Ok(match operator {
            Operator::Equal => order()?.is_eq(),
            Operator::NotEqual => order()?.is_ne(),
            Operator::Less => order()?.is_lt(),
            Operator::Greater => order()?.is_gt(),
            Operator::LessOrEqual => order()?.is_le(),
            Operator::GreaterOrEqual => order()?.is_ge(),
            Operator::And | Operator::Or => match (left.as_ref(), right.as_ref()) {
                (Value::Bool(left), Value::Bool(right)) => match operator {
                    Operator::And => *left && *right,
                    _ => *left || *right,
                },
                (Value::Bool(_), other) => return expected("a boolean", other, sides.1.at),
                (other, _) => return expected("a boolean", other, sides.0.at),
            },
            Operator::In => match (left.as_ref(), right.as_ref()) {
                (Value::String(key), Value::Object(fields)) => fields.contains_key(key),
                (other, Value::Object(_)) => return expected("a string", other, sides.0.at),
                (left, Value::Array(items)) => {
                    for item in items {
                        let order = self.order(left, item);
                        if order.map_err(|e| self.fault(e, sides.0.at))?.is_eq() {
                            return Ok(true);
                        }
                    }
                    false
                }
                (_, other) => return expected("an array or an object", other, sides.1.at),
            },
            // Seen to where the right side is not always evaluated.
            Operator::Default => false,
        })
    }

    /// Any two values have an order, which is aeson's: objects, arrays,
    /// strings, numbers, booleans, null.
    fn order(&self, left: &Value, right: &Value) -> Result<Ordering, Fault> {
        self.budget.spend(VALUE)?;
        let rank = |value: &Value| match value {
            Value::Object(_) => 0,
            Value::Array(_) => 1,
            Value::String(_) => 2,
            Value::Number(_) => 3,
            Value::Bool(_) => 4,
            Value::Null => 5,
        };
        Ok(match (left, right) {
            (Value::Bool(left), Value::Bool(right)) => left.cmp(right),
            (Value::Number(left), Value::Number(right)) => {
                self.budget.spend(digits(left) + digits(right))?;
                Decimal::of(left).compare(&Decimal::of(right))
            }
            (Value::String(left), Value::String(right)) => {
                self.budget.spend(left.len().min(right.len()))?;
                left.cmp(right)
            }
            (Value::Array(left), Value::Array(right)) => {
                for (left, right) in left.iter().zip(right) {
                    let order = self.order(left, right)?;
                    if order.is_ne() {
                        return Ok(order);
                    }
                }
                left.len().cmp(&right.len())
            }
            (Value::Object(left), Value::Object(right)) => {
                // For the sorting.
                self.budget.spend(VALUE * (left.len() + right.len()))?;
                for ((key, value), (other_key, other)) in sorted(left).iter().zip(sorted(right)) {
                    self.budget.spend(key.len().min(other_key.len()))?;
                    let order = match key.as_str().cmp(other_key) {
                        Ordering::Equal => self.order(value, other)?,
                        order => order,
                    };
                    if order.is_ne() {
                        return Ok(order);
                    }
                }
                left.len().cmp(&right.len())
            }
            _ => rank(left).cmp(&rank(right)),
        })
    }
}

/// What `find` finds in `value`, without a copy of the whole of it.
fn within<'v>(
    value: Cow<'v, Value>,
    find: impl for<'a> FnOnce(&'a Value) -> Option<&'a Value>,
) -> Option<Cow<'v, Value>> {
    match value {
        Cow::Borrowed(value) => find(value).map(Cow::Borrowed),
        Cow::Owned(value) => find(&value).cloned().map(Cow::Owned),
    }
}

fn expected<T>(needed: &str, found: &Value, at: Position) -> Result<T, Error> {
    let message = format!("expected {needed} and found {}", kind_of(found));
    Err(Error::new(ErrorKind::Type, at, message))
}

/// `value` as aeson writes it: no spaces, keys in order, and numbers its way.
/// What a string is given this for is text to whoever reads it, so the form
/// counts.
fn write(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
        Value::Number(number) => out.push_str(&Decimal::of(number).write()),
        Value::String(text) => write_text(text, out),
        Value::Array(items) => {
            out.push('[');
            for (at, item) in items.iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                write(item, out);
            }
            out.push(']');
        }
        Value::Object(fields) => {
            out.push('{');
            for (at, (key, value)) in sorted(fields).into_iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                write_text(key, out);
                out.push(':');
                write(value, out);
            }
            out.push('}');
        }
    }
}

fn write_text(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0'..='\u{1f}' => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            _ => out.push(c),
        }
    }
    out.push('"');
}
