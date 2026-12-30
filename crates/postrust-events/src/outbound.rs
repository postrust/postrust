//! Requests this server makes to somebody else's.
//!
//! What is refused: a URL that is not `http` or `https`, when the trigger is
//! configured, and a redirect, which is answered as a failure rather than
//! followed. Following one would let whoever runs the webhook point this
//! server, headers included, at an address nobody configured.
//!
//! And an address that is not public, where `PGRST_OUTBOUND_DENY_PRIVATE` is
//! set; [`postrust_server::outbound`] has how. It is off unless asked for: a
//! trigger's webhook comes from the operator's configuration, and an internal
//! one is a normal thing to configure. A one-off scheduled event's webhook
//! comes from a request, though only an administrator's, and only on a server
//! that was told to take them, with
//! [`EventTriggers::scheduled_events`](crate::EventTriggers::scheduled_events).
//!
//! A configured webhook that is itself such an address stops the server from
//! starting. Everything else is found when something is delivered, and fails
//! the attempt: a name, which can resolve differently each time, and what a
//! transform or a one-off event says.

use crate::config::ConfigError;
use postrust_server::outbound::Client;
pub(crate) use postrust_server::outbound::Error;
use reqwest::Url;

/// What this server is called in a request, unless a trigger's headers say
/// otherwise. Not set on the client, which would put it back where a transform
/// removes it.
pub(crate) const AGENT: &str = concat!("postrust-events/", env!("CARGO_PKG_VERSION"));

/// The client every delivery goes through. Timeouts are per trigger, so they
/// are set on each request.
pub(crate) fn client() -> Result<Client, ConfigError> {
    Client::new(|| reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()))
        .map_err(|e| ConfigError::HttpClient(Error::from(e).describe()))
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
    Ok(url)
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
