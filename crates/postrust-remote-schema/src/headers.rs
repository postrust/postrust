//! The headers of a forwarded request: the configured ones, and what the
//! remote is told of the caller where it was asked for.
//!
//! Where a name is in more than one place, a configured header wins over a
//! session variable, and that over a header of the client's, as in Hasura.
//! Names are compared with `_` and `-` as one, because many servers (anything
//! speaking CGI or WSGI) hand their application both under one name: a
//! client's `x_hasura_user_id` would be read there as the session variable.

use crate::config::RemoteSchema;
use postrust_server::graphql::context::GraphQLContext;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use std::collections::HashSet;

const SESSION_PREFIX: &str = "x-hasura-";
const ROLE: &str = "x-hasura-role";

/// What proves a caller is this server's administrator, and its old name. The
/// server keeps them out of a session, but not in every spelling: a claim
/// called `x-hasura-admin_secret` gets here.
const SECRETS: &[&str] = &["x-hasura-admin-secret", "x-hasura-access-key"];

/// Headers of the client's request that are about that request, and so not
/// passed on: Hasura's `commonClientHeadersIgnored`, then the hop-by-hop ones.
/// The same list as `NOT_FORWARDED` in `postrust-server/src/validate.rs`,
/// whose admin secret is covered here by [`SESSION_PREFIX`]; and two more that
/// would misdescribe the new request.
const NOT_FORWARDED: &[&str] = &[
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
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    // Not on the server's list. The body is this server's, not compressed,
    // and sent without waiting to be told to go on.
    "content-encoding",
    "expect",
];

/// Of those, what Hasura passes on under another name.
const RENAMED: &[(&str, &str)] = &[
    ("host", "x-forwarded-host"),
    ("user-agent", "x-forwarded-user-agent"),
    ("origin", "x-forwarded-origin"),
];

/// Everything to send with a request made for `caller`.
///
/// Fails, and nothing should be sent, if the remote would be told less about
/// the caller than it was meant to be. Many a service takes a request with no
/// user in it for one of its operator's own, so a variable left out may open
/// more than it closes. An error names the header and never its value.
pub(crate) fn outgoing(
    remote: &RemoteSchema,
    configured: &HeaderMap,
    caller: Option<&GraphQLContext>,
) -> Result<HeaderMap, String> {
    let mut headers = configured.clone();
    if !remote.session_variables && !remote.client_headers {
        return Ok(headers);
    }
    let caller = caller.ok_or("it is not known who is asking")?;
    let fixed: HashSet<String> = configured.keys().map(|name| plain(name.as_str())).collect();

    if remote.session_variables {
        // The database role stands in for a Hasura role nobody named. One
        // that happens to be called this makes nobody an administrator here,
        // and must not there.
        if caller.hasura_role.is_none()
            && caller.acting_role() == postrust_auth::hasura::ADMIN_ROLE
            && !fixed.contains(ROLE)
        {
            return Err(format!(
                "the caller has no Hasura role, and its database role cannot be sent as {ROLE:?}"
            ));
        }
        let session = caller.hasura_session();
        let session = session.as_object().ok_or("the session cannot be read")?;
        for (name, value) in session {
            let known_as = plain(name);
            if fixed.contains(&known_as) || SECRETS.contains(&known_as.as_str()) {
                continue;
            }
            let value = value
                .as_str()
                .ok_or_else(|| format!("the session variable {name:?} is not text"))?;
            let (name, value) = header(name, value).ok_or_else(|| {
                format!("the session variable {name:?} cannot be sent as a header")
            })?;
            headers.insert(name, value);
        }
    }

    if remote.client_headers {
        let given = caller.client_headers.as_slice();
        let own: HashSet<String> = given.iter().map(|(name, _)| plain(name)).collect();
        for (name, value) in given {
            let mut name = name.as_str();
            let mut known_as = plain(name);
            // Dropped whether or not session variables are sent: what a
            // client says of itself under these names is not verified.
            if known_as.starts_with(SESSION_PREFIX) || known_as.starts_with("sec-websocket-") {
                continue;
            }
            if NOT_FORWARDED.contains(&known_as.as_str()) {
                match RENAMED.iter().find(|(from, _)| *from == known_as) {
                    // One the client, or a proxy before this server, has
                    // already set says more.
                    Some((_, to)) if !own.contains(*to) => {
                        name = to;
                        known_as = to.to_string();
                    }
                    _ => continue,
                }
            }
            if fixed.contains(&known_as) {
                continue;
            }
            let (name, value) = header(name, value)
                .ok_or_else(|| format!("the client's header {name:?} cannot be sent on"))?;
            // Not `insert`: a request may have several of one name.
            headers.append(name, value);
        }
    }
    Ok(headers)
}

/// A name as every server would read it.
fn plain(name: &str) -> String {
    name.to_ascii_lowercase().replace('_', "-")
}

/// A header that arrives as it is here, or nothing. Space around a value is
/// taken off by whoever receives it, which would make `"admin "` another role.
fn header(name: &str, value: &str) -> Option<(HeaderName, HeaderValue)> {
    if value.trim_matches([' ', '\t']).len() != value.len() {
        return None;
    }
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

    fn caller(
        hasura_role: Option<&str>,
        database_role: &str,
        session: &[(&str, &str)],
        client: &[(&str, &str)],
    ) -> GraphQLContext {
        let owned = |(name, value): &(&str, &str)| (name.to_string(), value.to_string());
        GraphQLContext::new(
            sqlx::PgPool::connect_lazy("postgres://nobody@127.0.0.1:1/nowhere").unwrap(),
            Default::default(),
            postrust_auth::AuthResult {
                role: database_role.to_string(),
                claims: Default::default(),
            },
        )
        .with_identity(hasura_role.map(str::to_string), false)
        .with_session(session.iter().map(owned).collect())
        .with_client_headers(std::sync::Arc::new(client.iter().map(owned).collect()))
    }

    fn remote() -> RemoteSchema {
        RemoteSchema::new("a", "https://example.com/graphql")
    }

    /// What is sent, sorted, or why nothing is.
    fn sent(remote: RemoteSchema, caller: &GraphQLContext) -> Result<Vec<String>, String> {
        let (_, configured) = remote.resolve().unwrap();
        let headers = outgoing(&remote, &configured, Some(caller))?;
        assert!(headers.values().all(HeaderValue::is_sensitive));
        let mut sent: Vec<String> = headers
            .iter()
            .map(|(name, value)| format!("{name}: {}", value.to_str().unwrap()))
            .collect();
        sent.sort();
        Ok(sent)
    }

    #[tokio::test]
    async fn a_database_role_called_admin_is_not_an_administrator_there() {
        let admin = caller(None, "admin", &[], &[]);
        let refused = sent(remote().send_session_variables(), &admin).unwrap_err();
        assert!(refused.contains("x-hasura-role"), "{refused}");
        // A configured role is sent whoever asks, so there is nothing to mistake.
        assert_eq!(
            sent(
                remote()
                    .send_session_variables()
                    .header("x-hasura-role", "guest"),
                &admin
            )
            .unwrap(),
            ["x-hasura-role: guest"]
        );
        let web = caller(None, "web_anon", &[], &[]);
        assert_eq!(
            sent(remote().send_session_variables(), &web).unwrap(),
            ["x-hasura-role: web_anon"]
        );
        let named = caller(Some("admin"), "web_anon", &[], &[]);
        assert_eq!(
            sent(remote().send_session_variables(), &named).unwrap(),
            ["x-hasura-role: admin"]
        );
    }

    #[test]
    fn an_unknown_caller_is_refused_only_where_it_would_be_described() {
        let none = HeaderMap::new();
        assert!(outgoing(&remote(), &none, None).is_ok());
        assert!(outgoing(&remote().send_session_variables(), &none, None).is_err());
        assert!(outgoing(&remote().forward_client_headers(), &none, None).is_err());
    }

    #[tokio::test]
    async fn a_header_of_several_values_keeps_them_and_a_configured_one_replaces_all() {
        let client = caller(
            Some("user"),
            "web_anon",
            &[],
            &[("x-tag", "a"), ("x-tag", "b"), ("X_Key", "theirs")],
        );
        assert_eq!(
            sent(
                remote().forward_client_headers().header("x-key", "ours"),
                &client
            )
            .unwrap(),
            ["x-key: ours", "x-tag: a", "x-tag: b"]
        );
    }

    #[tokio::test]
    async fn what_the_client_is_goes_under_the_names_hasura_gives_it() {
        let request = [("host", "api"), ("user-agent", "curl"), ("origin", "o")];
        assert_eq!(
            sent(
                remote().forward_client_headers(),
                &caller(Some("user"), "web_anon", &[], &request)
            )
            .unwrap(),
            [
                "x-forwarded-host: api",
                "x-forwarded-origin: o",
                "x-forwarded-user-agent: curl"
            ]
        );
        let proxied = [("host", "inside"), ("x-forwarded-host", "outside")];
        assert_eq!(
            sent(
                remote().forward_client_headers(),
                &caller(Some("user"), "web_anon", &[], &proxied)
            )
            .unwrap(),
            ["x-forwarded-host: outside"]
        );
    }
}
