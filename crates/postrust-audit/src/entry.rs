//! A row of the log, made from what the server observed.
//!
//! Everything in it that is text came from a client in some way, a token's
//! claims included. Each is cut to a length and rid of control characters
//! before it is kept: PostgreSQL stores no NUL, and one row it refuses would
//! hold up the batch it is in.

use axum::extract::{ConnectInfo, Request};
use chrono::{DateTime, TimeDelta, Utc};
use postrust_server::observe::{Operation, OperationKind, Outcome, Transport};
use serde::Serialize;
use std::net::{IpAddr, SocketAddr};
use uuid::Uuid;

const MAX_METHOD: usize = 32;
const MAX_PATH: usize = 1024;
/// Names of operations, roles, users and requests.
const MAX_NAME: usize = 256;
/// PostgreSQL's names have 63 bytes, and a root field a prefix and suffix.
const MAX_FIELD: usize = 128;
const MAX_FIELDS: usize = 100;

/// What is known of a request before it is answered.
#[derive(Clone)]
pub(crate) struct Origin {
    method: http::Method,
    uri: http::Uri,
    client: Option<IpAddr>,
}

impl Origin {
    pub(crate) fn of(request: &Request) -> Self {
        Origin {
            method: request.method().clone(),
            uri: request.uri().clone(),
            // The peer, where the host serves the router with
            // `into_make_service_with_connect_info`. Not `X-Forwarded-For`,
            // which is whatever the client says unless a proxy sets it, and
            // nothing here says whether one does.
            client: request
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(peer)| peer.ip().to_canonical()),
        }
    }
}

/// A row, under the names of its columns.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Entry {
    id: Uuid,
    at: DateTime<Utc>,
    transport: &'static str,
    kind: &'static str,
    method: String,
    path: String,
    operation_name: Option<String>,
    root_fields: Option<Vec<String>>,
    database_role: Option<String>,
    hasura_role: Option<String>,
    user_id: Option<String>,
    subject: Option<String>,
    admin_secret: bool,
    outcome: &'static str,
    status: Option<u16>,
    duration_ms: f64,
    client_addr: Option<IpAddr>,
    request_id: Option<String>,
    trace_id: Option<String>,
}

/// Whether an operation is logged. A kind this was not written to know is,
/// since it may be a write.
pub(crate) fn is_logged(kind: OperationKind, reads: bool) -> bool {
    match kind {
        OperationKind::Read | OperationKind::Subscription | OperationKind::Unknown => reads,
        _ => true,
    }
}

impl Entry {
    pub(crate) fn new(origin: &Origin, operation: &Operation) -> Self {
        let name = |text: &Option<String>| text.as_deref().map(|text| bounded(text, MAX_NAME));
        let who = operation.identity.as_ref();
        let took = TimeDelta::from_std(operation.duration).unwrap_or_default();
        Entry {
            id: Uuid::new_v4(),
            at: Utc::now() - took,
            transport: match operation.transport {
                Transport::Rest => "rest",
                Transport::GraphQl => "graphql",
                Transport::GraphQlWebSocket => "graphql-ws",
                _ => "other",
            },
            kind: match operation.kind {
                OperationKind::Write => "write",
                OperationKind::Read => "read",
                OperationKind::Subscription => "subscription",
                _ => "unknown",
            },
            method: bounded(origin.method.as_str(), MAX_METHOD),
            // Not the query string. Its filters hold values of rows, and
            // clients have been known to put a token there.
            path: bounded(origin.uri.path(), MAX_PATH),
            operation_name: name(&operation.name),
            root_fields: (operation.transport != Transport::Rest)
                .then(|| root_fields(&operation.fields)),
            database_role: who.map(|who| bounded(&who.role, MAX_NAME)),
            hasura_role: who.and_then(|who| name(&who.hasura_role)),
            user_id: who.and_then(|who| name(&who.user_id)),
            subject: who.and_then(|who| name(&who.subject)),
            admin_secret: who.is_some_and(|who| who.admin_secret),
            outcome: match operation.outcome {
                Outcome::Succeeded => "succeeded",
                Outcome::Failed => "failed",
                _ => "unanswered",
            },
            status: operation.status,
            duration_ms: operation.duration.as_secs_f64() * 1000.0,
            client_addr: origin.client,
            request_id: name(&operation.request_id),
            trace_id: operation.trace_id.map(|id| id.to_string()),
        }
    }
}

/// The first of them, and how many more there were: a list that was cut must
/// not look like a whole one.
fn root_fields(fields: &[String]) -> Vec<String> {
    let mut kept: Vec<String> = fields
        .iter()
        .take(MAX_FIELDS)
        .map(|field| bounded(field, MAX_FIELD))
        .collect();
    if fields.len() > MAX_FIELDS {
        kept.push(format!("... {} more", fields.len() - MAX_FIELDS));
    }
    kept
}

/// `text` in at most `max` characters, with none that is a control character.
///
/// Cut in the middle, so that padding cannot push what matters out: of
/// `/api///...///users`, both ends are kept.
fn bounded(text: &str, max: usize) -> String {
    let clean = |c: char| match c.is_control() {
        true => char::REPLACEMENT_CHARACTER,
        false => c,
    };
    // At most one byte per character is the case for nearly all there is.
    if text.len() <= max || text.chars().nth(max).is_none() {
        return text.chars().map(clean).collect();
    }
    const CUT: &str = "...";
    let kept = max.saturating_sub(CUT.len());
    let tail = kept / 2;
    let mut end: Vec<char> = text.chars().rev().take(tail).collect();
    end.reverse();
    let start = text.chars().take(kept - tail);
    start.chain(CUT.chars()).chain(end).map(clean).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn short_text_is_kept_as_it_is() {
        assert_eq!(bounded("/api/items", 10), "/api/items");
        assert_eq!(bounded("éééé", 4), "éééé");
        assert_eq!(bounded("", 4), "");
    }

    #[test]
    fn long_text_is_cut_in_the_middle() {
        assert_eq!(bounded("abcdefghijklmnop", 9), "abc...nop");
        let padded = format!("/api{}users", "/".repeat(100_000));
        let cut = bounded(&padded, MAX_PATH);
        assert_eq!(cut.chars().count(), MAX_PATH);
        assert!(cut.starts_with("/api/") && cut.ends_with("/users"));
        // On characters and not on bytes.
        assert_eq!(bounded(&"é".repeat(20), 9), "ééé...ééé");
    }

    #[test]
    fn control_characters_are_replaced() {
        assert_eq!(bounded("a\0b\nc", 10), "a\u{fffd}b\u{fffd}c");
    }

    #[test]
    fn a_list_of_fields_that_is_cut_says_so() {
        let fields: Vec<String> = (0..MAX_FIELDS + 7).map(|n| format!("f{n}")).collect();
        let kept = root_fields(&fields);
        assert_eq!(kept.len(), MAX_FIELDS + 1);
        assert_eq!(kept.last().map(String::as_str), Some("... 7 more"));
        assert_eq!(root_fields(&fields[..2]), ["f0", "f1"]);
    }

    #[test]
    fn only_writes_are_logged_unless_reads_are_too() {
        for reads in [false, true] {
            assert!(is_logged(OperationKind::Write, reads));
            assert_eq!(is_logged(OperationKind::Read, reads), reads);
            assert_eq!(is_logged(OperationKind::Subscription, reads), reads);
            assert_eq!(is_logged(OperationKind::Unknown, reads), reads);
        }
    }
}
