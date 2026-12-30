//! The call a permission's `validate_input` asks for.
//!
//! `postrust-graphql` decides when a write is put to a webhook and what the
//! webhook is told; this makes the request. It lives here because the server
//! already has an HTTP client, for `PGRST_JWT_JWKS_URL`, and the GraphQL crate
//! has none.
//!
//! The answer is read the way Hasura reads it (`validateMutation`, checked
//! against v2.48.1): a success status accepts, `400` with `{"message": "..."}`
//! refuses with that message, and anything else is a check that could not be
//! made, which refuses the write without saying why to the client.
//!
//! What is deliberately narrower than Hasura:
//!
//! - **A redirect is a failure, not followed.** Following one would send the
//!   payload, and the headers with it, to an address nobody configured.
//! - **`x-hasura-admin-secret` is never forwarded**, even where the check asks
//!   for the client's headers. The other headers of the request are.
//! - **The answer is read up to a bound.** A refusal's message is a sentence.
//!
//! Not here: a policy on which addresses may be called. The URL comes from the
//! operator's metadata, and an internal address is a normal thing to name.

use std::time::Duration;

use crate::outbound;
use async_graphql::futures_util::future::BoxFuture;
use postrust_graphql::names::{NameOverrides, ValidateInput, ValidateInputHeader};
use postrust_graphql::validate::{InputValidator, Rejection, ValidationRequest};

/// Hasura's default, in seconds.
const DEFAULT_TIMEOUT: u64 = 10;
/// The longest a check may be given, whatever the document says. A write
/// waits on it, and a later root field waits with a transaction open.
const MAX_TIMEOUT: u64 = 120;
/// The most of an answer that is read.
const MAX_ANSWER: usize = 64 * 1024;

/// Headers of the client's request that are about the request rather than the
/// client, and so are not passed on. Hasura's list
/// (`commonClientHeadersIgnored`), the hop-by-hop headers, and the admin
/// secret.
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
    // Each would describe the client's request, and this is a new one.
    "content-encoding",
    "expect",
    "x-hasura-admin-secret",
    // What the secret was called before, and is still accepted as.
    "x-hasura-access-key",
];

/// Whether a header of the client's request, by its lowercase name, goes on
/// to a check that asked for the client's headers.
fn is_forwarded(name: &str) -> bool {
    !NOT_FORWARDED.contains(&name) && !name.starts_with("sec-websocket-")
}

/// Makes input checks over HTTP.
#[derive(Debug, Clone)]
pub(crate) struct HttpValidator {
    client: outbound::Client,
}

impl HttpValidator {
    /// `deny_private` is `outbound_deny_private` of the configuration.
    pub(crate) fn new(deny_private: bool) -> Result<Self, String> {
        let client = outbound::Client::new(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .user_agent(concat!("postrust/", env!("CARGO_PKG_VERSION")))
        })
        .map_err(|e| format!("the HTTP client for input checks could not be built: {e}"))?;
        client.deny_private(deny_private);
        Ok(Self { client })
    }

    async fn ask(
        &self,
        check: &ValidateInput,
        request: &ValidationRequest<'_>,
    ) -> Result<(), Rejection> {
        let failed = Rejection::Failed;
        let definition = &check.definition;
        // Read again at each call rather than kept from the load: the load
        // proved they could be read, and a value kept would be a secret held
        // in a document that is also logged and compared.
        let url = resolve_url(&definition.url).map_err(failed)?;
        let seconds = definition
            .timeout
            .unwrap_or(DEFAULT_TIMEOUT)
            .clamp(1, MAX_TIMEOUT);

        let mut call = self
            .client
            .requests()
            .post(url)
            .timeout(Duration::from_secs(seconds))
            .json(&request.payload());
        if definition.forward_client_headers {
            for (name, value) in request.client_headers {
                let name = name.to_ascii_lowercase();
                if is_forwarded(&name) {
                    call = call.header(name, value);
                }
            }
        }
        // After the client's, and replacing rather than appending: a header
        // the check configures must arrive with the configured value alone,
        // whatever a client sent under the same name.
        let mut request = call.build().map_err(|e| failed(plain(&e)))?;
        for header in &definition.headers {
            let (name, value) = resolve_header(header).map_err(failed)?;
            request.headers_mut().insert(name, value);
        }

        let mut answer = self.client.execute(request).await.map_err(|e| {
            let why = match e {
                e if e.is_refused() => e.describe(),
                outbound::Error::Request(e) => plain(&e),
                e => e.to_string(),
            };
            failed(format!("http exception when validating input data: {why}"))
        })?;
        let status = answer.status();
        if status.is_success() {
            return Ok(());
        }
        if status != reqwest::StatusCode::BAD_REQUEST {
            return Err(failed(format!(
                "expecting 200 or 400 status code, but found {}",
                status.as_u16()
            )));
        }

        let mut body: Vec<u8> = Vec::new();
        while let Some(chunk) = answer.chunk().await.map_err(|e| failed(plain(&e)))? {
            if body.len() + chunk.len() > MAX_ANSWER {
                return Err(failed(format!(
                    "the webhook's refusal is longer than {MAX_ANSWER} bytes"
                )));
            }
            body.extend_from_slice(&chunk);
        }
        match serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|said| said.get("message")?.as_str().map(str::to_string))
        {
            Some(message) => Err(Rejection::Refused(message)),
            None => Err(failed(
                "received invalid response from input validation webhook".to_string(),
            )),
        }
    }
}

impl InputValidator for HttpValidator {
    fn validate<'a>(
        &'a self,
        check: &'a ValidateInput,
        request: ValidationRequest<'a>,
    ) -> BoxFuture<'a, Result<(), Rejection>> {
        Box::pin(async move { self.ask(check, &request).await })
    }
}

/// An error without the URL in it. reqwest's own text carries the address,
/// query string and all, and this ends up in a log.
fn plain(error: &reqwest::Error) -> String {
    let kind = if error.is_timeout() {
        "timed out"
    } else if error.is_connect() {
        "could not connect"
    } else if error.is_redirect() {
        "redirected"
    } else {
        "failed"
    };
    kind.to_string()
}

/// The address with every `{{NAME}}` filled in from the environment.
fn resolve_url(written: &str) -> Result<reqwest::Url, String> {
    let mut filled = String::with_capacity(written.len());
    let mut rest = written;
    while let Some(start) = rest.find("{{") {
        let Some(length) = rest[start..].find("}}") else {
            return Err("the URL has a \"{{\" that is never closed".to_string());
        };
        let name = rest[start + 2..start + length].trim();
        let value = std::env::var(name).map_err(|_| {
            format!("the URL names the environment variable {name:?}, which is not set")
        })?;
        filled.push_str(&rest[..start]);
        filled.push_str(&value);
        rest = &rest[start + length + 2..];
    }
    filled.push_str(rest);

    // The parser's own error can repeat what it was given, which by now may
    // hold a secret from the environment.
    let url = reqwest::Url::parse(&filled).map_err(|_| "the URL cannot be read".to_string())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!(
            "the URL's scheme is {:?}, not http or https",
            url.scheme()
        ));
    }
    Ok(url)
}

fn resolve_header(
    header: &ValidateInputHeader,
) -> Result<(reqwest::header::HeaderName, reqwest::header::HeaderValue), String> {
    let name = reqwest::header::HeaderName::from_bytes(header.name.as_bytes())
        .map_err(|_| format!("{:?} is not a header name", header.name))?;
    let value = match (&header.value, &header.value_from_env) {
        (Some(value), None) => value.clone(),
        (None, Some(variable)) => std::env::var(variable).map_err(|_| {
            format!(
                "the header {:?} is read from the environment variable {variable:?}, which is not set",
                header.name
            )
        })?,
        _ => {
            return Err(format!(
                "the header {:?} needs exactly one of \"value\" and \"value_from_env\"",
                header.name
            ))
        }
    };
    let mut value = reqwest::header::HeaderValue::from_str(&value)
        .map_err(|_| format!("the value of the header {:?} cannot be sent", header.name))?;
    value.set_sensitive(true);
    Ok((name, value))
}

/// Refuse a document one of whose input checks could never be made: an
/// address that cannot be read, or a header with nothing to read it from.
///
/// Found when the document is loaded rather than at the first write, which
/// would otherwise be the first anyone heard of a misspelt variable. So is an
/// address `validator` would refuse to call; a name is only looked up then.
pub(crate) fn check_document(
    names: &NameOverrides,
    validator: &HttpValidator,
) -> Result<(), String> {
    for (table, role, verb, check) in names.input_checks() {
        let at = |why: String| {
            format!("{table}: the {verb} permission of {role:?}: validate_input: {why}")
        };
        let url = resolve_url(&check.definition.url).map_err(at)?;
        validator
            .client
            .check(&url)
            .map_err(|e| at(e.to_string()))?;
        for header in &check.definition.headers {
            resolve_header(header).map_err(at)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_admin_secret_is_not_forwarded_under_either_name() {
        for name in [
            "x-hasura-admin-secret",
            "x-hasura-access-key",
            "sec-websocket-key",
            "content-length",
        ] {
            assert!(!is_forwarded(name), "{name}");
        }
        for name in [
            "authorization",
            "cookie",
            "x-hasura-user-id",
            "x-request-source",
        ] {
            assert!(is_forwarded(name), "{name}");
        }
    }

    #[test]
    fn a_url_is_filled_in_from_the_environment() {
        std::env::set_var("POSTRUST_TEST_VALIDATE_HOST", "http://checks.internal:8080");
        let url = resolve_url("{{POSTRUST_TEST_VALIDATE_HOST}}/article").unwrap();
        assert_eq!(url.as_str(), "http://checks.internal:8080/article");
    }

    #[test]
    fn a_url_that_cannot_be_called_is_refused() {
        for written in [
            "{{POSTRUST_TEST_VALIDATE_UNSET}}/x",
            "{{UNCLOSED",
            "ftp://example.com/x",
            "not a url",
        ] {
            assert!(resolve_url(written).is_err(), "{written}");
        }
    }

    #[test]
    fn a_header_needs_exactly_one_source() {
        let header = |value: Option<&str>, from: Option<&str>| {
            serde_json::from_value::<ValidateInputHeader>(serde_json::json!({
                "name": "x-key", "value": value, "value_from_env": from
            }))
            .unwrap()
        };
        assert!(resolve_header(&header(Some("a"), None)).is_ok());
        assert!(resolve_header(&header(None, None)).is_err());
        assert!(resolve_header(&header(Some("a"), Some("B"))).is_err());
        assert!(resolve_header(&header(None, Some("POSTRUST_TEST_VALIDATE_UNSET"))).is_err());
    }

    /// An address, when the document is loaded. A name is looked up when the
    /// check is made: `tests/input_checks.rs` has that.
    #[test]
    fn a_check_at_a_private_address_is_refused_where_that_is_asked_for() {
        let names = |host: &str| {
            let url = format!("http://{host}/article");
            let document = serde_json::json!({"tables": {"public.article": {"permissions": {
                "user": {"insert": {"columns": "*", "validate_input":
                    {"type": "http", "definition": {"url": url}}}}
            }}}});
            NameOverrides::parse(&document.to_string()).unwrap()
        };
        let any = HttpValidator::new(false).unwrap();
        let public = HttpValidator::new(true).unwrap();

        assert_eq!(check_document(&names("2130706433"), &any), Ok(()));
        let refused = check_document(&names("2130706433"), &public).unwrap_err();
        assert!(refused.contains("not a public one"), "{refused}");
        assert_eq!(check_document(&names("localhost"), &public), Ok(()));
    }
}
