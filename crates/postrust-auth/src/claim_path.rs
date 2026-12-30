//! Where in a token a claim is.
//!
//! Two settings name a claim by a path: `PGRST_JWT_ROLE_CLAIM_KEY`, which
//! decides the database role, and the paths of a Hasura JWT secret
//! (`claims_namespace_path`, `claims_map`). A path is parsed when the
//! configuration is read, and one that does not parse stops the server from
//! starting: read as something else, it would find nothing in any token, and
//! every request would quietly run as the anonymous role.
//!
//! `PGRST_JWT_ROLE_CLAIM_KEY` is one of three things, told apart by how it
//! starts, so that no value can be read two ways:
//!
//! - `.a."b.c"[0]` -- PostgREST's JSPath, up to its version 14. A key of
//!   letters, digits, `_`, `$`, `@` and `-`, or any key in double quotes; an
//!   index; and, last, a filter over a list of strings, such as
//!   `[?(@ == "author")]`, with `==`, `!=`, `^==` (starts with), `==^` (ends
//!   with) or `*==` (contains).
//! - `$.a['b.c'][0]` -- the JSON Path PostgREST has read since. `==` and `!=`
//!   filters; no functions, wildcards, slices or `..`, which are refused.
//! - anything else -- this server's own first form: the name of a top-level
//!   claim, dots and all, or, where the token has no claim of that name, a
//!   path of names separated by dots.

use serde_json::{Map, Value};
use std::collections::HashMap;

use crate::JwtKeyError;

/// How a filter compares a list's strings with its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Comparison {
    Is,
    IsNot,
    StartsWith,
    EndsWith,
    Contains,
}

impl Comparison {
    fn holds(self, item: &str, operand: &str) -> bool {
        match self {
            Comparison::Is => item == operand,
            Comparison::IsNot => item != operand,
            Comparison::StartsWith => item.starts_with(operand),
            Comparison::EndsWith => item.ends_with(operand),
            Comparison::Contains => item.contains(operand),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Step {
    Key(String),
    Index(usize),
    /// The first string of a list the comparison holds for. Always last.
    Filter(Comparison, String),
}

/// A parsed path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaimPath(Vec<Step>);

/// Whose rules a path is read by.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dialect {
    /// PostgREST's JSPath: `.a."b"`.
    JsPath,
    /// PostgREST's JSON Path: `$.a['b']`.
    JsonPath,
    /// Hasura's (`Data.Parser.JSONPath`): `$` may be left out, and so may the
    /// dot before a name. No filters.
    Hasura,
}

impl ClaimPath {
    /// Read a path in a Hasura JWT secret.
    pub(crate) fn hasura(text: &str) -> Result<Self, String> {
        if text == "$" {
            return Ok(Self(Vec::new()));
        }
        Self::parse(text.strip_prefix('$').unwrap_or(text), Dialect::Hasura)
    }

    fn parse(text: &str, dialect: Dialect) -> Result<Self, String> {
        let mut rest = text;
        let mut steps = Vec::new();
        while !rest.is_empty() {
            let (step, after) = step(rest, dialect)?;
            if matches!(step, Step::Filter(..)) && !after.is_empty() {
                return Err(format!("nothing may follow a filter, and {after:?} does"));
            }
            steps.push(step);
            rest = after;
        }
        if steps.is_empty() {
            return Err("it names no claim".into());
        }
        Ok(Self(steps))
    }

    /// What the path leads to. Nothing, where a key is absent, or a step
    /// meets something it cannot be taken into.
    pub(crate) fn find<'a>(&self, claims: &'a TokenClaims) -> Option<Found<'a>> {
        let mut steps = self.0.iter();
        let mut current = match steps.next() {
            None => return Some(Found::Everything),
            Some(Step::Key(key)) => claims.get(key)?,
            Some(_) => return None,
        };
        for step in steps {
            current = match step {
                Step::Key(key) => current.as_object()?.get(key)?,
                Step::Index(index) => current.as_array()?.get(*index)?,
                Step::Filter(comparison, operand) => current.as_array()?.iter().find(|item| {
                    item.as_str()
                        .is_some_and(|item| comparison.holds(item, operand))
                })?,
            };
        }
        Some(Found::Value(current))
    }
}

/// The claims of a token.
pub(crate) type TokenClaims = HashMap<String, Value>;

/// What a path led to.
pub(crate) enum Found<'a> {
    /// The whole token: the path was `$`.
    Everything,
    /// One value in it.
    Value(&'a Value),
}

impl Found<'_> {
    /// As an object of its own, where it is one.
    pub(crate) fn into_value(self, claims: &TokenClaims) -> Value {
        match self {
            Found::Everything => Value::Object(
                claims
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect::<Map<_, _>>(),
            ),
            Found::Value(value) => value.clone(),
        }
    }
}

/// Read one step off the front of `text`, which is not empty.
fn step(text: &str, dialect: Dialect) -> Result<(Step, &str), String> {
    if let Some(rest) = text.strip_prefix('.') {
        if dialect == Dialect::JsPath {
            if let Some(rest) = rest.strip_prefix('"') {
                // No escapes: PostgREST has none here.
                let (key, rest) = rest
                    .split_once('"')
                    .ok_or("a quoted key is not closed".to_string())?;
                return Ok((Step::Key(key.to_string()), rest));
            }
        }
        // Hasura allows a dot before a bracket too.
        if dialect == Dialect::Hasura && rest.starts_with('[') {
            return bracket(rest, dialect);
        }
        return name(rest, dialect);
    }
    if text.starts_with('[') {
        return bracket(text, dialect);
    }
    if dialect == Dialect::Hasura {
        return name(text, dialect);
    }
    Err(format!("expected '.' or '[' at {text:?}"))
}

/// A key written without quotes.
fn name(text: &str, dialect: Dialect) -> Result<(Step, &str), String> {
    // `-` is in neither of PostgREST's grammars and would be an error there.
    // It can only be part of the name, and `x-hasura-*` is full of them.
    let allowed = |c: char| {
        c.is_alphanumeric()
            || matches!(c, '_' | '-')
            || (dialect == Dialect::JsPath && matches!(c, '$' | '@'))
    };
    let end = text.find(|c| !allowed(c)).unwrap_or(text.len());
    let (key, rest) = text.split_at(end);
    if key.is_empty() {
        return Err(format!("expected the name of a claim at {text:?}"));
    }
    // What stopped the name has to start a step. A `:` or a `/` is the
    // namespace of a claim written without the quotes it needs.
    if let Some(next) = rest.chars().next().filter(|c| !matches!(c, '.' | '[')) {
        return Err(format!(
            "{next:?} cannot be in a name without quotes; write the claim's whole name in quotes"
        ));
    }
    Ok((Step::Key(key.to_string()), rest))
}

/// `[0]`, `['key']`, `["key"]` or `[?(@ == "item")]`.
fn bracket(text: &str, dialect: Dialect) -> Result<(Step, &str), String> {
    let inner = text.strip_prefix('[').unwrap_or(text);
    if let Some(filter) = inner.strip_prefix('?') {
        if dialect == Dialect::Hasura {
            return Err("a filter cannot be used here".into());
        }
        return self::filter(filter, dialect);
    }
    let (step, rest) = match inner.chars().next() {
        Some(quote @ ('"' | '\'')) if dialect != Dialect::JsPath => {
            let (key, rest) = quoted(inner, quote)?;
            (Step::Key(key), rest)
        }
        Some(c) if c.is_ascii_digit() => {
            let end = inner
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(inner.len());
            let (digits, rest) = inner.split_at(end);
            let index = digits
                .parse()
                .map_err(|_| format!("{digits} is too large an index"))?;
            (Step::Index(index), rest)
        }
        _ => return Err(format!("expected an index or a quoted key at {text:?}")),
    };
    let rest = rest
        .strip_prefix(']')
        .ok_or_else(|| format!("expected ']' at {rest:?}"))?;
    Ok((step, rest))
}

/// `(@ == "item")]`, the parentheses optional in JSON Path.
fn filter(text: &str, dialect: Dialect) -> Result<(Step, &str), String> {
    let malformed =
        || "a filter compares a list's items with a string, as in [?(@ == \"author\")]".to_string();
    let (body, parenthesised) = match text.trim_start().strip_prefix('(') {
        Some(body) => (body, true),
        None if dialect == Dialect::JsonPath => (text, false),
        None => return Err(malformed()),
    };
    let body = body
        .trim_start()
        .strip_prefix('@')
        .ok_or_else(malformed)?
        .trim_start();
    // The longer spellings first: `==^` starts with `==`.
    let operators: &[(&str, Comparison)] = match dialect {
        Dialect::JsPath => &[
            ("==^", Comparison::EndsWith),
            ("==", Comparison::Is),
            ("!=", Comparison::IsNot),
            ("^==", Comparison::StartsWith),
            ("*==", Comparison::Contains),
        ],
        _ => &[("==", Comparison::Is), ("!=", Comparison::IsNot)],
    };
    let (comparison, operand) = operators
        .iter()
        .find_map(|(spelling, comparison)| {
            Some((*comparison, body.strip_prefix(spelling)?.trim_start()))
        })
        .ok_or_else(malformed)?;
    let (operand, rest) = match (operand.chars().next(), dialect) {
        (Some('"'), Dialect::JsPath) => {
            let (operand, rest) = operand
                .strip_prefix('"')
                .and_then(|operand| operand.split_once('"'))
                .ok_or_else(malformed)?;
            (operand.to_string(), rest)
        }
        (Some(quote @ ('"' | '\'')), Dialect::JsonPath) => quoted(operand, quote)?,
        _ => return Err(malformed()),
    };
    let rest = rest.trim_start();
    let rest = match parenthesised {
        true => rest.strip_prefix(')').ok_or_else(malformed)?.trim_start(),
        false => rest,
    };
    let rest = rest.strip_prefix(']').ok_or_else(malformed)?;
    Ok((Step::Filter(comparison, operand), rest))
}

/// A string in `quote`s at the start of `text`, with JSON's escapes, and
/// `\'` in single quotes.
fn quoted(text: &str, quote: char) -> Result<(String, &str), String> {
    let inner = text.strip_prefix(quote).unwrap_or(text);
    let mut json = String::from("\"");
    let mut chars = inner.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            c if c == quote => {
                json.push('"');
                let key = serde_json::from_str(&json)
                    .map_err(|_| "a quoted key has an escape JSON does not".to_string())?;
                let rest = inner.get(at + quote.len_utf8()..).unwrap_or_default();
                return Ok((key, rest));
            }
            '\\' => match chars.next() {
                Some((_, '\'')) if quote == '\'' => json.push('\''),
                Some((_, escaped)) => {
                    json.push('\\');
                    json.push(escaped);
                }
                None => break,
            },
            '"' => json.push_str("\\\""),
            c => json.push(c),
        }
    }
    Err("a quoted key is not closed".into())
}

/// `PGRST_JWT_ROLE_CLAIM_KEY`, parsed. See the module documentation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RoleClaim {
    /// A claim's own name, or names separated by dots.
    Named(String),
    /// A path.
    Path(ClaimPath),
}

impl RoleClaim {
    pub(crate) fn parse(key: &str) -> Result<Self, String> {
        // Only a path is trimmed: a name is what it is.
        let trimmed = key.trim();
        if trimmed.starts_with('.') {
            return ClaimPath::parse(trimmed, Dialect::JsPath).map(Self::Path);
        }
        match trimmed.strip_prefix('$') {
            Some(rest) if rest.is_empty() || rest.starts_with(['.', '[']) => {
                ClaimPath::parse(rest, Dialect::JsonPath).map(Self::Path)
            }
            _ => Ok(Self::Named(key.to_string())),
        }
    }

    /// The claim, where the token has it.
    ///
    /// For a name, the literal claim is tried first and a dotted path only if
    /// that misses. The order matters: a top-level claim name is allowed to
    /// contain dots, and the ones that do are exactly the ones that must not
    /// be re-read as a path. Hasura mints `https://hasura.io/jwt/claims`, and
    /// splitting that would look for a claim named `https://hasura` instead.
    ///
    /// Only objects are walked. A path that runs into a string or a number
    /// stops there and finds nothing, rather than pretending the rest of the
    /// path was satisfied.
    pub(crate) fn find<'a>(&self, claims: &'a TokenClaims) -> Option<&'a Value> {
        match self {
            Self::Path(path) => match path.find(claims)? {
                Found::Value(value) => Some(value),
                Found::Everything => None,
            },
            Self::Named(key) => {
                if let Some(value) = claims.get(key) {
                    return Some(value);
                }
                let (first, rest) = key.split_once('.')?;
                let mut current = claims.get(first)?;
                for segment in rest.split('.') {
                    current = current.as_object()?.get(segment)?;
                }
                Some(current)
            }
        }
    }
}

/// Check `PGRST_JWT_ROLE_CLAIM_KEY`, for a host to refuse to start on one
/// that cannot be read.
///
/// The claim it names decides which database role a request runs as. A key
/// that is a path (it starts with `.`, `$.` or `$[`) and does not parse is an
/// error. A key that is a plain name always parses, and is warned about where
/// it looks like the path of a claim in Hasura's namespace, which it cannot
/// reach.
pub fn check_role_claim_key(key: &str) -> Result<(), JwtKeyError> {
    let parsed = RoleClaim::parse(key).map_err(|reason| JwtKeyError::RoleClaimKey {
        key: key.to_string(),
        reason,
    })?;
    if matches!(parsed, RoleClaim::Named(_)) {
        if let Some((namespace, claim)) = key
            .rsplit_once(".x-hasura-")
            .filter(|(namespace, _)| namespace.contains('.'))
        {
            tracing::warn!(
                "PGRST_JWT_ROLE_CLAIM_KEY is {key:?}, which is split at every dot and finds \
                 nothing in {namespace:?}; write .\"{namespace}\".\"x-hasura-{claim}\""
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn claims(value: Value) -> HashMap<String, Value> {
        serde_json::from_value(value).unwrap()
    }

    fn role(key: &str, token: Value) -> Option<Value> {
        RoleClaim::parse(key)
            .unwrap_or_else(|e| panic!("{key}: {e}"))
            .find(&claims(token))
            .cloned()
    }

    fn nhost() -> Value {
        json!({"sub": "u", "https://hasura.io/jwt/claims": {
            "x-hasura-default-role": "user",
            "x-hasura-allowed-roles": ["user", "me"],
        }})
    }

    #[test]
    fn a_claim_in_the_hasura_namespace_is_reached_by_quoting_it() {
        for key in [
            r#"."https://hasura.io/jwt/claims"."x-hasura-default-role""#,
            r#"."https://hasura.io/jwt/claims".x-hasura-default-role"#,
            r#"$['https://hasura.io/jwt/claims']['x-hasura-default-role']"#,
            r#"$["https://hasura.io/jwt/claims"].x-hasura-default-role"#,
            r#"."https://hasura.io/jwt/claims"."x-hasura-allowed-roles"[0]"#,
            r#"."https://hasura.io/jwt/claims"."x-hasura-allowed-roles"[?(@ == "user")]"#,
        ] {
            assert_eq!(role(key, nhost()), Some(json!("user")), "{key}");
        }
        // Without quotes the dots split it, as they always have.
        assert_eq!(
            role(
                "https://hasura.io/jwt/claims.x-hasura-default-role",
                nhost()
            ),
            None
        );
    }

    /// Every example in PostgREST 14's documentation, and in the later one's
    /// where it needs no function.
    #[test]
    fn postgrests_own_examples_are_read_as_it_reads_them() {
        let token = json!({"postgrest": {"roles": ["other", "author"]}});
        for (key, found) in [
            (".postgrest.roles[1]", "author"),
            (r#".postgrest.roles[?(@ == "author")]"#, "author"),
            (r#".postgrest.roles[?(@ != "other")]"#, "author"),
            (r#".postgrest.roles[?(@ ^== "aut")]"#, "author"),
            (r#".postgrest.roles[?(@ ==^ "hor")]"#, "author"),
            (r#".postgrest.roles[?(@ *== "utho")]"#, "author"),
            ("$.postgrest.roles[1]", "author"),
            ("$.postgrest.roles[?(@ == 'author')]", "author"),
            ("$.postgrest.roles[?@ != 'other']", "author"),
        ] {
            assert_eq!(role(key, token.clone()), Some(json!(found)), "{key}");
        }
        let token = json!({"https://www.example.com/role": {"key": "author"}});
        for key in [
            r#"."https://www.example.com/role".key"#,
            "$['https://www.example.com/role'].key",
        ] {
            assert_eq!(role(key, token.clone()), Some(json!("author")), "{key}");
        }
        // PostgREST's default, which found nothing here before.
        assert_eq!(role(".role", json!({"role": "r"})), Some(json!("r")));
    }

    #[test]
    fn a_path_that_meets_something_else_finds_nothing() {
        let token = json!({"a": {"b": ["x", 1, {"c": "deep"}]}, "s": "text"});
        for key in [
            ".a.c",
            ".a.b.c",
            ".a.b[3]",
            ".a[0]",
            ".s.t",
            ".s[0]",
            "[0]",
            r#".a.b[?(@ == "y")]"#,
            r#".s[?(@ == "text")]"#,
            ".missing",
        ] {
            if let Ok(parsed) = RoleClaim::parse(key) {
                assert_eq!(parsed.find(&claims(token.clone())), None, "{key}");
            }
        }
        assert_eq!(role(".a.b[2].c", token), Some(json!("deep")));
    }

    /// Refused, and never read as a plain name instead: that would find
    /// nothing, and serve every caller as the anonymous role.
    #[test]
    fn a_path_that_does_not_parse_is_a_configuration_error() {
        for key in [
            ".",
            "$",
            "$.",
            "$[",
            "..a",
            ".a..b",
            ".a.",
            r#"."unclosed"#,
            r#"."a"b"#,
            ".https://hasura.io/jwt/claims",
            "$.https://hasura.io/jwt/claims",
            ".a[",
            ".a[]",
            ".a[-1]",
            ".a[x]",
            ".a[0",
            ".a['b']",
            ".a[99999999999999999999999]",
            "$..role",
            "$.*",
            "$.a[*]",
            "$.a[0:1]",
            "$['a",
            r#"$['a\q']"#,
            r#".a[?(@ == "x")].b"#,
            ".a[?(@ == 'x')]",
            ".a[?(@ == x)]",
            r#".a[?(@ ~ "x")]"#,
            "$.a[?search(@, '^au')]",
            "$.a[?(@ == 'x']",
        ] {
            let error = check_role_claim_key(key).expect_err(key);
            assert!(
                matches!(error, JwtKeyError::RoleClaimKey { .. }),
                "{key}: {error}"
            );
        }
        for key in ["role", "user.role", "https://app.example.com/role", "$role"] {
            assert!(check_role_claim_key(key).is_ok(), "{key}");
        }
    }

    #[test]
    fn hasuras_paths() {
        let token = claims(json!({
            "sub": "u", "hasura": {"claims": {"roles": ["a", "b"]}}, "it's \"x\"": 1,
        }));
        let find = |path: &str| {
            ClaimPath::hasura(path)
                .unwrap_or_else(|e| panic!("{path}: {e}"))
                .find(&token)
                .map(|found| found.into_value(&token))
        };
        assert_eq!(find("$.hasura.claims.roles[1]"), Some(json!("b")));
        assert_eq!(find("$.hasura['claims'].roles[0]"), Some(json!("a")));
        assert_eq!(find("$.hasura.[\"claims\"].roles[0]"), Some(json!("a")));
        assert_eq!(find("hasura.claims.roles[0]"), Some(json!("a")));
        assert_eq!(find(r#"$['it\'s "x"']"#), Some(json!(1)));
        assert_eq!(find(r#"$["it's \"x\""]"#), Some(json!(1)));
        assert_eq!(find("$.nope"), None);
        assert_eq!(
            find("$").and_then(|all| all.get("sub").cloned()),
            Some(json!("u"))
        );
        for path in ["", "$$", "$.", "$.a[?(@ == 'x')]", "$.a b", "$.a[*]"] {
            assert!(ClaimPath::hasura(path).is_err(), "{path}");
        }
    }
}
