//! Which token a request offers, and who it says is asking.
//!
//! A [`JwtConfig`] says where a request carries its token
//! ([`JwtConfig::token_location`]), and may be followed by others
//! ([`JwtConfig::alternatives`]) that say it differently. The functions here
//! take a request's headers and do the choosing, so that every place a
//! request is authenticated -- REST, GraphQL, a host's own routes -- chooses
//! alike.
//!
//! Only the configured places are looked at. A token in a cookie, on a server
//! told to read `Authorization`, is not a token; and the other way round.
//!
//! # A token in a cookie
//!
//! A browser attaches a cookie to a request whichever site made it, so a
//! server that reads its token from one has to consider requests its own
//! pages did not make (CSRF). Nothing here defends against that, and nothing
//! here reads a cookie unless a Hasura JWT secret names one. See
//! `docs/authentication.md`.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::Value;

use crate::jwt::validate;
use crate::{extract_bearer_token, AuthResult, ClaimFault, HasuraClaimsError, JwtConfig, JwtError};

/// Where a request carries its token.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum TokenLocation {
    /// `Authorization: Bearer <token>`.
    #[default]
    Authorization,
    /// The cookie of this name, whose whole value is the token. The name is
    /// compared as it is, as cookie names are.
    Cookie(String),
    /// The header of this name, lowercase, whose whole value is the token.
    Header(String),
}

/// Why a request was not authenticated.
///
/// [`JwtError`] and what it has no variant for. Converting to a `JwtError`
/// ([`From`]) keeps the refusal and loses the detail.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AuthFailure {
    /// The token, or the lack of one, was refused.
    #[error("{0}")]
    Jwt(#[from] JwtError),

    /// The token verified, and its Hasura claims are not what the Hasura JWT
    /// secret says they should be.
    #[error("{0}")]
    HasuraClaims(#[from] HasuraClaimsError),

    /// The token verified, and its `typ` is not one of
    /// [`JwtConfig::token_types`].
    #[error("JWT type is not accepted")]
    TokenType,

    /// The token verified, and the role it names is not in
    /// [`JwtConfig::role_map`].
    #[error("JWT role is not accepted")]
    UnmappedRole,

    /// More than one token was offered and nothing says which is meant, or
    /// more than one configuration could be the one a token is for.
    #[error("Multiple JWTs found")]
    Ambiguous,
}

impl From<AuthFailure> for JwtError {
    fn from(failure: AuthFailure) -> Self {
        match failure {
            AuthFailure::Jwt(error) => error,
            AuthFailure::HasuraClaims(_) | AuthFailure::UnmappedRole => {
                JwtError::Claim(ClaimFault::Unparsable)
            }
            AuthFailure::TokenType | AuthFailure::Ambiguous => JwtError::InvalidHeaderFormat,
        }
    }
}

impl JwtConfig {
    /// This configuration and its [`alternatives`](Self::alternatives).
    pub fn all(&self) -> impl Iterator<Item = &JwtConfig> {
        std::iter::once(self).chain(&self.alternatives)
    }

    /// Whether a token may arrive in a cookie, which a browser sends whichever
    /// site made the request.
    pub fn reads_cookies(&self) -> bool {
        self.all()
            .any(|config| matches!(config.token_location, TokenLocation::Cookie(_)))
    }
}

/// The token a request carries at `location`, if it carries one.
fn token_at<'h>(
    headers: &[(&str, &'h [u8])],
    location: &TokenLocation,
) -> Result<Option<&'h str>, AuthFailure> {
    let unreadable = || AuthFailure::Jwt(JwtError::InvalidHeaderFormat);
    // What an HTTP header's text may be. A token is a subset of it.
    let text = |value: &'h [u8]| {
        std::str::from_utf8(value)
            .ok()
            .filter(|text| text.bytes().all(|b| b == b'\t' || (32..127).contains(&b)))
    };
    let mut found: Vec<&'h [u8]> = Vec::new();
    match location {
        // The first of several, and one that is not text is not there at all:
        // as this header has always been read.
        TokenLocation::Authorization => {
            return headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                .and_then(|(_, value)| text(value))
                .map(extract_bearer_token)
                .transpose()
                .map_err(AuthFailure::from)
        }
        TokenLocation::Header(wanted) => found.extend(
            headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case(wanted))
                .map(|(_, value)| *value),
        ),
        // Compared as bytes: some other cookie not being ASCII is no reason to
        // miss this one.
        TokenLocation::Cookie(wanted) => {
            for (_, cookies) in headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("cookie"))
            {
                for cookie in cookies.split(|b| *b == b';') {
                    let mut parts = cookie.trim_ascii().splitn(2, |b| *b == b'=');
                    let name = parts.next().unwrap_or_default();
                    if name.trim_ascii() == wanted.as_bytes() {
                        found.push(parts.next().unwrap_or_default());
                    }
                }
            }
        }
    }
    // One is a token, whatever is in it: one that is empty or not text is
    // refused, not taken for none. Two is somebody adding theirs -- another
    // subdomain can set a cookie of the same name -- and there is no telling
    // whose the caller's is.
    match found.as_slice() {
        [] => Ok(None),
        [one] => text(one)
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(Some)
            .ok_or_else(unreadable),
        _ => Err(AuthFailure::Ambiguous),
    }
}

/// The `iss` a token claims, unverified: for choosing which configuration to
/// verify it with, and nothing else.
fn claimed_issuer(token: &str) -> Option<String> {
    let payload = URL_SAFE_NO_PAD.decode(token.split('.').nth(1)?).ok()?;
    match serde_json::from_slice::<Value>(&payload).ok()?.get("iss")? {
        Value::String(issuer) => Some(issuer.clone()),
        _ => None,
    }
}

/// A token, and the configuration to verify it with.
pub(crate) struct Selected<'a> {
    pub(crate) token: &'a str,
    pub(crate) config: &'a JwtConfig,
    /// The configuration's place in [`JwtConfig::all`].
    pub(crate) index: usize,
}

/// Choose the token and its configuration, as Hasura does with
/// `HASURA_GRAPHQL_JWT_SECRETS`: of the configurations whose place in the
/// request holds a token, the one whose issuer is the token's -- either having
/// none counts as agreeing. Exactly one has to be left.
///
/// A token's own word is taken for its issuer, which decides nothing but whose
/// key it is then verified with. A single configuration is used without
/// asking, so its refusal is the specific one.
pub(crate) fn select<'a>(
    headers: &[(&str, &'a [u8])],
    config: &'a JwtConfig,
) -> Result<Option<Selected<'a>>, AuthFailure> {
    if config.alternatives.is_empty() {
        return Ok(
            token_at(headers, &config.token_location)?.map(|token| Selected {
                token,
                config,
                index: 0,
            }),
        );
    }
    let mut offered = false;
    let mut chosen = None;
    for (index, config) in config.all().enumerate() {
        let Some(token) = token_at(headers, &config.token_location)? else {
            continue;
        };
        offered = true;
        let agrees = match (&config.issuer, claimed_issuer(token)) {
            (Some(wanted), Some(claimed)) => *wanted == claimed,
            _ => true,
        };
        if agrees
            && chosen
                .replace(Selected {
                    token,
                    config,
                    index,
                })
                .is_some()
        {
            return Err(AuthFailure::Ambiguous);
        }
    }
    match chosen {
        None if offered => Err(JwtError::Claim(ClaimFault::UnexpectedIssuer).into()),
        chosen => Ok(chosen),
    }
}

/// Whether the request offers a token where one is looked for, whatever may be
/// wrong with it. A request that does not is an anonymous one.
pub fn token_offered(headers: &[(&str, &[u8])], config: &JwtConfig) -> bool {
    config
        .all()
        .any(|config| !matches!(token_at(headers, &config.token_location), Ok(None)))
}

/// How many seconds past its `exp` the token a request offers is still
/// accepted: [`JwtConfig::allowed_skew`], of the configuration the token is
/// for. For a host that ends something when the token does.
pub fn expiry_slack(headers: &[(&str, &[u8])], config: &JwtConfig) -> u64 {
    match select(headers, config) {
        Ok(Some(selected)) => selected.config.allowed_skew.unwrap_or(0),
        _ => 0,
    }
}

/// [`crate::ensure_keys`], for a request's headers.
pub async fn ensure_keys_for(headers: &[(&str, &[u8])], config: &JwtConfig) {
    // A choice that cannot be made is refused by the check that follows.
    let Ok(Some(selected)) = select(headers, config) else {
        return;
    };
    if let Some(jwks) = &selected.config.jwks {
        jwks.ensure_for_token(selected.token).await;
    }
}

/// Who a request is, from its headers: every one, by name and value, in the
/// order they came.
///
/// [`crate::authenticate`] for a server whose token may be elsewhere than in
/// `Authorization`, saying more about a refusal.
pub fn authenticate_request(
    headers: &[(&str, &[u8])],
    config: &JwtConfig,
) -> Result<AuthResult, AuthFailure> {
    match select(headers, config)? {
        Some(selected) => validate(selected.token, selected.config),
        None => anonymous(config),
    }
}

/// The answer to a request with no token.
pub(crate) fn anonymous(config: &JwtConfig) -> Result<AuthResult, AuthFailure> {
    match &config.anon_role {
        Some(role) => Ok(AuthResult::anonymous(role)),
        None => Err(JwtError::NoIdentity.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at<'h>(
        headers: &[(&str, &'h str)],
        location: &TokenLocation,
    ) -> Result<Option<&'h str>, AuthFailure> {
        let headers: Vec<(&str, &[u8])> = headers.iter().map(|(n, v)| (*n, v.as_bytes())).collect();
        token_at(&headers, location)
    }

    #[test]
    fn a_cookie_is_found_by_its_exact_name() {
        let cookie = TokenLocation::Cookie("jwt".into());
        for value in [
            "jwt=abc",
            "a=1; jwt=abc; b=2",
            "a=1;jwt=abc",
            "JWT=x; jwt=abc",
        ] {
            assert_eq!(at(&[("Cookie", value)], &cookie).unwrap(), Some("abc"));
        }
        // HTTP/2 may split the header.
        assert_eq!(
            at(&[("cookie", "a=1"), ("cookie", "jwt=abc")], &cookie).unwrap(),
            Some("abc")
        );
        for value in ["a=1", "xjwt=abc", "jwt2=abc", "JWT=abc", "a=jwt=abc", ""] {
            assert_eq!(at(&[("cookie", value)], &cookie).unwrap(), None, "{value}");
        }
        // The other places are not looked at.
        assert_eq!(
            at(&[("authorization", "Bearer abc"), ("jwt", "abc")], &cookie).unwrap(),
            None
        );
        assert_eq!(
            at(&[("cookie", "jwt=abc")], &TokenLocation::Authorization).unwrap(),
            None
        );
    }

    /// Another cookie's bytes do not hide the token, which would make the
    /// caller anonymous.
    #[test]
    fn a_cookie_beside_one_that_is_not_ascii_is_still_found() {
        let cookie = TokenLocation::Cookie("jwt".into());
        let headers: [(&str, &[u8]); 1] = [("cookie", b"name=J\xf6rg; jwt=abc")];
        assert_eq!(token_at(&headers, &cookie).unwrap(), Some("abc"));
        let headers: [(&str, &[u8]); 1] = [("cookie", b"jwt=\xf6")];
        assert!(token_at(&headers, &cookie).is_err());
    }

    #[test]
    fn two_or_an_empty_one_are_refused_and_not_anonymous() {
        let cookie = TokenLocation::Cookie("jwt".into());
        let header = TokenLocation::Header("x-token".into());
        for headers in [
            &[("cookie", "jwt=a; jwt=b")][..],
            &[("cookie", "jwt=a"), ("cookie", "jwt=a")],
        ] {
            assert!(matches!(at(headers, &cookie), Err(AuthFailure::Ambiguous)));
        }
        assert!(matches!(
            at(&[("x-token", "a"), ("X-Token", "b")], &header),
            Err(AuthFailure::Ambiguous)
        ));
        for (headers, location) in [
            (("cookie", "jwt="), &cookie),
            (("cookie", "jwt"), &cookie),
            (("x-token", " "), &header),
        ] {
            assert!(matches!(
                at(&[headers], location),
                Err(AuthFailure::Jwt(JwtError::InvalidHeaderFormat))
            ));
        }
    }

    #[test]
    fn a_custom_header_holds_the_token_alone() {
        let header = TokenLocation::Header("x-token".into());
        assert_eq!(at(&[("X-Token", "abc")], &header).unwrap(), Some("abc"));
        assert_eq!(
            at(&[("authorization", "Bearer abc")], &header).unwrap(),
            None
        );
        // Not a token, and refused as one that does not parse.
        assert_eq!(
            at(&[("x-token", "Bearer abc")], &header).unwrap(),
            Some("Bearer abc")
        );
    }
}
