//! Requests to a handler.
//!
//! Where a request goes is the operator's configuration: no part of a client's
//! query reaches the URL unless a template of the operator's puts it there. A
//! redirect is an error rather than followed, since following one would send
//! the arguments, the session and the credentials to an address nobody
//! configured.
//!
//! Nothing refuses a URL that names or resolves to a private address: an
//! internal service is the normal thing to configure here, and only the
//! operator can configure one.

use crate::config::ConfigError;
use crate::metrics::Outcome;
use postrust_webhook_transform::{Call, Outgoing, Request, Response};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE, SET_COOKIE, USER_AGENT};
use reqwest::{StatusCode, Url};
use serde_json::{Map, Value};
use std::time::Duration;

/// How much of an answer nobody can use goes in the log.
const MAX_LOGGED: usize = 1024;

/// What this server is called in a request, unless it is configured. Not set on
/// the client, which would put it back where a transform removes it.
const AGENT: &str = concat!("postrust-actions/", env!("CARGO_PKG_VERSION"));

/// The client every handler is asked through. Timeouts are per action, so they
/// are set on each request.
pub(crate) fn http_client() -> Result<reqwest::Client, ConfigError> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| ConfigError::HttpClient(describe(e)))
}

/// Why a handler gave no answer.
///
/// The messages go to the client, and so say nothing of what the handler
/// answered or where it is. [`Failure::detail`] has that, for the log.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Failure {
    #[error("its handler did not answer in time")]
    TimedOut(Duration),
    #[error("its handler could not be called")]
    Unreachable(String),
    #[error("its handler's answer cannot be used")]
    Unusable(String),
    /// The handler broke: it answered with neither a 2xx nor a 4xx. Told apart
    /// from an answer that is wrong only when calls are counted.
    #[error("its handler's answer cannot be used")]
    Broken(String),
    /// A template, of the request or of the response, and why.
    #[error("its {0} transform failed")]
    Transform(Direction, String),
    /// The handler's own refusal, which was written for the client.
    #[error("{message}")]
    Refused {
        message: String,
        extensions: Map<String, Value>,
    },
}

/// Which way a transform was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    Request,
    Response,
}

impl std::fmt::Display for Direction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Direction::Request => "request",
            Direction::Response => "response",
        })
    }
}

impl Failure {
    pub(crate) fn detail(&self) -> String {
        match self {
            Failure::TimedOut(timeout) => format!("no answer within {timeout:?}"),
            Failure::Unreachable(detail)
            | Failure::Unusable(detail)
            | Failure::Broken(detail)
            | Failure::Transform(_, detail) => detail.clone(),
            Failure::Refused { message, .. } => message.clone(),
        }
    }

    /// What it is counted as.
    pub(crate) fn outcome(&self) -> Outcome {
        match self {
            Failure::TimedOut(_) => Outcome::TimedOut,
            Failure::Refused { .. } => Outcome::Refused,
            Failure::Unusable(_) | Failure::Transform(Direction::Response, _) => Outcome::BadAnswer,
            Failure::Unreachable(_)
            | Failure::Broken(_)
            | Failure::Transform(Direction::Request, _) => Outcome::Failed,
        }
    }
}

/// Where one action's handler is.
pub(crate) struct Endpoint {
    pub(crate) client: reqwest::Client,
    pub(crate) url: Url,
    /// The same as it was written, for the templates that name it.
    pub(crate) base_url: String,
    pub(crate) request: Option<Request>,
    pub(crate) response: Option<Response>,
    /// The configured headers, which every request has.
    pub(crate) headers: HeaderMap,
    pub(crate) timeout: Duration,
    pub(crate) max_bytes: usize,
}

/// How many `Set-Cookie` headers of a handler are passed on.
const MAX_COOKIES: usize = 32;

impl Endpoint {
    /// Whether a header of the client's that would be sent on is, once the
    /// request was transformed.
    pub(crate) fn keeps(&self, name: &HeaderName) -> bool {
        self.request.as_ref().is_none_or(|all| all.keeps(name))
    }

    /// Send `payload` and return what the handler answers, both as the
    /// action's transforms have them. `headers` are the configured ones and
    /// the client's.
    ///
    /// With the answer come the cookies a handler that succeeded set, for a
    /// client that is there to be given them: a handler that signs somebody in
    /// does it with one.
    pub(crate) async fn call(
        &self,
        payload: &Value,
        mut headers: HeaderMap,
    ) -> Result<(Value, Vec<HeaderValue>), Failure> {
        headers
            .entry(CONTENT_TYPE)
            .or_insert(HeaderValue::from_static("application/json"));
        headers
            .entry(USER_AGENT)
            .or_insert(HeaderValue::from_static(AGENT));
        let call = Call {
            base_url: &self.base_url,
            url: &self.url,
            payload,
            session: payload.get("session_variables").unwrap_or(&Value::Null),
        };
        let mut outgoing = match &self.request {
            Some(transform) => transform
                .apply(&call, headers)
                .map_err(|e| Failure::Transform(Direction::Request, e.to_string()))?,
            None => Outgoing::untransformed(&call, headers),
        };
        // The timeout covers the body too: it runs until the last byte.
        let request = outgoing.take_request(&self.client).timeout(self.timeout);
        let mut response = request.send().await.map_err(|e| self.failure(e))?;

        let status = response.status();
        let too_large = || {
            Failure::Unusable(format!(
                "HTTP status {} and more than {} bytes",
                status.as_u16(),
                self.max_bytes
            ))
        };
        if response
            .content_length()
            .is_some_and(|length| length > self.max_bytes as u64)
        {
            return Err(too_large());
        }
        // Counted as it arrives: the header is only what the handler says.
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| self.failure(e))? {
            if bytes.len() + chunk.len() > self.max_bytes {
                return Err(too_large());
            }
            bytes.extend_from_slice(&chunk);
        }
        // No more of them than a response would reasonably have: they go
        // into one this server answers with.
        let cookies = response
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .take(MAX_COOKIES)
            .cloned()
            .collect();
        let transformed = |answer: Option<Value>| match &self.response {
            Some(transform) => {
                let sent = self.request.is_some().then_some(&outgoing);
                let answer = answer.unwrap_or_default();
                transform
                    .apply(&call, sent, status, answer, self.max_bytes)
                    .map(Some)
                    .map_err(|e| Failure::Transform(Direction::Response, e.to_string()))
            }
            None => Ok(answer),
        };
        read(status, &bytes, transformed).map(|value| (value, cookies))
    }

    fn failure(&self, e: reqwest::Error) -> Failure {
        if e.is_timeout() {
            Failure::TimedOut(self.timeout)
        } else {
            Failure::Unreachable(describe(e))
        }
    }
}

/// Read an answer as Hasura does (`callWebhook`): a 2xx is the output, a 4xx
/// that says why is an error for the client, and there is nothing else.
///
/// `transformed` is given the answer, if it is JSON, before anything is made of
/// the status.
fn read(
    status: StatusCode,
    bytes: &[u8],
    transformed: impl FnOnce(Option<Value>) -> Result<Option<Value>, Failure>,
) -> Result<Value, Failure> {
    let detail = |what: &str| {
        let start = bytes.get(..MAX_LOGGED).unwrap_or(bytes);
        format!(
            "HTTP status {} and {what}: {:?}",
            status.as_u16(),
            String::from_utf8_lossy(start)
        )
    };
    let unusable = |what: &str| Failure::Unusable(detail(what));
    let answer = transformed(serde_json::from_slice(bytes).ok())?;
    if status.is_success() {
        return answer.ok_or_else(|| unusable("a body that is not JSON"));
    }
    if !status.is_client_error() {
        return Err(Failure::Broken(detail("neither a 2xx nor a 4xx")));
    }
    let Some(Value::Object(mut body)) = answer else {
        return Err(unusable("a body that is not a JSON object"));
    };
    let Some(Value::String(message)) = body.remove("message") else {
        return Err(unusable("no \"message\" in the body"));
    };
    let extensions = match (body.remove("extensions"), body.remove("code")) {
        // Hasura passes over a `code` beside `extensions`, whether or not
        // there is one within.
        (Some(Value::Object(extensions)), _) => extensions,
        // The older form.
        (_, Some(code @ Value::String(_))) => Map::from_iter([("code".to_string(), code)]),
        _ => Map::new(),
    };
    Err(Failure::Refused {
        message,
        extensions,
    })
}

/// What went wrong, with the causes reqwest keeps behind its own summary, and
/// without the URL, which may hold a credential.
fn describe(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut message = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    fn answered(status: u16, body: &str) -> Result<Value, Failure> {
        read(StatusCode::from_u16(status).unwrap(), body.as_bytes(), Ok)
    }

    #[test]
    fn a_success_is_its_json() {
        assert_eq!(answered(200, "{\"a\": 1}").unwrap(), json!({"a": 1}));
        assert_eq!(answered(201, "null").unwrap(), json!(null));
        assert!(matches!(answered(204, ""), Err(Failure::Unusable(_))));
    }

    #[test]
    fn a_4xx_with_a_message_is_the_handlers_refusal() {
        for (body, expected) in [
            (json!({"message": "no"}), json!({})),
            (json!({"message": "no", "code": "c"}), json!({"code": "c"})),
            (
                json!({"message": "no", "code": "old", "extensions": {"code": "c", "n": 1}}),
                json!({"code": "c", "n": 1}),
            ),
            (
                json!({"message": "no", "code": "old", "extensions": {"n": 1}}),
                json!({"n": 1}),
            ),
        ] {
            match answered(422, &body.to_string()) {
                Err(Failure::Refused {
                    message,
                    extensions,
                }) => {
                    assert_eq!(message, "no");
                    assert_eq!(Value::Object(extensions), expected);
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn anything_else_is_logged_and_not_told() {
        for (status, body) in [
            (500, r#"{"message": "secret"}"#),
            (302, r#"{"message": "secret"}"#),
            (200, "secret"),
            (400, "secret"),
            (400, r#""secret""#),
            (400, r#"{"message": 1, "x": "secret"}"#),
        ] {
            let failure = answered(status, body).unwrap_err();
            assert!(!failure.to_string().contains("secret"), "{failure}");
            assert!(!failure.to_string().contains(&status.to_string()));
            assert!(failure.detail().contains("secret"), "{}", failure.detail());
        }
        let long = "é".repeat(MAX_LOGGED * 2);
        assert!(answered(500, &long).unwrap_err().detail().len() < MAX_LOGGED * 2);
    }
}
