//! Hasura's JWT configuration: `HASURA_GRAPHQL_JWT_SECRET`, one JSON object,
//! and `HASURA_GRAPHQL_JWT_SECRETS`, a list of them.
//!
//! Read as graphql-engine v2 reads it (`Hasura.Server.Auth.JWT`, v2.48.1), so
//! that a deployment's own setting works here unchanged. An entry says which
//! key verifies a token, where a request carries it, whom it must be from and
//! for, and where in it the Hasura claims are:
//!
//! | | |
//! |---|---|
//! | `type`, `key` | An algorithm, and its secret, PEM public key or certificate |
//! | `jwk_url` | Where to fetch the keys instead. Not with `key` |
//! | `audience`, `issuer`, `allowed_skew` | What `aud` and `iss` must be; seconds of slack |
//! | `header` | `Authorization`, a cookie, or another header |
//! | `claims_namespace` or `claims_namespace_path` | Which claim holds the Hasura claims |
//! | `claims_format` | `json`, or `stringified_json` for one holding them as a string |
//! | `claims_map` | Each Hasura claim taken from elsewhere in the token, instead |
//!
//! # One reading for both APIs
//!
//! With such a secret, a token's Hasura claims are read once, when it is
//! verified, and put in the verified claims as an object at
//! `https://hasura.io/jwt/claims` ([`NAMESPACE`]), wherever and however the
//! token had them. Everything after that -- the GraphQL role and session
//! variables, a REST request's database role, `request.jwt.claims` in SQL,
//! what an observer is told -- reads that one object, so nothing can disagree
//! about who the caller is. Two things are taken out of the verified claims:
//! what the token had under that name itself, and any `x-hasura-*` claim at
//! its top level. Neither is where the configuration says to look, and
//! [`crate::hasura`] would otherwise read them.
//!
//! # Refusals
//!
//! Hasura refuses a token whose claims are not where it was told, or are not
//! of the right shape, and so does this, on both APIs. One case is stricter: a
//! token whose default role is not among its allowed roles is refused whatever
//! role the request asks for, where Hasura serves one that asks for an
//! allowed role.
//!
//! Where this differs in what it accepts: the algorithm is the one `type`
//! names and no other of its family; a token without `iss` is refused when
//! `issuer` is set; a `jwk_url` must be `https` (or loopback); `ES512` is not
//! implemented; and a `key` that does not fit its `type` is an error.

use serde_json::{Map, Value};

use crate::claim_path::{ClaimPath, TokenClaims};
use crate::hasura::{NAMESPACE, ROLE_NOT_ALLOWED};
use crate::{JwtConfig, JwtKeyError, JwtKeys, KeySet, TokenLocation};

/// The variable one secret is read from.
pub const SECRET_VARIABLE: &str = "HASURA_GRAPHQL_JWT_SECRET";
/// The variable a list of them is read from.
pub const SECRETS_VARIABLE: &str = "HASURA_GRAPHQL_JWT_SECRETS";

const ALLOWED_ROLES: &str = "x-hasura-allowed-roles";
const DEFAULT_ROLE: &str = "x-hasura-default-role";

/// Why a verified token's Hasura claims were not accepted, in Hasura's words.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
#[non_exhaustive]
pub struct HasuraClaimsError {
    /// Hasura's `extensions.code`: `jwt-invalid-claims`,
    /// `jwt-missing-role-claims` or `access-denied`.
    pub code: &'static str,
    /// What was wrong. Names the configuration's paths and never the token's
    /// contents, and is visible ASCII with no double quote or backslash, so it
    /// can go in a `WWW-Authenticate` header as it is.
    pub message: String,
}

impl HasuraClaimsError {
    fn new(code: &'static str, message: String) -> Self {
        let message = message
            .chars()
            .map(|c| match c {
                '"' => '\'',
                ' '..='~' if c != '\\' => c,
                _ => '?',
            })
            .collect();
        Self { code, message }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::new("jwt-invalid-claims", message.into())
    }

    fn missing(claim: &str) -> Self {
        Self::new(
            "jwt-missing-role-claims",
            format!("JWT claim does not contain {claim}"),
        )
    }
}

/// Where a token's Hasura claims are, and in what form.
#[derive(Clone, Debug)]
pub struct HasuraClaims(Source);

#[derive(Clone, Debug)]
enum Source {
    /// Together, in one claim.
    Namespace { at: Namespace, stringified: bool },
    /// Each somewhere of its own.
    Map {
        allowed_roles: Mapped,
        default_role: Mapped,
        /// The rest, by lowercase name.
        others: Vec<(String, Mapped)>,
    },
}

#[derive(Clone, Debug)]
enum Namespace {
    Claim(String),
    /// A path, and how it was written.
    Path(ClaimPath, String),
}

/// One entry of a `claims_map`.
#[derive(Clone, Debug)]
enum Mapped {
    Literal(Value),
    At {
        path: ClaimPath,
        default: Option<Value>,
    },
}

impl Mapped {
    /// The claim's value, or `None` where the path finds nothing and there is
    /// no default. A `null` the path does find is a value, and the wrong kind.
    fn read(&self, claims: &TokenClaims) -> Option<Value> {
        match self {
            Mapped::Literal(value) => Some(value.clone()),
            Mapped::At { path, default } => path
                .find(claims)
                .map(|found| found.into_value(claims))
                .or_else(|| default.clone()),
        }
    }
}

/// How aeson names a value's kind, which Hasura's messages end in.
fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "Null",
        Value::Bool(_) => "Boolean",
        Value::Number(_) => "Number",
        Value::String(_) => "String",
        Value::Array(_) => "Array",
        Value::Object(_) => "Object",
    }
}

/// A role name: a string that is not empty.
fn role(value: &Value) -> Option<&str> {
    value.as_str().filter(|role| !role.is_empty())
}

impl HasuraClaims {
    /// Read `claims`' Hasura claims and leave them, checked, at
    /// [`NAMESPACE`]. See the module documentation.
    pub(crate) fn normalize(&self, claims: &mut TokenClaims) -> Result<(), HasuraClaimsError> {
        let found = self.read(claims)?;
        claims.retain(|name, _| !is_session_variable(name));
        claims.insert(NAMESPACE.to_string(), Value::Object(checked(found)?));
        Ok(())
    }

    /// Every `x-hasura-*` claim the token has, by lowercase name.
    fn read(&self, claims: &TokenClaims) -> Result<Map<String, Value>, HasuraClaimsError> {
        match &self.0 {
            Source::Namespace { at, stringified } => {
                let found = match at {
                    Namespace::Claim(name) => claims.get(name).cloned().ok_or_else(|| {
                        HasuraClaimsError::invalid(format!("claims key: '{name}' not found"))
                    }),
                    Namespace::Path(path, text) => path
                        .find(claims)
                        .map(|found| found.into_value(claims))
                        .ok_or_else(|| {
                            HasuraClaimsError::invalid(format!(
                                "claims not found at claims_namespace_path: '{text}'"
                            ))
                        }),
                }?;
                let object = match (found, stringified) {
                    (Value::Object(object), false) => object,
                    (_, false) => {
                        return Err(HasuraClaimsError::invalid(
                            "expecting a json object when claims_format is json",
                        ))
                    }
                    // Hasura's message goes on with what it found, which is
                    // the token's to keep.
                    (Value::String(text), true) => serde_json::from_str(&text).map_err(|_| {
                        HasuraClaimsError::invalid(format!(
                            "expecting stringified json at: '{}'",
                            match at {
                                Namespace::Claim(name) => format!("claims_namespace {name}"),
                                Namespace::Path(_, path) => format!("claims_namespace_path {path}"),
                            }
                        ))
                    })?,
                    (_, true) => {
                        return Err(HasuraClaimsError::invalid(
                            "expecting a string when claims_format is stringified_json",
                        ))
                    }
                };
                let mut variables = Map::new();
                for (name, value) in object {
                    if !is_session_variable(&name) {
                        continue;
                    }
                    let name = name.to_ascii_lowercase();
                    if variables.insert(name.clone(), value).is_some() {
                        // Spelled twice in different case. Whichever was
                        // taken, somebody meant the other.
                        return Err(HasuraClaimsError::invalid(format!(
                            "the claims name {name} more than once"
                        )));
                    }
                }
                Ok(variables)
            }
            Source::Map {
                allowed_roles,
                default_role,
                others,
            } => {
                let mut variables = Map::new();
                for (name, mapped) in [(ALLOWED_ROLES, allowed_roles), (DEFAULT_ROLE, default_role)]
                {
                    let value = mapped
                        .read(claims)
                        .ok_or_else(|| HasuraClaimsError::missing(name))?;
                    variables.insert(name.to_string(), value);
                }
                for (name, mapped) in others {
                    let value = mapped.read(claims).ok_or_else(|| {
                        HasuraClaimsError::invalid(format!(
                            "JWT claim from claims_map, {name} not found"
                        ))
                    })?;
                    variables.insert(name.clone(), value);
                }
                Ok(variables)
            }
        }
    }
}

/// `variables` with everything Hasura requires of them checked.
fn checked(mut variables: Map<String, Value>) -> Result<Map<String, Value>, HasuraClaimsError> {
    // Only a request says which role it speaks as. Hasura does not read this
    // claim, and `crate::hasura` would take it over the default role.
    variables.retain(|name, _| name.replace('_', "-") != "x-hasura-role");

    let allowed = variables
        .get(ALLOWED_ROLES)
        .ok_or_else(|| HasuraClaimsError::missing(ALLOWED_ROLES))?;
    let allowed: Vec<&str> = allowed_roles(allowed).map_err(HasuraClaimsError::invalid)?;
    let default = variables
        .get(DEFAULT_ROLE)
        .ok_or_else(|| HasuraClaimsError::missing(DEFAULT_ROLE))?;
    let default = role(default).ok_or_else(|| {
        HasuraClaimsError::invalid(format!(
            "invalid {DEFAULT_ROLE}; should be a single role name"
        ))
    })?;
    if !allowed.contains(&default) {
        return Err(HasuraClaimsError::new(
            "access-denied",
            ROLE_NOT_ALLOWED.to_string(),
        ));
    }

    // A session variable is text. Hasura refuses the token over one that is
    // not; and two that differ only by `-` and `_` are one variable here.
    let mut seen = std::collections::HashSet::new();
    for (name, value) in &variables {
        if name == ALLOWED_ROLES || name == DEFAULT_ROLE {
            continue;
        }
        if !value.is_string() {
            return Err(HasuraClaimsError::invalid(format!(
                "invalid x-hasura-* claims: {name}: parsing Text failed, expected String, \
                 but encountered {}",
                kind(value)
            )));
        }
        if !seen.insert(name.replace('-', "_")) {
            return Err(HasuraClaimsError::invalid(format!(
                "the claims name {name} more than once"
            )));
        }
    }
    Ok(variables)
}

/// The names in an `x-hasura-allowed-roles` claim, or Hasura's words for why
/// it is not a list of them.
pub(crate) fn allowed_roles(claim: &Value) -> Result<Vec<&str>, String> {
    let invalid =
        |what: String| format!("invalid {ALLOWED_ROLES}; should be a list of roles: {what}");
    claim
        .as_array()
        .ok_or_else(|| {
            invalid(format!(
                "parsing [] failed, expected Array, but encountered {}",
                kind(claim)
            ))
        })?
        .iter()
        .map(|item| role(item).ok_or_else(|| invalid("one of them is not a role name".into())))
        .collect()
}

fn is_session_variable(name: &str) -> bool {
    name.get(..9)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("x-hasura-"))
        && name.len() > 9
}

/// The configurations `HASURA_GRAPHQL_JWT_SECRET` and
/// `HASURA_GRAPHQL_JWT_SECRETS` describe, or none where neither is set.
///
/// With both set the list is used, as in Hasura. What each [`JwtConfig`] here
/// leaves at its default -- the role claim, the anonymous role, the token
/// types -- is for the caller to fill in; and [`JwtConfig::jwks_url`] is for a
/// host to fetch from.
pub fn parse(secret: Option<&str>, secrets: Option<&str>) -> Result<Vec<JwtConfig>, JwtKeyError> {
    let Some(list) = secrets else {
        return secret
            .map(|text| {
                let refused = |reason| JwtKeyError::HasuraSecret {
                    variable: SECRET_VARIABLE.into(),
                    reason,
                };
                let value = json(text).map_err(refused)?;
                entry(&value, SECRET_VARIABLE).map_err(refused)
            })
            .transpose()
            .map(|config| config.into_iter().collect());
    };
    if secret.is_some() {
        tracing::warn!("{SECRETS_VARIABLE} is set, so {SECRET_VARIABLE} is not used");
    }
    let refused = |variable: String, reason: String| JwtKeyError::HasuraSecret { variable, reason };
    let value = json(list).map_err(|e| refused(SECRETS_VARIABLE.into(), e))?;
    let entries = value
        .as_array()
        .filter(|entries| !entries.is_empty())
        .ok_or_else(|| {
            refused(
                SECRETS_VARIABLE.into(),
                "it must be a list of at least one JWT secret".into(),
            )
        })?;
    let mut configs: Vec<JwtConfig> = Vec::with_capacity(entries.len());
    for (index, value) in entries.iter().enumerate() {
        let variable = format!("{SECRETS_VARIABLE}, entry {}", index + 1);
        let config = entry(value, &variable).map_err(|reason| refused(variable.clone(), reason))?;
        // Hasura finds this out from every request, and refuses each.
        if configs.iter().any(|other| {
            other.token_location == config.token_location && other.issuer == config.issuer
        }) {
            return Err(refused(
                variable,
                "an earlier entry reads its token from the same place and has the same \
                 \"issuer\", so no token could be told to belong to one of them"
                    .into(),
            ));
        }
        configs.push(config);
    }
    Ok(configs)
}

/// The text as JSON. The error says where it stops being JSON and shows none
/// of it.
fn json(text: &str) -> Result<Value, String> {
    serde_json::from_str(text).map_err(|e| {
        format!(
            "it is not valid JSON (line {}, column {}); a JWT secret is an object such as \
             {{\"type\": \"RS256\", \"key\": \"...\"}}",
            e.line(),
            e.column()
        )
    })
}

/// What Hasura reads, and two that Nhost Auth keeps in the same variable for
/// itself.
const KNOWN: &[&str] = &[
    "type",
    "key",
    "jwk_url",
    "audience",
    "issuer",
    "allowed_skew",
    "header",
    "claims_namespace",
    "claims_namespace_path",
    "claims_format",
    "claims_map",
    "kid",
    "signing_key",
];

/// One JWT secret.
fn entry(value: &Value, variable: &str) -> Result<JwtConfig, String> {
    let object = value
        .as_object()
        .ok_or("a JWT secret must be a JSON object")?;
    for name in object.keys().filter(|name| !KNOWN.contains(&name.as_str())) {
        // Not refused, since Hasura does not. A misspelt `audience` is a check
        // that does not happen, so it is said.
        tracing::warn!("{variable}: {name:?} is not a setting, and is ignored");
    }
    // As aeson's `.:?`: `null` is absent.
    let given = |name: &str| object.get(name).filter(|value| !value.is_null());
    let text = |name: &str| -> Result<Option<&str>, String> {
        given(name)
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| format!("{name:?} must be a string"))
            })
            .transpose()
    };

    let mut config = JwtConfig::default();
    match (text("key")?, text("jwk_url")?) {
        (None, None) => return Err("key and jwk_url both cannot be empty".into()),
        (Some(_), Some(_)) => return Err("key, jwk_url both cannot be present".into()),
        (Some(key), None) => {
            let kind = text("type")?.ok_or("\"type\" is needed with \"key\"")?;
            config.keys = Some(JwtKeys::new(KeySet::from_hasura(kind, key)?));
        }
        // `type` beside a URL says nothing, as in Hasura: each fetched key has
        // its own.
        (None, Some(url)) => {
            crate::jwks::check_url(url).map_err(|e| format!("\"jwk_url\": {e}"))?;
            config.jwks_url = Some(url.to_string());
        }
    }

    config.audiences = match given("audience") {
        None => Vec::new(),
        Some(Value::String(audience)) => vec![audience.clone()],
        Some(Value::Array(list)) => list
            .iter()
            .map(|item| item.as_str().map(str::to_string))
            .collect::<Option<_>>()
            .ok_or("\"audience\" must be a string or a list of strings")?,
        Some(_) => return Err("\"audience\" must be a string or a list of strings".into()),
    };
    if given("audience").is_some()
        && (config.audiences.is_empty() || config.audiences.iter().any(String::is_empty))
    {
        return Err("\"audience\" is empty".into());
    }
    config.issuer = text("issuer")?.map(str::to_string);
    if config.issuer.as_deref() == Some("") {
        return Err("\"issuer\" is empty".into());
    }
    config.allowed_skew = given("allowed_skew")
        .map(|skew| {
            skew.as_u64()
                .ok_or("\"allowed_skew\" must be a whole number of seconds, 0 or more")
        })
        .transpose()?;
    config.token_location = match given("header") {
        None => TokenLocation::Authorization,
        Some(header) => token_location(header)?,
    };
    config.hasura_claims = Some(HasuraClaims(claims_source(object, &text)?));
    Ok(config)
}

fn token_location(header: &Value) -> Result<TokenLocation, String> {
    let field = |name: &str| {
        header
            .get(name)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("\"header\" must be an object with a {name:?}"))
    };
    let kind = field("type")?;
    if kind.eq_ignore_ascii_case("Authorization") {
        return Ok(TokenLocation::Authorization);
    }
    let cookie = kind.eq_ignore_ascii_case("Cookie");
    if !cookie && !kind.eq_ignore_ascii_case("CustomHeader") {
        return Err("expected 'type' is 'Authorization' or 'Cookie' or 'CustomHeader'".into());
    }
    let name = field("name")?;
    // RFC 9110's token, which is what both a header's and a cookie's name is.
    let token = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c);
    if name.is_empty() || !name.chars().all(token) {
        return Err(format!("\"header\": {name:?} is not a name it can have"));
    }
    if cookie {
        return Ok(TokenLocation::Cookie(name.to_string()));
    }
    if name.eq_ignore_ascii_case("authorization") || name.eq_ignore_ascii_case("cookie") {
        return Err(format!(
            "\"header\": {name:?} is not a custom header; use the \"type\" for it"
        ));
    }
    Ok(TokenLocation::Header(name.to_ascii_lowercase()))
}

fn claims_source<'a>(
    object: &'a Map<String, Value>,
    text: &dyn Fn(&str) -> Result<Option<&'a str>, String>,
) -> Result<Source, String> {
    let path = |path: &str| {
        ClaimPath::hasura(path).map_err(|e| format!("{path:?} is not a JSON path: {e}"))
    };
    let at = match (text("claims_namespace")?, text("claims_namespace_path")?) {
        (None, None) => Namespace::Claim(NAMESPACE.to_string()),
        (Some(name), None) => Namespace::Claim(name.to_string()),
        (None, Some(text)) => Namespace::Path(
            path(text).map_err(|e| format!("\"claims_namespace_path\": {e}"))?,
            text.to_string(),
        ),
        (Some(_), Some(_)) => {
            return Err("claims_namespace and claims_namespace_path both cannot be set".into())
        }
    };
    let stringified = match text("claims_format")? {
        None | Some("json") => false,
        Some("stringified_json") => true,
        Some(_) => return Err("\"claims_format\" must be \"json\" or \"stringified_json\"".into()),
    };
    // A map is used instead of a namespace, whose settings are checked all
    // the same.
    let map = match object.get("claims_map") {
        None | Some(Value::Null) => return Ok(Source::Namespace { at, stringified }),
        Some(Value::Object(map)) => map,
        Some(_) => return Err("\"claims_map\" must be an object".into()),
    };

    let mut allowed_roles_at = None;
    let mut default_role_at = None;
    let mut others: Vec<(String, Mapped)> = Vec::new();
    for (name, value) in map {
        let at = |e: String| format!("\"claims_map\", {name}: {e}");
        let lowered = name.to_ascii_lowercase();
        if !is_session_variable(&lowered) {
            tracing::warn!("claims_map: {name:?} is not an x-hasura-* name, and is ignored");
            continue;
        }
        let list = lowered == ALLOWED_ROLES;
        let check = |value: &Value| match list {
            true => allowed_roles(value).map(drop),
            false if value.is_string() => Ok(()),
            false => Err(format!("expected a string, not {}", kind(value))),
        };
        let mapped = match value {
            Value::Object(entry) => {
                let text = entry
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| at("an object needs a \"path\"".into()))?;
                let default = entry.get("default").filter(|value| !value.is_null());
                if let Some(default) = default {
                    check(default).map_err(|e| at(format!("\"default\": {e}")))?;
                }
                Mapped::At {
                    path: path(text).map_err(at)?,
                    default: default.cloned(),
                }
            }
            literal => {
                check(literal).map_err(at)?;
                Mapped::Literal(literal.clone())
            }
        };
        let twice = match lowered.as_str() {
            ALLOWED_ROLES => allowed_roles_at.replace(mapped).is_some(),
            DEFAULT_ROLE => default_role_at.replace(mapped).is_some(),
            _ => {
                let twice = others.iter().any(|(other, _)| *other == lowered);
                others.push((lowered, mapped));
                twice
            }
        };
        if twice {
            return Err(at("it is given more than once".into()));
        }
    }
    let needed = |name: &str| format!("\"claims_map\": {name} is expected but not found");
    Ok(Source::Map {
        allowed_roles: allowed_roles_at.ok_or_else(|| needed(ALLOWED_ROLES))?,
        default_role: default_role_at.ok_or_else(|| needed(DEFAULT_ROLE))?,
        others,
    })
}

#[cfg(test)]
mod tests;
