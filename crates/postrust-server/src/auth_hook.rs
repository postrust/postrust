//! Hasura's webhook authentication (`HASURA_GRAPHQL_AUTH_HOOK`): another
//! server is asked who a GraphQL caller is.
//!
//! The hook is sent the caller's headers and answers with session variables,
//! as Hasura's does: `200` and a JSON object of `X-Hasura-*` strings, of
//! which `X-Hasura-Role` is required; `401` to refuse the caller. Anything
//! else is this deployment's fault rather than the caller's, and is said so
//! without the detail, which goes to the log.
//!
//! What it settles is the Hasura role and the session variables. The database
//! role a transaction runs as is not the hook's to choose: it is the anonymous
//! role, as it is for a request the admin secret settles.
//!
//! Differences from Hasura, all deliberate:
//!
//! - In `POST` mode the body carries `headers` and not `request`: who is
//!   asking is settled before the operation is read, and over a WebSocket
//!   once for every operation the connection will run.
//! - Over HTTP the hook is asked at every request, however long it says its
//!   answer holds (`Cache-Control: max-age`, or `Expires` where there is no
//!   `max-age`). That ends a WebSocket connection's identity and nothing else.
//! - A reserved name in the answer (`X-Hasura-Admin-Secret` and the like) is
//!   dropped rather than becoming a session variable.

use crate::outbound;
use axum::http::HeaderMap;
use postrust_core::AppConfig;
use std::collections::HashMap;
use std::time::Duration;

/// How long the hook is waited for. Every request waits on it, so not long.
const TIMEOUT: Duration = Duration::from_secs(10);

/// The longest answer read. A session is a handful of short strings.
const MAX_ANSWER: usize = 64 * 1024;

/// Headers that describe the client's request rather than the client, and so
/// are not passed on: Hasura's list (`commonClientHeadersIgnored`), the
/// hop-by-hop headers, and the admin secret, which is this server's to check
/// and no one else's to see.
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
    "content-encoding",
    "expect",
    "x-hasura-admin-secret",
    "x-hasura-access-key",
];

/// What the hook said about one caller.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Answer {
    /// Who the caller is.
    Identity {
        role: String,
        session: HashMap<String, String>,
        /// When the answer stops holding, in seconds since the epoch, where
        /// the hook said.
        expires_at: Option<i64>,
    },
    /// The hook refused the caller.
    Unauthorized,
    /// The hook could not be asked, or what it said could not be read. Why is
    /// in the log; a caller is told only that it happened.
    Failed,
}

/// The hook, and how it is asked.
#[derive(Debug, Clone)]
pub(crate) struct AuthHook {
    client: outbound::Client,
    url: reqwest::Url,
    post: bool,
}

impl AuthHook {
    /// The hook the configuration names, if it names one.
    ///
    /// A hook without an admin secret is refused, as Hasura refuses it: the
    /// secret is what keeps a caller from reaching past the hook, and what an
    /// operator uses when the hook is down.
    pub(crate) fn from_config(config: &AppConfig) -> Result<Option<Self>, String> {
        let Some(written) = config.hasura_auth_hook.as_deref() else {
            if config.hasura_auth_hook_mode.is_some() {
                tracing::warn!(
                    "PGRST_HASURA_AUTH_HOOK_MODE has no effect, because no hook is set \
                     (PGRST_HASURA_AUTH_HOOK)"
                );
            }
            return Ok(None);
        };
        if config.hasura_admin_secret.is_none() {
            return Err(
                "PGRST_HASURA_AUTH_HOOK needs an admin secret (PGRST_HASURA_ADMIN_SECRET)"
                    .to_string(),
            );
        }
        // Not echoed in the error: an address can carry a credential.
        let url = reqwest::Url::parse(written)
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
            .ok_or("PGRST_HASURA_AUTH_HOOK is not an http or https address")?;
        let post = match config.hasura_auth_hook_mode.as_deref() {
            None => false,
            Some(mode) if mode.eq_ignore_ascii_case("get") => false,
            Some(mode) if mode.eq_ignore_ascii_case("post") => true,
            Some(_) => return Err("PGRST_HASURA_AUTH_HOOK_MODE is neither GET nor POST".into()),
        };
        let client = outbound::Client::new(|| {
            reqwest::Client::builder()
                // A redirect would carry the caller's credentials to an address
                // nobody configured.
                .redirect(reqwest::redirect::Policy::none())
                .timeout(TIMEOUT)
                .user_agent(concat!("postrust/", env!("CARGO_PKG_VERSION")))
        })
        .map_err(|e| format!("the HTTP client for the auth hook could not be built: {e}"))?;
        client.deny_private(config.outbound_deny_private);
        client
            .check(&url)
            .map_err(|e| format!("PGRST_HASURA_AUTH_HOOK: {e}"))?;
        Ok(Some(Self { client, url, post }))
    }

    /// Ask the hook who sent `headers`.
    pub(crate) async fn ask(&self, headers: &HeaderMap) -> Answer {
        match self.asked(headers).await {
            Ok(answer) => answer,
            Err(why) => {
                tracing::warn!("The auth hook could not settle a request: {why}");
                Answer::Failed
            }
        }
    }

    async fn asked(&self, headers: &HeaderMap) -> Result<Answer, String> {
        let forwarded = headers.iter().filter(|(name, _)| {
            let name = name.as_str();
            !NOT_FORWARDED.contains(&name) && !name.starts_with("sec-websocket-")
        });
        let call = if self.post {
            // A header that is not text cannot be put in JSON, and is left
            // out; one given twice keeps its first value.
            let mut sent = serde_json::Map::new();
            for (name, value) in forwarded {
                if let Ok(value) = value.to_str() {
                    sent.entry(name.as_str())
                        .or_insert_with(|| serde_json::Value::from(value));
                }
            }
            self.client
                .requests()
                .post(self.url.clone())
                .json(&serde_json::json!({ "headers": sent }))
        } else {
            let mut call = self.client.requests().get(self.url.clone());
            for (name, value) in forwarded {
                call = call.header(name, value);
            }
            call
        };

        let mut answer = self.client.send(call).await.map_err(|e| match e {
            e if e.is_refused() => e.describe(),
            outbound::Error::Request(e) => plain(&e).to_string(),
            e => e.to_string(),
        })?;
        let status = answer.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Ok(Answer::Unauthorized);
        }
        if status != reqwest::StatusCode::OK {
            return Err(format!("it answered {}", status.as_u16()));
        }
        let header = |name| {
            let value = answer.headers().get(name);
            value
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        };
        let cache_control = header(reqwest::header::CACHE_CONTROL);
        let expires = header(reqwest::header::EXPIRES);
        let mut body: Vec<u8> = Vec::new();
        while let Some(chunk) = answer.chunk().await.map_err(|e| plain(&e).to_string())? {
            if body.len() + chunk.len() > MAX_ANSWER {
                return Err(format!("its answer is longer than {MAX_ANSWER} bytes"));
            }
            body.extend_from_slice(&chunk);
        }
        read(
            &body,
            cache_control.as_deref(),
            expires.as_deref(),
            unix_now(),
        )
    }
}

/// An error without the URL in it: reqwest's own text carries the address,
/// and this ends up in a log.
fn plain(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "it timed out"
    } else if error.is_connect() {
        "it could not be connected to"
    } else if error.is_redirect() {
        "it redirected"
    } else {
        "the request failed"
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

/// The identity in a `200` answer.
///
/// Strict where Hasura is: every value a string, and a role named. An answer
/// that is half readable is not served as the readable half, because the half
/// that was dropped may be the tenant a row filter reads.
fn read(
    body: &[u8],
    cache_control: Option<&str>,
    expires: Option<&str>,
    now: i64,
) -> Result<Answer, String> {
    let said: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| "its answer is not JSON".to_string())?;
    let fields = said
        .as_object()
        .ok_or("its answer is not a JSON object".to_string())?;
    let mut pairs: Vec<(&str, &str)> = Vec::with_capacity(fields.len());
    for (name, value) in fields {
        let value = value
            .as_str()
            .ok_or_else(|| format!("{name:?} in its answer is not a string"))?;
        pairs.push((name.as_str(), value));
    }
    let role = pairs
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("x-hasura-role"))
        .map(|(_, role)| role.to_string())
        .filter(|role| !role.is_empty())
        .ok_or("its answer names no X-Hasura-Role".to_string())?;
    Ok(Answer::Identity {
        role,
        session: postrust_auth::hasura::session_from_headers(&pairs),
        // `max-age` first, as Hasura reads them and as HTTP ranks them.
        expires_at: max_age(cache_control)
            .map(|seconds| now.saturating_add(seconds))
            .or_else(|| expiry(expires, now)),
    })
}

/// The moment an `Expires` header names, where it is still to come.
///
/// One already past is read as `max-age=0` is: an answer not to be kept,
/// which over HTTP is already so, and not a connection ended as it opens. A
/// date that cannot be read says nothing, as in HTTP.
fn expiry(expires: Option<&str>, now: i64) -> Option<i64> {
    chrono::DateTime::parse_from_rfc2822(expires?.trim())
        .ok()
        .map(|at| at.timestamp())
        .filter(|at| *at > now)
}

/// The `max-age` of a `Cache-Control` header, in seconds.
///
/// Zero says not to keep the answer, which over HTTP is already so, and is
/// not read as an identity that has expired by the time it is used.
fn max_age(cache_control: Option<&str>) -> Option<i64> {
    cache_control?.split(',').find_map(|directive| {
        let (name, value) = directive.split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case("max-age")
            .then(|| value.trim().trim_matches('"').parse::<i64>().ok())
            .flatten()
            .filter(|seconds| *seconds > 0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(hook: Option<&str>, mode: Option<&str>, secret: Option<&str>) -> AppConfig {
        let mut config = AppConfig::default();
        config.hasura_auth_hook = hook.map(str::to_string);
        config.hasura_auth_hook_mode = mode.map(str::to_string);
        config.hasura_admin_secret = secret.map(str::to_string);
        config
    }

    #[test]
    fn an_answer_becomes_a_role_and_a_session() {
        let body = br#"{"X-Hasura-Role":"user","X-Hasura-User-Id":"7","X-Hasura-Org-Id":"3"}"#;
        let Ok(Answer::Identity {
            role,
            session,
            expires_at,
        }) = read(body, None, None, 100)
        else {
            panic!("not read");
        };
        assert_eq!(role, "user");
        assert_eq!(session["user_id"], "7");
        assert_eq!(session["org_id"], "3");
        assert_eq!(expires_at, None);
    }

    #[test]
    fn an_answer_that_is_not_wholly_readable_is_refused() {
        for body in [
            &br#"{"X-Hasura-User-Id":"7"}"#[..],
            br#"{"X-Hasura-Role":""}"#,
            br#"{"X-Hasura-Role":"user","X-Hasura-User-Id":7}"#,
            br#"["X-Hasura-Role"]"#,
            b"user",
        ] {
            assert!(read(body, None, None, 0).is_err(), "{body:?}");
        }
    }

    #[test]
    fn a_reserved_name_in_an_answer_is_not_a_session_variable() {
        let body = br#"{"x-hasura-role":"user","x-hasura-admin-secret":"s","Other":"x"}"#;
        let Ok(Answer::Identity { session, .. }) = read(body, None, None, 0) else {
            panic!("not read");
        };
        assert!(!session.contains_key("admin_secret"), "{session:?}");
        assert!(!session.contains_key("other"), "{session:?}");
    }

    #[test]
    fn an_answer_holds_for_as_long_as_it_says() {
        let body = br#"{"X-Hasura-Role":"user"}"#;
        let expires = |header| match read(body, header, None, 1000) {
            Ok(Answer::Identity { expires_at, .. }) => expires_at,
            other => panic!("{other:?}"),
        };
        assert_eq!(expires(Some("max-age=60")), Some(1060));
        assert_eq!(expires(Some("private, Max-Age = 5")), Some(1005));
        assert_eq!(expires(Some("no-store")), None);
        assert_eq!(expires(Some("max-age=0")), None);
        assert_eq!(expires(Some("max-age=-1")), None);
        assert_eq!(expires(Some("max-age=soon")), None);

        // 1000 seconds in is 00:16:40 on the first of January 1970.
        let by_date = |cache_control, date| match read(body, cache_control, Some(date), 1000) {
            Ok(Answer::Identity { expires_at, .. }) => expires_at,
            other => panic!("{other:?}"),
        };
        assert_eq!(by_date(None, "Thu, 01 Jan 1970 00:17:40 GMT"), Some(1060));
        assert_eq!(
            by_date(None, " Thu, 01 Jan 1970 00:17:40 +0000 "),
            Some(1060)
        );
        // `max-age` wins where both are given, and a zero does not hand over.
        assert_eq!(
            by_date(Some("max-age=5"), "Thu, 01 Jan 1970 00:17:40 GMT"),
            Some(1005)
        );
        assert_eq!(by_date(None, "Thu, 01 Jan 1970 00:16:40 GMT"), None);
        assert_eq!(by_date(None, "Thu, 01 Jan 1970 00:00:00 GMT"), None);
        assert_eq!(by_date(None, "0"), None);
        assert_eq!(by_date(None, "tomorrow"), None);
    }

    #[test]
    fn a_hook_needs_a_secret_and_an_address_that_can_be_called() {
        let hook = "http://127.0.0.1:9/hook";
        assert!(matches!(
            AuthHook::from_config(&config(None, None, None)),
            Ok(None)
        ));
        assert!(AuthHook::from_config(&config(Some(hook), None, None)).is_err());
        assert!(AuthHook::from_config(&config(Some("ftp://x/y"), None, Some("s"))).is_err());
        assert!(AuthHook::from_config(&config(Some("hook"), None, Some("s"))).is_err());
        assert!(AuthHook::from_config(&config(Some(hook), Some("PUT"), Some("s"))).is_err());
        let get = AuthHook::from_config(&config(Some(hook), None, Some("s")));
        assert!(matches!(get, Ok(Some(AuthHook { post: false, .. }))));
        let post = AuthHook::from_config(&config(Some(hook), Some("post"), Some("s")));
        assert!(matches!(post, Ok(Some(AuthHook { post: true, .. }))));
    }

    #[tokio::test]
    async fn a_hook_at_a_private_address_is_refused_where_that_is_asked_for() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut config = config(None, None, Some("s"));
        config.outbound_deny_private = true;

        // An address stops the start.
        config.hasura_auth_hook = Some(format!("http://127.0.0.1:{port}/hook"));
        let refused = AuthHook::from_config(&config).unwrap_err();
        assert!(refused.contains("PGRST_HASURA_AUTH_HOOK"), "{refused}");
        assert!(!refused.contains("127.0.0.1"), "{refused}");

        // A name is looked up when the hook is asked, and settles nothing.
        config.hasura_auth_hook = Some(format!("http://localhost:{port}/hook"));
        let hook = AuthHook::from_config(&config).unwrap().unwrap();
        let why = hook.asked(&HeaderMap::new()).await.unwrap_err();
        assert!(why.contains("not a public one"), "{why}");
        assert!(matches!(hook.ask(&HeaderMap::new()).await, Answer::Failed));
        let connected = tokio::time::timeout(Duration::from_millis(100), listener.accept());
        assert!(connected.await.is_err(), "it was connected to");
    }
}
