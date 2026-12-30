//! A template's tokens: `Kriti/Parser/Lexer.x`.
//!
//! What a character means depends on where it is. Within a string nothing is a
//! token but `{{` and the closing quote; within `{{ }}`, a `}}` is always the
//! end of it, so `{{ {"a": {"b": 1}} }}` does not parse there or here and has
//! to be written with a space between the braces.

use crate::error::{Error, ErrorKind, Position};
use serde_json::Number;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Token {
    /// An operator, a bracket, or either end of a string.
    Symbol(&'static str),
    /// Text within quotes, with its escapes read.
    Text(String),
    /// A name, a keyword included.
    Name(String),
    Number(Number),
    Bool(bool),
}

/// The start of a string and the end of one, which are one character.
pub(crate) const STRING_BEGIN: &str = "a string";
pub(crate) const STRING_END: &str = "the end of a string";

/// Longest first, since the longest that fits is the one meant.
const SYMBOLS: &[&str] = &[
    "{{", "??", "==", "!=", ">=", "<=", "&&", "||", ":=", ":", ".", ",", "?", ">", "<", "_", "{",
    "}", "[", "]", "(", ")",
];

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// Outside of any `{{ }}`.
    Root,
    /// Within one.
    Expression,
    /// Within `"`.
    String,
    /// Within `'`.
    Literal,
}

struct Lexer<'t> {
    rest: &'t str,
    at: Position,
    modes: Vec<Mode>,
    tokens: Vec<(Token, Position)>,
}

/// The tokens of `source`, and where it ends.
pub(crate) fn tokens(source: &str) -> Result<(Vec<(Token, Position)>, Position), Error> {
    let mut lexer = Lexer {
        rest: source,
        at: Position { line: 1, column: 1 },
        modes: Vec::new(),
        tokens: Vec::new(),
    };
    while let Some(next) = lexer.rest.chars().next() {
        match lexer.modes.last().copied().unwrap_or(Mode::Root) {
            Mode::String => lexer.string(next)?,
            Mode::Literal => lexer.literal(next)?,
            mode => lexer.expression(mode, next)?,
        }
    }
    Ok((lexer.tokens, lexer.at))
}

impl<'t> Lexer<'t> {
    /// Take the next `bytes`, which end between two characters.
    fn take(&mut self, bytes: usize) -> &'t str {
        let (taken, rest) = self.rest.split_at_checked(bytes).unwrap_or((self.rest, ""));
        self.rest = rest;
        for c in taken.chars() {
            match c {
                '\n' => {
                    self.at.line += 1;
                    self.at.column = 1;
                }
                _ => self.at.column += 1,
            }
        }
        taken
    }

    fn error<T>(&self, message: &str) -> Result<T, Error> {
        Err(Error::new(ErrorKind::Lex, self.at, message))
    }

    fn symbol(&mut self, symbol: &'static str, bytes: usize) {
        self.tokens.push((Token::Symbol(symbol), self.at));
        self.take(bytes);
    }

    fn expression(&mut self, mode: Mode, next: char) -> Result<(), Error> {
        if next.is_ascii_whitespace() || next == '\u{b}' {
            self.take(1);
            return Ok(());
        }
        if next == '#' {
            let line = self.rest.find('\n').unwrap_or(self.rest.len());
            self.take(line);
            return Ok(());
        }
        if next == '"' {
            self.symbol(STRING_BEGIN, 1);
            self.modes.push(Mode::String);
            return Ok(());
        }
        if next == '\'' {
            self.symbol("'", 1);
            self.modes.push(Mode::Literal);
            return Ok(());
        }
        if mode == Mode::Expression && self.rest.starts_with("}}") {
            self.symbol("}}", 2);
            self.modes.pop();
            return Ok(());
        }
        if let Some(length) = name(self.rest) {
            let at = self.at;
            let token = match self.take(length) {
                "true" => Token::Bool(true),
                "false" => Token::Bool(false),
                name => Token::Name(name.to_string()),
            };
            self.tokens.push((token, at));
            return Ok(());
        }
        if next == '-' || next.is_ascii_digit() {
            let at = self.at;
            let length = number(self.rest);
            let written = self.rest.get(..length).unwrap_or_default();
            let (sign, digits) = match written.strip_prefix('-') {
                Some(digits) => ("-", digits),
                None => ("", written),
            };
            // Kriti reads `007` as seven, and JSON does not have it.
            let mut digits = digits;
            while let Some(rest) = digits.strip_prefix('0') {
                if !rest.starts_with(|c: char| c.is_ascii_digit()) {
                    break;
                }
                digits = rest;
            }
            let Ok(number) = serde_json::from_str(&format!("{sign}{digits}")) else {
                return self.error("this is not a number");
            };
            self.take(length);
            self.tokens.push((Token::Number(number), at));
            return Ok(());
        }
        match SYMBOLS.iter().find(|s| self.rest.starts_with(**s)) {
            Some(symbol) => {
                self.symbol(symbol, symbol.len());
                if *symbol == "{{" {
                    self.modes.push(Mode::Expression);
                }
                Ok(())
            }
            None => self.error("this character has no meaning here"),
        }
    }

    /// Up to the next `{{` or the end of the string.
    fn string(&mut self, next: char) -> Result<(), Error> {
        if next == '"' {
            self.symbol(STRING_END, 1);
            self.modes.pop();
            return Ok(());
        }
        if self.rest.starts_with("{{") {
            self.symbol("{{", 2);
            self.modes.push(Mode::Expression);
            return Ok(());
        }
        let at = self.at;
        let mut text = String::new();
        while !self.rest.starts_with("{{") {
            let mut chars = self.rest.chars();
            match chars.next() {
                None | Some('"') => break,
                Some('{') => text.push_str(self.take(1)),
                Some('\\') => {
                    let (read, length) = match chars.next() {
                        Some(c @ ('{' | '"' | '\\')) => (c, 2),
                        // Kriti keeps the backslash of this one, and so the
                        // handlers of its templates are sent it.
                        Some('/') => {
                            text.push('\\');
                            ('/', 2)
                        }
                        Some('b') => ('\u{8}', 2),
                        Some('f') => ('\u{c}', 2),
                        Some('n') => ('\n', 2),
                        Some('r') => ('\r', 2),
                        Some('t') => ('\t', 2),
                        Some('u') => match unicode(self.rest) {
                            Some(read) => read,
                            None => return self.error("this is not a character"),
                        },
                        _ => return self.error("a string has no such escape"),
                    };
                    text.push(read);
                    self.take(length);
                }
                Some(_) => {
                    let run = self.rest.find(['\\', '"', '{']).unwrap_or(self.rest.len());
                    text.push_str(self.take(run));
                }
            }
        }
        self.tokens.push((Token::Text(text), at));
        Ok(())
    }

    /// A key in single quotes, which has no escapes and no templates.
    fn literal(&mut self, next: char) -> Result<(), Error> {
        match next {
            '\'' => {
                self.symbol("'", 1);
                self.modes.pop();
            }
            '{' => return self.error("a \"{\" cannot be within single quotes"),
            _ => {
                let at = self.at;
                let run = self.rest.find(['\'', '{']).unwrap_or(self.rest.len());
                let text = self.take(run).to_string();
                self.tokens.push((Token::Text(text), at));
            }
        }
        Ok(())
    }
}

/// How long the name `text` starts with is, if it does.
fn name(text: &str) -> Option<usize> {
    let bare = text.strip_prefix('$');
    let after = bare.unwrap_or(text);
    if !after.starts_with(|c: char| c.is_ascii_alphabetic()) {
        // The variable called `$`.
        return bare.map(|_| 1);
    }
    let goes_on = |c: char| c.is_ascii_alphanumeric() || matches!(c, '$' | '_' | '-');
    let length = after.find(|c| !goes_on(c)).unwrap_or(after.len());
    Some(text.len() - after.len() + length)
}

fn digits(text: &str) -> usize {
    text.find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len())
}

/// How long the number `text` starts with is. No more than a sign if there is
/// none.
fn number(text: &str) -> usize {
    let after = text.strip_prefix('-').unwrap_or(text);
    let sign = text.len() - after.len();
    let whole = digits(after);
    // One with more than one digit and a zero first is a whole number: what
    // follows it is not its fraction.
    if whole == 0 || (whole > 1 && after.starts_with('0')) {
        return sign + whole;
    }
    let mut length = whole;
    if let Some(fraction) = after.get(length..).and_then(|rest| rest.strip_prefix('.')) {
        match digits(fraction) {
            0 => return sign + length,
            n => length += 1 + n,
        }
    }
    if let Some(power) = after
        .get(length..)
        .and_then(|rest| rest.strip_prefix(['e', 'E']))
    {
        let unsigned = power.strip_prefix(['+', '-']).unwrap_or(power);
        match digits(unsigned) {
            0 => {}
            n => length += 1 + power.len() - unsigned.len() + n,
        }
    }
    sign + length
}

/// The character of the `\uXXXX` that `text` starts with, and how long it is
/// written: two of them where the first is half of a pair. Kriti fails on a
/// pair.
fn unicode(text: &str) -> Option<(char, usize)> {
    let unit = |text: &str| {
        let hex = text.strip_prefix("\\u")?.get(..4)?;
        // `from_str_radix` would take a sign.
        hex.bytes()
            .all(|b| b.is_ascii_hexdigit())
            .then(|| u16::from_str_radix(hex, 16).ok())?
    };
    let first = unit(text)?;
    if let Some(c) = char::from_u32(u32::from(first)) {
        return Some((c, 6));
    }
    let second = unit(text.get(6..)?)?;
    match char::decode_utf16([first, second]).next() {
        Some(Ok(c)) => Some((c, 12)),
        _ => None,
    }
}
