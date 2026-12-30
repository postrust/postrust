//! What went wrong, and where in the template.

use std::fmt;

/// A place in a template. Both count from one, and a column is a character.
///
/// Kriti itself counts lines from zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Position {
    /// The line.
    pub line: usize,
    /// The character in it.
    pub column: usize,
}

impl fmt::Display for Position {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}, column {}", self.line, self.column)
    }
}

/// What sort of thing went wrong: the codes Kriti has, and one more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorKind {
    /// Characters that are no part of the language.
    Lex,
    /// Not an expression.
    Parse,
    /// A variable or a function that is not there.
    Name,
    /// An object without the key asked for.
    Attribute,
    /// A value of another type than is needed.
    Type,
    /// An array without the item asked for.
    Index,
    /// A function that cannot answer for what it was given.
    Function,
    /// More work, or deeper nesting, than is allowed. Not one of Kriti's.
    Limit,
}

/// Why a template cannot be read or has no value.
///
/// The message has names out of the template and the types of values, and
/// **never a value**: what a template is evaluated over may be somebody's
/// session, and errors end up in logs. The one exception is the message of a
/// function that the host added, which is the host's to word.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{position}: {message}")]
#[non_exhaustive]
pub struct Error {
    /// What sort of thing it is.
    pub kind: ErrorKind,
    /// Where what it is about starts.
    pub position: Position,
    /// What is wrong.
    pub message: String,
}

impl Error {
    pub(crate) fn new(kind: ErrorKind, position: Position, message: impl Into<String>) -> Self {
        Error {
            kind,
            position,
            message: message.into(),
        }
    }
}
