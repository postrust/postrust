//! The headers of a request to a handler: the configured ones, and the
//! client's where the action asks for them.
//!
//! A configured header replaces a client's of the same name. Names are
//! compared with `_` and `-` as one, because many servers (anything speaking
//! CGI or WSGI) hand their application both under one name: a client's
//! `x_action_secret` would be read there as the configured header.

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use std::collections::{BTreeSet, HashSet};

const SESSION_PREFIX: &str = "x-hasura-";

/// Headers about the client's own request, which Hasura does not pass on unless
/// it is given another list: its `commonClientHeadersIgnored`.
pub(crate) const IGNORED_BY_HASURA: &[&str] = &[
    "content-length",
    "content-md5",
    "user-agent",
    "host",
    "origin",
    "referer",
    "accept",
    "accept-encoding",
    "accept-language",
    "accept-datetime",
    "cache-control",
    "connection",
    "dnt",
    "content-type",
];

/// The hop-by-hop headers, and two that would misdescribe the new request.
/// With those above, what `postrust-remote-schema/src/headers.rs` holds back.
const HOP_BY_HOP: &[&str] = &[
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "content-encoding",
    "expect",
];

/// Of those, what Hasura passes on under another name.
const RENAMED: &[(&str, &str)] = &[
    ("host", "x-forwarded-host"),
    ("user-agent", "x-forwarded-user-agent"),
    ("origin", "x-forwarded-origin"),
];

/// The `configured` headers and those of the client's own, `given`, that go
/// on. As [`passed_on`].
pub(crate) fn with_clients(
    configured: &HeaderMap,
    ignored: &BTreeSet<String>,
    given: &[(String, String)],
) -> Result<HeaderMap, String> {
    let mut headers = configured.clone();
    for (name, value) in passed_on(configured, ignored, given)? {
        // Not `insert`: a request may have several of one name.
        headers.append(name, value);
    }
    Ok(headers)
}

/// Of the client's headers, `given`, those that go on to the handler: less
/// what is never sent, what the action ignores, and what is `configured`. An
/// error names a header and never its value.
///
/// What this lets through it lets through again, under the same names. That is
/// how the headers of an asynchronous action are checked both when they are
/// stored and when they are sent.
pub(crate) fn passed_on(
    configured: &HeaderMap,
    ignored: &BTreeSet<String>,
    given: &[(String, String)],
) -> Result<Vec<(HeaderName, HeaderValue)>, String> {
    let mut headers = Vec::new();
    let withheld: HashSet<String> = configured
        .keys()
        .map(|name| plain(name.as_str()))
        .chain(ignored.iter().map(|name| plain(name)))
        .collect();
    let own: HashSet<String> = given.iter().map(|(name, _)| plain(name)).collect();
    for (name, value) in given {
        let mut name = name.as_str();
        let mut known_as = plain(name);
        // What a client says of itself under these names is not verified. The
        // session that is goes in the body.
        if known_as.starts_with(SESSION_PREFIX) || known_as.starts_with("sec-websocket-") {
            continue;
        }
        if is_held_back(&known_as) {
            match RENAMED.iter().find(|(from, _)| *from == known_as) {
                // One the client, or a proxy before this server, has already
                // set says more.
                Some((_, to)) if !own.contains(*to) => {
                    name = to;
                    known_as = to.to_string();
                }
                _ => continue,
            }
        }
        if withheld.contains(&known_as) {
            continue;
        }
        headers.push(
            header(name, value)
                .ok_or_else(|| format!("the client's header {name:?} cannot be sent on"))?,
        );
    }
    Ok(headers)
}

/// Whether a header says how the body is framed, which only the client that
/// sends it knows.
pub(crate) fn is_framing(name: &str) -> bool {
    matches!(name, "content-length" | "transfer-encoding" | "connection")
}

fn is_held_back(name: &str) -> bool {
    IGNORED_BY_HASURA.contains(&name) || HOP_BY_HOP.contains(&name)
}

/// A name as every server would read it.
pub(crate) fn plain(name: &str) -> String {
    name.to_ascii_lowercase().replace('_', "-")
}

fn header(name: &str, value: &str) -> Option<(HeaderName, HeaderValue)> {
    let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
    // Bytes, since `from_str` takes ASCII alone. Hasura sends UTF-8 as it is.
    let mut value = HeaderValue::from_bytes(value.as_bytes()).ok()?;
    // Kept out of any `Debug` output further down.
    value.set_sensitive(true);
    Some((name, value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn sent(client: &[(&str, &str)], configured: &[(&str, &str)], ignored: &[&str]) -> Vec<String> {
        let given: Vec<_> = client
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        let configured: HeaderMap = configured
            .iter()
            .map(|(name, value)| header(name, value).unwrap())
            .collect();
        let ignored = ignored.iter().map(|name| name.to_string()).collect();
        let headers = with_clients(&configured, &ignored, &given).unwrap();
        // Stored in between, they come out the same.
        let stored: Vec<_> = passed_on(&configured, &ignored, &given)
            .unwrap()
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_string()))
            .collect();
        assert_eq!(
            with_clients(&configured, &ignored, &stored).unwrap(),
            headers
        );
        let mut sent: Vec<String> = headers
            .iter()
            .map(|(name, value)| format!("{name}: {}", value.to_str().unwrap()))
            .collect();
        sent.sort();
        sent
    }

    #[test]
    fn credentials_go_on_and_what_is_about_the_request_does_not() {
        let mut client = vec![
            ("authorization", "Bearer a"),
            ("cookie", "b=1"),
            ("x-tag", "1"),
            ("x-tag", "2"),
            ("host", "api"),
            ("user-agent", "curl"),
            ("X-Hasura-Role", "admin"),
            ("x_hasura_user_id", "1"),
            ("x-hasura-admin-secret", "s"),
            ("sec-websocket-key", "k"),
        ];
        client.extend(
            IGNORED_BY_HASURA
                .iter()
                .chain(HOP_BY_HOP)
                .filter(|name| !matches!(**name, "host" | "user-agent" | "origin"))
                .map(|name| (*name, "x")),
        );
        assert_eq!(
            sent(&client, &[], &[]),
            [
                "authorization: Bearer a",
                "cookie: b=1",
                "x-forwarded-host: api",
                "x-forwarded-user-agent: curl",
                "x-tag: 1",
                "x-tag: 2",
            ]
        );
    }

    #[test]
    fn a_configured_header_replaces_and_an_ignored_one_is_dropped() {
        let client = [("X_Secret", "theirs"), ("x-secret", "t"), ("cookie", "b")];
        assert_eq!(
            sent(&client, &[("x-secret", "ours")], &["Cookie"]),
            ["x-secret: ours"]
        );
    }
}
