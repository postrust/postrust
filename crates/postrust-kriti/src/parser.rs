//! A template's syntax tree: `Kriti/Parser/Grammar.y`.
//!
//! Three things about the grammar are easy to miss, and are as they are in
//! Kriti:
//!
//! - an operator stands between two *atoms*, so `a && b && c` needs
//!   parentheses;
//! - a function's call is not an atom, so `size(x) > 1` is `(size(x)) > 1`;
//! - `not` takes all that follows it: `not(a) && b` is `not ((a) && b)`.

use crate::error::{Error, ErrorKind, Position};
use crate::lexer::{tokens, Token, STRING_BEGIN, STRING_END};
use serde_json::Value;
use std::collections::BTreeSet;

/// How deep a template may be nested. Both this parser and the evaluation
/// call themselves for each level, and running out of stack ends the process.
pub(crate) const MAX_DEPTH: usize = 128;

/// Names that are never a variable, nor a key after a dot.
const KEYWORDS: &[&str] = &["if", "elif", "else", "end", "null", "range", "in", "not"];

#[derive(Debug, Clone)]
pub(crate) struct Node {
    pub(crate) at: Position,
    pub(crate) is: Is,
}

#[derive(Debug, Clone)]
pub(crate) enum Is {
    /// A value as it is written.
    Literal(Value),
    /// A string with templates in it.
    Text(Vec<Node>),
    Array(Vec<Node>),
    Object(Vec<(String, Node)>),
    Variable(String),
    /// What is looked up in something, step by step. A list and not a node in
    /// a node, so that a long path is not deep.
    Path(Box<Node>, Vec<Step>),
    /// The conditions with what each gives, and what is given without any.
    If(Vec<(Node, Node)>, Box<Node>),
    Range {
        index: Option<String>,
        item: String,
        over: Box<Node>,
        each: Box<Node>,
    },
    Binary(Operator, Box<(Node, Node)>),
    Call(String, Box<Node>),
}

#[derive(Debug, Clone)]
pub(crate) enum Step {
    /// `.a`, `['a']` or `[a]`: an error where there is no such thing.
    Required(Key),
    /// `?` and all the keys up to the next: null where one is not there, and
    /// where what is before it is an error.
    Optional(Position, Vec<Key>),
}

#[derive(Debug, Clone)]
pub(crate) enum Key {
    Named(Position, String),
    Computed(Node),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operator {
    Equal,
    NotEqual,
    Less,
    Greater,
    LessOrEqual,
    GreaterOrEqual,
    And,
    Or,
    In,
    Default,
}

/// A parsed template, and the names of the variables in it.
pub(crate) fn parse(source: &str) -> Result<(Node, BTreeSet<String>), Error> {
    let (tokens, end) = tokens(source)?;
    let mut parser = Parser {
        tokens,
        next: 0,
        end,
        depth: 0,
        variables: BTreeSet::new(),
    };
    let node = parser.expression()?;
    match parser.peek() {
        None => Ok((node, parser.variables)),
        Some(_) => parser.unexpected("the end of the template"),
    }
}

struct Parser {
    tokens: Vec<(Token, Position)>,
    next: usize,
    end: Position,
    depth: usize,
    variables: BTreeSet<String>,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.peek_at(0)
    }

    fn peek_at(&self, ahead: usize) -> Option<&Token> {
        self.tokens.get(self.next + ahead).map(|(token, _)| token)
    }

    /// Where the next token is.
    fn at(&self) -> Position {
        self.tokens.get(self.next).map_or(self.end, |(_, at)| *at)
    }

    /// Nothing that is quoted is repeated: a header's template may have a
    /// credential in it.
    fn unexpected<T>(&self, expected: &str) -> Result<T, Error> {
        let found = match self.peek() {
            None => "the end of the template".to_string(),
            Some(Token::Symbol(symbol @ (STRING_BEGIN | STRING_END))) => symbol.to_string(),
            Some(Token::Symbol(symbol)) => format!("\"{symbol}\""),
            Some(Token::Text(_)) => "text".to_string(),
            Some(Token::Name(name)) => format!("\"{name}\""),
            Some(Token::Number(_)) => "a number".to_string(),
            Some(Token::Bool(value)) => format!("\"{value}\""),
        };
        Err(Error::new(
            ErrorKind::Parse,
            self.at(),
            format!("expected {expected} and found {found}"),
        ))
    }

    fn is_symbol(&self, symbol: &str) -> bool {
        matches!(self.peek(), Some(Token::Symbol(found)) if *found == symbol)
    }

    /// Take `symbol` if it is next.
    fn skip(&mut self, symbol: &str) -> bool {
        let found = self.is_symbol(symbol);
        if found {
            self.next += 1;
        }
        found
    }

    fn symbol(&mut self, symbol: &str) -> Result<(), Error> {
        match self.skip(symbol) {
            true => Ok(()),
            false if symbol == STRING_END => self.unexpected(symbol),
            false => self.unexpected(&format!("\"{symbol}\"")),
        }
    }

    fn is_name_at(&self, ahead: usize, name: &str) -> bool {
        matches!(self.peek_at(ahead), Some(Token::Name(found)) if found == name)
    }

    fn keyword(&mut self, name: &str) -> Result<(), Error> {
        match self.is_name_at(0, name) {
            true => {
                self.next += 1;
                Ok(())
            }
            false => self.unexpected(&format!("\"{name}\"")),
        }
    }

    /// A name that is no keyword.
    fn name(&mut self, expected: &str) -> Result<String, Error> {
        match self.peek() {
            Some(Token::Name(name)) if !KEYWORDS.contains(&name.as_str()) => {
                let name = name.clone();
                self.next += 1;
                Ok(name)
            }
            _ => self.unexpected(expected),
        }
    }

    /// Read something one level further down.
    fn nested(&mut self, read: fn(&mut Self) -> Result<Node, Error>) -> Result<Node, Error> {
        if self.depth >= MAX_DEPTH {
            return Err(Error::new(
                ErrorKind::Limit,
                self.at(),
                format!("the template is nested more than {MAX_DEPTH} levels deep"),
            ));
        }
        self.depth += 1;
        let node = read(self);
        self.depth -= 1;
        node
    }

    fn expression(&mut self) -> Result<Node, Error> {
        self.nested(Self::expression_here)
    }

    fn expression_here(&mut self) -> Result<Node, Error> {
        let at = self.at();
        if self.is_symbol("{{") && !self.is_name_at(1, "if") && !self.is_name_at(1, "range") {
            self.next += 1;
            let within = self.expression()?;
            self.symbol("}}")?;
            return Ok(within);
        }
        if self.is_name_at(0, "not") {
            self.next += 1;
            let of = self.expression()?;
            let is = Is::Call("not".to_string(), Box::new(of));
            return Ok(Node { at, is });
        }
        if let (Some(Token::Name(name)), Some(Token::Symbol("("))) = (self.peek(), self.peek_at(1))
        {
            if !KEYWORDS.contains(&name.as_str()) {
                let name = name.clone();
                self.next += 2;
                let of = self.expression()?;
                self.symbol(")")?;
                let is = Is::Call(name, Box::new(of));
                return Ok(Node { at, is });
            }
        }
        let left = self.atom()?;
        let operator = match self.peek() {
            Some(Token::Symbol("==")) => Operator::Equal,
            Some(Token::Symbol("!=")) => Operator::NotEqual,
            Some(Token::Symbol("<")) => Operator::Less,
            Some(Token::Symbol(">")) => Operator::Greater,
            Some(Token::Symbol("<=")) => Operator::LessOrEqual,
            Some(Token::Symbol(">=")) => Operator::GreaterOrEqual,
            Some(Token::Symbol("&&")) => Operator::And,
            Some(Token::Symbol("||")) => Operator::Or,
            Some(Token::Symbol("??")) => Operator::Default,
            Some(Token::Name(name)) if name == "in" => Operator::In,
            _ => return Ok(left),
        };
        self.next += 1;
        let right = self.atom()?;
        let is = Is::Binary(operator, Box::new((left, right)));
        Ok(Node { at, is })
    }

    /// Something, and what is looked up in it.
    fn atom(&mut self) -> Result<Node, Error> {
        let at = self.at();
        let of = self.alone()?;
        let mut steps = Vec::new();
        loop {
            if self.is_symbol(".") || self.is_symbol("[") {
                steps.push(Step::Required(self.key()?));
            } else if self.is_symbol("?") {
                let at = self.at();
                self.next += 1;
                let mut keys = Vec::new();
                while self.is_symbol(".") || self.is_symbol("[") {
                    keys.push(self.key()?);
                }
                steps.push(Step::Optional(at, keys));
            } else if steps.is_empty() {
                return Ok(of);
            } else {
                let is = Is::Path(Box::new(of), steps);
                return Ok(Node { at, is });
            }
        }
    }

    /// `.a`, `['a']` or `[a]`.
    fn key(&mut self) -> Result<Key, Error> {
        if self.skip(".") {
            let at = self.at();
            let expected = "a key (one that is a word of the language, or has other characters \
                            than letters, digits, \"_\", \"-\" and \"$\" or does not start with \
                            a letter, is written ['key'])";
            return Ok(Key::Named(at, self.name(expected)?));
        }
        self.symbol("[")?;
        let at = self.at();
        let key = if self.skip("'") {
            let Some(Token::Text(key)) = self.peek() else {
                return self.unexpected("a key");
            };
            let key = key.clone();
            self.next += 1;
            self.symbol("'")?;
            Key::Named(at, key)
        } else {
            Key::Computed(self.nested(Self::atom)?)
        };
        self.symbol("]")?;
        Ok(key)
    }

    fn alone(&mut self) -> Result<Node, Error> {
        let at = self.at();
        let literal = |value: Value| Node {
            at,
            is: Is::Literal(value),
        };
        let node = match self.peek() {
            Some(Token::Symbol("{{")) if self.is_name_at(1, "range") => return self.range(),
            Some(Token::Symbol("{{")) if self.is_name_at(1, "if") => return self.condition(),
            Some(Token::Symbol("(")) => {
                self.next += 1;
                let within = self.expression()?;
                self.symbol(")")?;
                return Ok(within);
            }
            Some(Token::Symbol("[")) => return self.array(),
            Some(Token::Symbol("{")) => return self.object(),
            Some(Token::Symbol(STRING_BEGIN)) => return self.string(),
            Some(Token::Number(number)) => literal(Value::Number(number.clone())),
            Some(Token::Bool(value)) => literal(Value::Bool(*value)),
            Some(Token::Name(name)) if name == "null" => literal(Value::Null),
            Some(Token::Name(name)) if !KEYWORDS.contains(&name.as_str()) => {
                let name = name.clone();
                self.variables.insert(name.clone());
                Node {
                    at,
                    is: Is::Variable(name),
                }
            }
            _ => return self.unexpected("a value"),
        };
        self.next += 1;
        Ok(node)
    }

    fn string(&mut self) -> Result<Node, Error> {
        let at = self.at();
        self.symbol(STRING_BEGIN)?;
        let mut parts = Vec::new();
        loop {
            let at = self.at();
            if let Some(Token::Text(text)) = self.peek() {
                let is = Is::Literal(Value::String(text.clone()));
                parts.push(Node { at, is });
                self.next += 1;
            } else if self.skip("{{") {
                parts.push(self.expression()?);
                self.symbol("}}")?;
            } else {
                self.symbol(STRING_END)?;
                break;
            }
        }
        let is = match parts.as_slice() {
            [] => Is::Literal(Value::String(String::new())),
            // Text alone. A template alone is not itself: it is made text.
            [Node {
                is: Is::Literal(text @ Value::String(_)),
                ..
            }] => Is::Literal(text.clone()),
            _ => Is::Text(parts),
        };
        Ok(Node { at, is })
    }

    fn array(&mut self) -> Result<Node, Error> {
        let at = self.at();
        self.symbol("[")?;
        let mut items = Vec::new();
        if !self.skip("]") {
            loop {
                items.push(self.expression()?);
                if !self.skip(",") {
                    break;
                }
            }
            self.symbol("]")?;
        }
        let is = Is::Array(items);
        Ok(Node { at, is })
    }

    fn object(&mut self) -> Result<Node, Error> {
        let at = self.at();
        self.symbol("{")?;
        let mut fields = Vec::new();
        let mut seen = BTreeSet::new();
        if !self.skip("}") {
            loop {
                if !self.skip(STRING_BEGIN) {
                    return self.unexpected("a key in quotes");
                }
                let key = match self.peek() {
                    Some(Token::Text(key)) => {
                        let key = key.clone();
                        self.next += 1;
                        key
                    }
                    _ => String::new(),
                };
                if self.is_symbol("{{") {
                    return self.unexpected("the end of a key, which cannot be a template,");
                }
                self.symbol(STRING_END)?;
                self.symbol(":")?;
                let value = self.expression()?;
                // The first of two is the one Kriti keeps.
                if seen.insert(key.clone()) {
                    fields.push((key, value));
                }
                if !self.skip(",") {
                    break;
                }
            }
            self.symbol("}")?;
        }
        let is = Is::Object(fields);
        Ok(Node { at, is })
    }

    /// `{{ range i, x := of }} each {{ end }}`
    fn range(&mut self) -> Result<Node, Error> {
        let at = self.at();
        self.symbol("{{")?;
        self.keyword("range")?;
        let index = match self.skip("_") {
            true => None,
            false => Some(self.name("a name for the index, or \"_\"")?),
        };
        self.symbol(",")?;
        let item = self.name("a name for the item")?;
        self.symbol(":=")?;
        let over = Box::new(self.expression()?);
        self.symbol("}}")?;
        let each = Box::new(self.expression()?);
        self.symbol("{{")?;
        self.keyword("end")?;
        self.symbol("}}")?;
        let is = Is::Range {
            index,
            item,
            over,
            each,
        };
        Ok(Node { at, is })
    }

    /// `{{ if a }} b {{ elif c }} d {{ else }} e {{ end }}`
    fn condition(&mut self) -> Result<Node, Error> {
        let at = self.at();
        self.symbol("{{")?;
        self.keyword("if")?;
        let mut branches = Vec::new();
        loop {
            let condition = self.expression()?;
            self.symbol("}}")?;
            branches.push((condition, self.expression()?));
            self.symbol("{{")?;
            if self.is_name_at(0, "elif") {
                self.next += 1;
                continue;
            }
            if !self.is_name_at(0, "else") {
                return self.unexpected("\"elif\" or \"else\", which an \"if\" has to have,");
            }
            self.next += 1;
            break;
        }
        self.symbol("}}")?;
        let otherwise = Box::new(self.expression()?);
        self.symbol("{{")?;
        self.keyword("end")?;
        self.symbol("}}")?;
        let is = Is::If(branches, otherwise);
        Ok(Node { at, is })
    }
}
