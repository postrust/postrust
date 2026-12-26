//! Requests this server makes to somebody else's.
//!
//! What is refused today: a URL that is not `http` or `https`, when the
//! trigger is configured, and a redirect, which is answered as a failure
//! rather than followed. Following one would let whoever runs the webhook
//! point this server, headers included, at an address nobody configured.
//!
//! # Hook point: SSRF address policy
//!
//! Not implemented: nothing here stops a webhook that names, or resolves to,
//! a loopback, private or link-local address (a cloud metadata service, say).
//! A trigger's webhook comes from the operator's configuration, and an internal
//! one is a normal thing to configure, so a policy needs a setting before it
//! can have a default. A one-off scheduled event's webhook comes from a
//! request, though only an administrator's, and only on a server that was told
//! to take them: with
//! [`EventTriggers::scheduled_events`](crate::EventTriggers::scheduled_events)
//! an administrator can have this server post to any address it can reach, and
//! read the start of the answer. When one is added it takes both of these:
//!
//! - [`client`], through `reqwest::ClientBuilder::dns_resolver`: a resolver
//!   that drops the addresses not allowed. It has to be there and not a lookup
//!   made beforehand, because a name can resolve differently the second time.
//! - [`parse_webhook`], for a host that is already an address: no resolver is
//!   asked about one.

use crate::config::ConfigError;
use reqwest::Url;

/// What this server is called in a request, unless a trigger's headers say
/// otherwise. Not set on the client, which would put it back where a transform
/// removes it.
pub(crate) const AGENT: &str = concat!("postrust-events/", env!("CARGO_PKG_VERSION"));

/// The client every delivery goes through. Timeouts are per trigger, so they
/// are set on each request.
pub(crate) fn client() -> Result<reqwest::Client, ConfigError> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        // SSRF HOOK POINT: `.dns_resolver(...)`. See the module documentation.
        .build()
        .map_err(|e| ConfigError::HttpClient(describe(e)))
}

/// The URL of `trigger`'s webhook, with its templates filled in. The errors
/// repeat no part of it, the scheme included: with a template or a variable for
/// the whole of it, what comes before the first `:` may be anything.
pub(crate) fn parse_webhook(trigger: &str, webhook: &str) -> Result<Url, ConfigError> {
    let refused = |reason: String| ConfigError::InvalidWebhook {
        trigger: trigger.to_string(),
        reason,
    };
    // Out of a variable, since those written down are filled in by now. The URL
    // parser would take some of these as a host name.
    if webhook.contains("{{") {
        return Err(refused(
            "an environment variable it is read from holds a {{...}} template, which is not \
             filled in"
                .to_string(),
        ));
    }
    let url = Url::parse(webhook).map_err(|e| refused(e.to_string()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(refused("the scheme is not http or https".to_string()));
    }
    // SSRF HOOK POINT: `url.host()` as an address. See the module documentation.
    Ok(url)
}

/// What went wrong, with the causes reqwest keeps behind its own summary, and
/// without the URL, which may hold a credential.
pub(crate) fn describe(e: reqwest::Error) -> String {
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

    #[test]
    fn http_and_https_are_accepted() {
        for url in ["http://127.0.0.1:8080/hook", "https://example.com/a?b=c"] {
            assert_eq!(parse_webhook("a", url).unwrap().as_str(), url);
        }
    }

    #[test]
    fn other_urls_are_refused_without_repeating_them() {
        for url in [
            "",
            "/secret",
            "secret.example.com/hook",
            "file:///secret",
            "ftp://secret/",
            "secret:hook",
            "{{SECRET}}/hook",
            "http://{{SECRET}}/hook",
        ] {
            let refused = parse_webhook("a", url).unwrap_err().to_string();
            assert!(!refused.to_lowercase().contains("secret"), "{refused}");
        }
    }
}
