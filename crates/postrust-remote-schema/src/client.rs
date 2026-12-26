//! Requests to a remote.
//!
//! Where a request goes is the operator's configuration and nothing else: no
//! part of a client's query reaches the URL or a header. What its session and
//! its own headers may add is in [`crate::headers`]. A redirect is an
//! error rather than followed, since following one would let whoever runs the
//! remote send this server, credentials included, to an address nobody
//! configured.
//!
//! As with `postrust-events`, nothing refuses a URL that names or resolves to
//! a private address: an internal service is the normal thing to configure
//! here, and only the operator can configure one.

use crate::config::{ConfigError, RemoteSchema};
use reqwest::header::HeaderMap;
use reqwest::{StatusCode, Url};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::time::Duration;

/// How many of a remote's errors are passed on for one field.
const MAX_ERRORS: usize = 20;

/// The client every remote is asked through. Timeouts are per remote, so they
/// are set on each request.
pub(crate) fn http_client() -> Result<reqwest::Client, ConfigError> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!(
            "postrust-remote-schema/",
            env!("CARGO_PKG_VERSION")
        ))
        .build()
        .map_err(|e| ConfigError::HttpClient(describe(e)))
}

/// Why a remote gave no usable data.
///
/// The messages go to the client, so they say what happened and not where:
/// neither the URL nor what the connection failed on, which can name a host.
/// [`Failure::detail`] has that, for the log.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Failure {
    #[error("did not answer within {0:?}")]
    TimedOut(Duration),
    #[error("could not be reached")]
    Unreachable(String),
    #[error("answered with more than {0} bytes")]
    TooLarge(usize),
    #[error("answered with a redirect, which is not followed")]
    Redirected,
    #[error("answered with HTTP status {0} and no GraphQL response")]
    Status(u16),
    #[error("answered with something that is not a GraphQL response: {0}")]
    Malformed(&'static str),
    /// The remote's own errors, by message. Never empty.
    #[error("answered with an error: {}", .0.join("; "))]
    Errors(Vec<String>),
}

impl Failure {
    /// What the message leaves out.
    pub(crate) fn detail(&self) -> &str {
        match self {
            Failure::Unreachable(detail) => detail,
            _ => "",
        }
    }
}

/// Where one remote is, and what it is sent.
pub(crate) struct Endpoint {
    client: reqwest::Client,
    url: Url,
    headers: HeaderMap,
    timeout: Duration,
    max_bytes: usize,
}

impl Endpoint {
    pub(crate) fn new(client: reqwest::Client, remote: &RemoteSchema) -> Result<Self, ConfigError> {
        let (url, headers) = remote.resolve()?;
        Ok(Endpoint {
            client,
            url,
            headers,
            timeout: remote.timeout,
            max_bytes: remote.max_response_bytes,
        })
    }

    /// The configured headers, which every request has.
    pub(crate) fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// Send one operation and return its `data`. `headers` are all there are
    /// to send, the configured ones included.
    ///
    /// Errors win over data where a remote sends both, as they do in Hasura
    /// unless it is told otherwise.
    pub(crate) async fn execute(
        &self,
        query: &str,
        variables: Map<String, Value>,
        headers: HeaderMap,
    ) -> Result<Map<String, Value>, Failure> {
        let (status, bytes) = self.post(query, variables, headers).await?;
        // Read whatever the status, because a GraphQL server may answer a
        // query it refuses with a 400 and say why in the body.
        match data_of(&bytes) {
            Err(Failure::Malformed(_)) if !status.is_success() => {
                Err(Failure::Status(status.as_u16()))
            }
            Ok(_) if !status.is_success() => Err(Failure::Status(status.as_u16())),
            result => result,
        }
    }

    /// As [`Self::execute`], for a query whose root fields have nothing to do
    /// with each other: an error that says which it is about is kept for that
    /// one. One that does not say may be about any of them, and fails all.
    pub(crate) async fn execute_each(
        &self,
        query: &str,
        variables: Map<String, Value>,
        headers: HeaderMap,
    ) -> Result<Each, Failure> {
        let (status, bytes) = self.post(query, variables, headers).await?;
        match each_of(&bytes) {
            Err(Failure::Malformed(_)) if !status.is_success() => {
                Err(Failure::Status(status.as_u16()))
            }
            Ok(each) if !status.is_success() && each.errors.is_empty() => {
                Err(Failure::Status(status.as_u16()))
            }
            result => result,
        }
    }

    /// Send one operation and return the status and body of the answer.
    async fn post(
        &self,
        query: &str,
        variables: Map<String, Value>,
        headers: HeaderMap,
    ) -> Result<(StatusCode, Vec<u8>), Failure> {
        let mut body = json!({ "query": query });
        if !variables.is_empty() {
            body["variables"] = Value::Object(variables);
        }
        // The timeout covers the body too: it runs until the last byte.
        let mut response = self
            .client
            .post(self.url.clone())
            .header(
                "accept",
                "application/graphql-response+json, application/json",
            )
            // After the default above, which a configured header replaces.
            .headers(headers)
            .timeout(self.timeout)
            .json(&body)
            .send()
            .await
            .map_err(|e| self.failure(e))?;

        let status = response.status();
        if status.is_redirection() {
            return Err(Failure::Redirected);
        }
        let too_large = || Failure::TooLarge(self.max_bytes);
        if response
            .content_length()
            .is_some_and(|length| length > self.max_bytes as u64)
        {
            return Err(too_large());
        }
        // Counted as it arrives: the header is only what the remote says.
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| self.failure(e))? {
            if bytes.len() + chunk.len() > self.max_bytes {
                return Err(too_large());
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok((status, bytes))
    }

    fn failure(&self, e: reqwest::Error) -> Failure {
        if e.is_timeout() {
            Failure::TimedOut(self.timeout)
        } else {
            Failure::Unreachable(describe(e))
        }
    }
}

/// What a remote answered, root field by root field.
#[derive(Debug)]
pub(crate) struct Each {
    /// `None` where it is null altogether, and there are errors to say why.
    pub(crate) data: Option<Map<String, Value>>,
    /// By the root field's name in the answer. No list is empty.
    pub(crate) errors: HashMap<String, Vec<String>>,
}

impl Each {
    /// Every error, whichever it is about. In order, so that the same answer
    /// always reads the same.
    pub(crate) fn messages(&self) -> Vec<String> {
        let mut messages: Vec<String> = self.errors.values().flatten().cloned().collect();
        messages.sort_unstable();
        messages.truncate(MAX_ERRORS);
        messages
    }
}

/// The data in a GraphQL response, or the errors.
fn data_of(bytes: &[u8]) -> Result<Map<String, Value>, Failure> {
    let (data, errors) = parts_of(bytes)?;
    if !errors.is_empty() {
        let messages = errors.iter().take(MAX_ERRORS).map(message_of);
        return Err(Failure::Errors(messages.collect()));
    }
    data.ok_or(Failure::Malformed("it has neither data nor errors"))
}

fn each_of(bytes: &[u8]) -> Result<Each, Failure> {
    let (data, all) = parts_of(bytes)?;
    if data.is_none() && all.is_empty() {
        return Err(Failure::Malformed("it has neither data nor errors"));
    }
    let mut errors: HashMap<String, Vec<String>> = HashMap::new();
    for error in &all {
        let Some(field) = error.pointer("/path/0").and_then(Value::as_str) else {
            let messages = all.iter().take(MAX_ERRORS).map(message_of);
            return Err(Failure::Errors(messages.collect()));
        };
        let of_field = errors.entry(field.to_string()).or_default();
        if of_field.len() < MAX_ERRORS {
            of_field.push(message_of(error));
        }
    }
    Ok(Each { data, errors })
}

type Parts = (Option<Map<String, Value>>, Vec<Value>);

/// The data of a GraphQL response, if it is not null, and its errors.
fn parts_of(bytes: &[u8]) -> Result<Parts, Failure> {
    let Ok(Value::Object(mut response)) = serde_json::from_slice::<Value>(bytes) else {
        return Err(Failure::Malformed("not a JSON object"));
    };
    let errors = match response.remove("errors") {
        None | Some(Value::Null) => Vec::new(),
        // An empty list breaks the specification and means nothing.
        Some(Value::Array(errors)) => errors,
        Some(_) => return Err(Failure::Malformed("its errors are not a list")),
    };
    let data = match response.remove("data") {
        Some(Value::Object(data)) => Some(data),
        _ => None,
    };
    Ok((data, errors))
}

fn message_of(error: &Value) -> String {
    error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("an error with no message")
        .to_string()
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
