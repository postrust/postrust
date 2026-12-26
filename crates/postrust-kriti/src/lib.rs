//! The [Kriti](https://github.com/hasura/kriti-lang) template language: a
//! template and some JSON make other JSON. Hasura's REST connectors for
//! actions and events are written in it.
//!
//! ```
//! use postrust_kriti::{Environment, Template};
//! use serde_json::json;
//!
//! let template = Template::parse(
//!     r##"{"name": {{ $body.name }}, "tags": {{ range _, x := $body?.tags ?? [] }} "#{{ x }}" {{ end }}}"##,
//! )?;
//! let body = json!({"name": "Ada", "tags": ["a", "b"]});
//! let environment = Environment::new().variable("$body", &body);
//! assert_eq!(
//!     template.evaluate(&environment)?,
//!     json!({"name": "Ada", "tags": ["#a", "#b"]})
//! );
//! # Ok::<(), postrust_kriti::Error>(())
//! ```
//!
//! A template is parsed once and evaluated as often as it is needed. Neither
//! panics, and both are bounded: how deep a template or a value may be nested,
//! and how much one evaluation may go through and make. The language has no
//! other way not to end.
//!
//! What it does is what the version does that Hasura graphql-engine 2.48.1 is
//! built with. The crate's README has the language, and the few differences.

#![warn(missing_docs)]
#![forbid(unsafe_code)]

mod error;
mod eval;
mod functions;
mod lexer;
mod number;
mod parser;

pub use error::{Error, ErrorKind, Position};

use serde_json::Value;
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::fmt;

/// What an evaluation may go through and make unless told otherwise.
pub const DEFAULT_LIMIT: usize = 32 * 1024 * 1024;

/// How deep the value of a variable may be nested. Beyond what `serde_json`
/// reads, which is 128, for what is put around a document.
pub const MAX_VALUE_DEPTH: usize = 256;

/// A template that was parsed.
///
/// `Debug` does not show it: one for a header may hold a credential.
#[derive(Clone)]
pub struct Template {
    root: parser::Node,
    variables: BTreeSet<String>,
    /// Whether the source had a quote put before it, which is in every
    /// position on its first line.
    quoted: bool,
}

impl fmt::Debug for Template {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<template>")
    }
}

impl Template {
    /// Parse a template of any value, written as JSON with `{{ }}` in it.
    pub fn parse(source: &str) -> Result<Self, Error> {
        let (root, variables) = parser::parse(source)?;
        Ok(Template {
            root,
            variables,
            quoted: false,
        })
    }

    /// Parse the inside of a string: `text` as it would be between two double
    /// quotes. Hasura has a URL, a header and a query parameter written so.
    ///
    /// Its value is a string, unless `text` has a quote in it that is not
    /// escaped and what is around that is an expression too.
    pub fn parse_text(text: &str) -> Result<Self, Error> {
        match parser::parse(&format!("\"{text}\"")) {
            Ok((root, variables)) => Ok(Template {
                root,
                variables,
                quoted: true,
            }),
            Err(e) => Err(without_the_quote(e)),
        }
    }

    /// Whether the variable `name` is anywhere in the template, so that one
    /// that is costly to make need not be. True as well for a `range` that
    /// calls its own item by that name.
    pub fn mentions(&self, name: &str) -> bool {
        self.variables.contains(name)
    }

    /// What the template comes to in `environment`.
    pub fn evaluate(&self, environment: &Environment<'_>) -> Result<Value, Error> {
        eval::evaluate(&self.root, environment).map_err(|e| match self.quoted {
            true => without_the_quote(e),
            false => e,
        })
    }
}

/// The place whoever wrote the text knows, who wrote no quote.
fn without_the_quote(mut e: Error) -> Error {
    if e.position.line == 1 {
        e.position.column = e.position.column.saturating_sub(1).max(1);
    }
    e
}

type Function<'e> = Box<dyn Fn(&Value) -> Result<Value, String> + Send + Sync + 'e>;

/// What a template can name: variables and functions.
pub struct Environment<'e> {
    /// `None` for one that is nested too deep.
    variables: HashMap<String, Option<Cow<'e, Value>>>,
    functions: HashMap<String, Function<'e>>,
    limit: usize,
}

impl Default for Environment<'_> {
    fn default() -> Self {
        Self::new()
    }
}

/// Without the values.
impl fmt::Debug for Environment<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Environment")
            .field("variables", &self.variables.keys())
            .field("functions", &self.functions.keys())
            .field("limit", &self.limit)
            .finish()
    }
}

impl<'e> Environment<'e> {
    /// One with the functions of the language alone.
    pub fn new() -> Self {
        Environment {
            variables: HashMap::new(),
            functions: HashMap::new(),
            limit: DEFAULT_LIMIT,
        }
    }

    /// Set a variable. `name` is all of it: `$body`, with the `$`.
    ///
    /// Using one that is nested deeper than [`MAX_VALUE_DEPTH`] is an error of
    /// the template that does.
    pub fn variable(mut self, name: impl Into<String>, value: impl Into<Shared<'e>>) -> Self {
        let value = value.into().0;
        let value = (!is_deeper(&value, MAX_VALUE_DEPTH)).then_some(value);
        self.variables.insert(name.into(), value);
        self
    }

    /// Add a function, which takes one value as every function does. One of
    /// the language's own cannot be replaced, as in Hasura.
    ///
    /// An `Err` is the message of the [`Error`], after the function's name.
    /// Leave values out of it: errors are logged.
    pub fn function(
        mut self,
        name: impl Into<String>,
        function: impl Fn(&Value) -> Result<Value, String> + Send + Sync + 'e,
    ) -> Self {
        self.functions.insert(name.into(), Box::new(function));
        self
    }

    /// How much one evaluation may go through and make, in bytes or so:
    /// [`DEFAULT_LIMIT`] unless given. A `range` in a `range` over a list that
    /// a client sent would otherwise be as much as the client likes.
    pub fn limit(mut self, bytes: usize) -> Self {
        self.limit = bytes;
        self
    }

    fn get(&self, name: &str) -> Option<Option<&Value>> {
        self.variables.get(name).map(Option::as_deref)
    }

    fn get_function(&self, name: &str) -> Option<&Function<'e>> {
        self.functions.get(name)
    }
}

/// A value of a variable, owned or borrowed: `Value`, `&Value` and `&str` each
/// make one.
pub struct Shared<'e>(Cow<'e, Value>);

impl From<Value> for Shared<'_> {
    fn from(value: Value) -> Self {
        Shared(Cow::Owned(value))
    }
}

impl<'e> From<&'e Value> for Shared<'e> {
    fn from(value: &'e Value) -> Self {
        Shared(Cow::Borrowed(value))
    }
}

impl From<&str> for Shared<'_> {
    fn from(text: &str) -> Self {
        Shared(Cow::Owned(Value::String(text.to_string())))
    }
}

/// Without calling itself, since how deep it is is the question.
fn is_deeper(value: &Value, limit: usize) -> bool {
    let mut left = vec![(value, 1)];
    while let Some((value, depth)) = left.pop() {
        if depth > limit {
            return true;
        }
        match value {
            Value::Array(items) => left.extend(items.iter().map(|item| (item, depth + 1))),
            Value::Object(fields) => left.extend(fields.values().map(|item| (item, depth + 1))),
            _ => {}
        }
    }
    false
}

/// The README's examples, compiled with the documentation tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;
