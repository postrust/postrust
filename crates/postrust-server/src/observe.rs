//! Being told what the server answered, and to whom.
//!
//! A [`Plugin::layer`](crate::Plugin::layer) sees a request as it arrived,
//! before its token is verified, and the response as bytes. It cannot say who
//! the caller turned out to be, nor what a GraphQL request asked for without
//! parsing its body. The server knows both. A layer that wants to know calls
//! [`observe`] on the request it passes on, and is told once for each
//! [`Operation`] of it:
//!
//! ```
//! use axum::{extract::Request, middleware::Next, response::Response};
//! use postrust_server::observe::{observe, OperationKind};
//!
//! async fn log_writes(mut request: Request, next: Next) -> Response {
//!     let path = request.uri().path().to_string();
//!     observe(request.extensions_mut(), move |operation| {
//!         if operation.kind == OperationKind::Write {
//!             let role = operation.identity.as_ref().map(|who| who.role.as_str());
//!             tracing::info!(path, role, outcome = ?operation.outcome, "a write");
//!         }
//!     });
//!     next.run(request).await
//! }
//! ```
//!
//! On the request, going in, rather than on the response coming out, because
//! one request is not always one operation with one answer: a GraphQL batch is
//! several, a WebSocket carries them long after its response, and a client
//! that hangs up gets no response at all, though its write may have been kept.
//!
//! # Deciding, and not only being told
//!
//! [`admit`] is asked before an operation runs, once its caller is verified,
//! and may refuse it: what a limit for each role, or for each user, is made
//! of. The layer alone could not, since it sees a token and not who it is.
//!
//! ```
//! use axum::{extract::Request, middleware::Next, response::Response};
//! use postrust_server::observe::{admit, Refusal};
//!
//! async fn no_guest_writes(mut request: Request, next: Next) -> Response {
//!     admit(request.extensions_mut(), |operation| {
//!         let guest = operation
//!             .identity
//!             .as_ref()
//!             .is_some_and(|who| who.hasura_role.as_deref() == Some("guest"));
//!         match guest && operation.kind.may_write() {
//!             true => Err(Refusal::new(403, "guests may not write")),
//!             false => Ok(()),
//!         }
//!     });
//!     next.run(request).await
//! }
//! ```
//!
//! It is asked of every operation a verified caller sends, each part of a
//! batch and each operation over a WebSocket by itself. Not of one whose
//! caller was refused: that one is refused already, and by the server's own
//! answer. A refused operation does not run, and observers are told of it as
//! one that failed.
//!
//! # What is observed
//!
//! The API: REST, and GraphQL over HTTP and over a WebSocket. Not the
//! server's other routes, nor those of a plugin or of
//! [`Builder::nest`](crate::Builder::nest), whose handlers know their own
//! caller. Not a request refused before the API's handler has it: a GraphQL
//! body that is not a GraphQL request, a WebSocket whose `connection_init` is
//! refused.
//!
//! # What it costs
//!
//! A request nobody observes pays for looking up an extension that is not
//! there. One that is observed pays for reading the GraphQL document once
//! more, and over REST for checking the token once more -- a lookup, where the
//! token cache is on, and one that the cache's hit count includes.

use http::Extensions;
use postrust_core::trace::TraceId;
use std::sync::Arc;
use std::time::{Duration, Instant};

type Observer = Arc<dyn Fn(&Operation) + Send + Sync>;
type Gate = Arc<dyn Fn(&Operation) -> Result<(), Refusal> + Send + Sync>;

/// Have `gate` asked about every operation of the request with these
/// extensions, before it runs, and refuse those it gives an `Err` for. See
/// the [module documentation](self).
///
/// Beside any gate already there: each is asked, in the order they were
/// added, until one refuses.
///
/// What it is shown is the operation as far as it is known before it runs:
/// its `outcome` is [`Outcome::Unanswered`], its `status` is `None`, and its
/// `duration` is the time so far. Its `identity` is there, since only a
/// verified caller's operation is asked about.
///
/// It is called on the request's own task, so it should decide from what it
/// holds and return; and it must not panic.
pub fn admit(
    extensions: &mut Extensions,
    gate: impl Fn(&Operation) -> Result<(), Refusal> + Send + Sync + 'static,
) {
    extensions
        .get_or_insert_default::<Observers>()
        .gates
        .push(Arc::new(gate));
}

/// Why a gate will not have an operation run, as the client is told.
///
/// Over REST it is the response: the status, and a body in PostgREST's shape.
/// Over GraphQL it is an error in the answer, with the code as Hasura has
/// its codes, and the status of the response is 200 as for any GraphQL error.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Refusal {
    /// The HTTP status over REST: 400 to 599, and 403 for anything else.
    pub status: u16,
    /// Shown to the client. Say nothing in it the client may not know.
    pub message: String,
    /// A short code for clients to tell refusals apart: `code` in a REST
    /// body, `extensions.code` in a GraphQL error.
    pub code: String,
    /// Seconds for a `Retry-After` header, over REST.
    pub retry_after: Option<u64>,
}

impl Refusal {
    /// With the code `refused`.
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Refusal {
            status: match status {
                400..=599 => status,
                _ => 403,
            },
            message: message.into(),
            code: "refused".to_string(),
            retry_after: None,
        }
    }

    /// With this code in place of `refused`.
    pub fn code(mut self, code: impl Into<String>) -> Self {
        self.code = code.into();
        self
    }

    /// Tell a REST client when to come back.
    pub fn retry_after(mut self, seconds: u64) -> Self {
        self.retry_after = Some(seconds);
        self
    }

    /// The whole answer to a GraphQL operation that is refused.
    #[cfg(feature = "graphql")]
    pub(crate) fn graphql(&self) -> serde_json::Value {
        serde_json::json!({"errors": [{
            "message": self.message,
            "extensions": {"path": "$", "code": self.code},
        }]})
    }

    /// The response to a REST request that is refused.
    pub(crate) fn rest(&self) -> axum::response::Response {
        let body = serde_json::json!({
            "code": self.code,
            "message": self.message,
            "details": null,
            "hint": null,
        });
        let status = http::StatusCode::from_u16(self.status).unwrap_or(http::StatusCode::FORBIDDEN);
        let mut response = axum::response::IntoResponse::into_response((status, axum::Json(body)));
        if let Some(seconds) = self.retry_after {
            response
                .headers_mut()
                .insert(http::header::RETRY_AFTER, http::HeaderValue::from(seconds));
        }
        response
    }
}

/// Have `observer` told of every operation the request with these extensions
/// turns out to be. See the [module documentation](self).
///
/// Beside any observer already there, not instead of it.
///
/// It is called where the operation is answered, on the request's own task and
/// before the answer is sent, so it should note what it was told and return.
/// It may be called while a dropped request is being cleaned up, and must not
/// panic.
pub fn observe(extensions: &mut Extensions, observer: impl Fn(&Operation) + Send + Sync + 'static) {
    extensions
        .get_or_insert_default::<Observers>()
        .observers
        .push(Arc::new(observer));
}

/// One operation the API was asked for, as told to an observer.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Operation {
    /// How it arrived.
    pub transport: Transport,
    /// Whether it writes.
    pub kind: OperationKind,
    /// Who asked, once verified. `None` where that was refused: a token that
    /// does not verify, a wrong admin secret, no credentials where some are
    /// needed. Such an operation did not run.
    pub identity: Option<Identity>,
    /// The name of a GraphQL operation: the one the request selected, or the
    /// only one there is. The client's own text, of any length.
    pub name: Option<String>,
    /// The root fields a GraphQL operation selects, through fragments too, by
    /// their names in the schema and not their aliases. Each once, in the
    /// order they first appear, and including one that `@skip` leaves out.
    pub fields: Vec<String>,
    /// How it ended.
    pub outcome: Outcome,
    /// The status of the response, which for GraphQL is usually 200 whatever
    /// happened. `None` over a WebSocket, and where there was no answer.
    pub status: Option<u16>,
    /// From when the API had the request until it had the answer: for a
    /// subscription, the first one.
    pub duration: Duration,
    /// The `x-request-id` of the request, sent or made up: for an operation
    /// over a WebSocket, of the request that opened it.
    pub request_id: Option<String>,
    /// The trace the request belongs to.
    pub trace_id: Option<TraceId>,
}

/// How an [`Operation`] arrived.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Transport {
    /// REST.
    Rest,
    /// GraphQL over HTTP. A batch is an operation for each of its parts.
    GraphQl,
    /// GraphQL over a WebSocket.
    GraphQlWebSocket,
}

/// Whether an [`Operation`] writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OperationKind {
    /// A GraphQL query, a REST `GET`, `HEAD` or `OPTIONS`, or a call of a
    /// function declared `STABLE` or `IMMUTABLE`.
    Read,
    /// A GraphQL mutation, or any other REST request. Said of what was asked:
    /// one that was refused, or that changed no row, is a write too.
    Write,
    /// A GraphQL subscription, told of once, at its first answer.
    Subscription,
    /// A GraphQL document that could not be read, and so did not run.
    Unknown,
}

impl OperationKind {
    /// Whether it may change something: a write, or a kind this cannot tell
    /// from one.
    pub fn may_write(self) -> bool {
        !matches!(self, OperationKind::Read | OperationKind::Subscription)
    }
}

/// How an [`Operation`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Outcome {
    /// Answered, with no error.
    Succeeded,
    /// Answered with an error: a REST status of 400 or above, or a GraphQL
    /// answer with `errors`. What it wrote to the database was rolled back.
    Failed,
    /// Never answered, mostly because the client went away first. A write is
    /// then usually rolled back, and may have been kept if it was being
    /// committed at that moment.
    Unanswered,
}

/// Who an [`Operation`] ran as, taken from what was verified.
///
/// Holds no credential: not the token, not the secret, and of the claims only
/// those that say who the caller is.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Identity {
    /// The database role.
    pub role: String,
    /// The Hasura role, which GraphQL permissions go by. `None` over REST,
    /// where it decides nothing.
    pub hasura_role: Option<String>,
    /// The verified token's `sub`.
    pub subject: Option<String>,
    /// `x-hasura-user-id`: from the verified token, from the auth hook, or
    /// from a header where the admin secret was given.
    pub user_id: Option<String>,
    /// Whether the admin secret was given, whatever role was then asked for.
    pub admin_secret: bool,
}

impl Identity {
    /// Of a verified token, or of the anonymous role with no claims.
    fn from_auth(auth: &postrust_auth::AuthResult) -> Self {
        let subject = auth.claims.get("sub").map(|sub| match sub {
            serde_json::Value::String(text) => text.clone(),
            other => other.to_string(),
        });
        Identity {
            role: auth.role.clone(),
            hasura_role: None,
            subject,
            user_id: postrust_auth::hasura::session_from_claims(&auth.claims).remove("user_id"),
            admin_secret: false,
        }
    }

    /// Of a GraphQL caller, whose session may be from elsewhere than a token.
    #[cfg(feature = "graphql")]
    pub(crate) fn from_graphql(
        auth: &postrust_auth::AuthResult,
        hasura_role: Option<&str>,
        session: &std::collections::HashMap<String, String>,
        admin_secret: bool,
    ) -> Self {
        Identity {
            hasura_role: hasura_role.map(str::to_string),
            user_id: session.get("user_id").cloned(),
            admin_secret,
            ..Self::from_auth(auth)
        }
    }
}

/// What [`observe`] leaves on a request, and what the server adds for them.
#[derive(Clone, Default)]
pub(crate) struct Observers {
    observers: Vec<Observer>,
    gates: Vec<Gate>,
    pub(crate) request_id: Option<String>,
    pub(crate) trace_id: Option<TraceId>,
}

/// An operation being answered. Tells its observers when it is finished, or
/// when it is dropped without having been.
pub(crate) struct Watch {
    observers: Vec<Observer>,
    gates: Vec<Gate>,
    operation: Operation,
    started: Instant,
}

impl Watch {
    /// `None`, and no cost, where nobody observes.
    pub(crate) fn start(observers: Option<&Observers>, transport: Transport) -> Option<Self> {
        let observers = observers?;
        Some(Watch {
            observers: observers.observers.clone(),
            gates: observers.gates.clone(),
            operation: Operation {
                transport,
                kind: OperationKind::Unknown,
                identity: None,
                name: None,
                fields: Vec::new(),
                outcome: Outcome::Unanswered,
                status: None,
                duration: Duration::ZERO,
                request_id: observers.request_id.clone(),
                trace_id: observers.trace_id,
            },
            started: Instant::now(),
        })
    }

    #[cfg(feature = "graphql")]
    pub(crate) fn identified(&mut self, identity: Identity) {
        self.operation.identity = Some(identity);
    }

    /// Fill in what a REST request is.
    ///
    /// Authenticates it by the function the engine then does so with. Asked
    /// twice rather than handed over, because the engine answers a request
    /// whole and serves hosts that have nobody to tell.
    pub(crate) async fn rest(
        &mut self,
        state: &crate::AppState,
        method: &http::Method,
        path: &str,
        headers: &http::HeaderMap,
    ) {
        // Until it is known to be less: this future can be dropped at any await.
        self.operation.kind = OperationKind::Write;
        let safe = [http::Method::GET, http::Method::HEAD, http::Method::OPTIONS];
        if safe.contains(method) || only_reads(path, &*state.schema_cache().await) {
            self.operation.kind = OperationKind::Read;
        }
        if let Ok(auth) = postrust_engine::authenticate(state, headers).await {
            self.operation.identity = Some(Identity::from_auth(&auth));
        }
    }

    /// Fill in what a GraphQL request asks for.
    #[cfg(feature = "graphql")]
    pub(crate) fn graphql(&mut self, request: &async_graphql::Request) {
        let (kind, name, fields) = document::summary(request);
        self.operation.kind = kind;
        self.operation.name = name;
        self.operation.fields = fields;
    }

    /// Ask the gates, now that the caller is known. Nothing is asked about a
    /// caller who is not: the server refuses that one itself.
    pub(crate) fn admit(&mut self) -> Result<(), Refusal> {
        if self.gates.is_empty() || self.operation.identity.is_none() {
            return Ok(());
        }
        self.operation.duration = self.started.elapsed();
        self.gates.iter().try_for_each(|gate| gate(&self.operation))
    }

    /// The operation was answered.
    pub(crate) fn finish(mut self, status: Option<u16>, failed: bool) {
        self.operation.status = status;
        self.operation.outcome = match failed {
            true => Outcome::Failed,
            false => Outcome::Succeeded,
        };
        // Dropped here, which is what tells.
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.operation.duration = self.started.elapsed();
        for observer in &self.observers {
            observer(&self.operation);
        }
    }
}

/// Whether `path`, below the API's mount, is of a function that says it only
/// reads: every one of that name, in whichever schema the request meant.
/// Whatever cannot be told is taken to write.
fn only_reads(path: &str, schema_cache: &postrust_core::SchemaCache) -> bool {
    let path = path.trim_matches('/');
    let Some(name) = path.strip_prefix("rpc/") else {
        return false;
    };
    let mut known = schema_cache
        .routines
        .iter()
        .filter(|(function, _)| function.name == name)
        .flat_map(|(_, overloads)| overloads)
        .peekable();
    known.peek().is_some() && known.all(|function| function.is_safe_for_get())
}

/// Reading a GraphQL document for what it asks.
#[cfg(feature = "graphql")]
mod document {
    use super::OperationKind;
    use async_graphql::parser::types::{
        DocumentOperations, ExecutableDocument, OperationDefinition, OperationType, Selection,
        SelectionSet,
    };
    use std::collections::HashSet;

    /// What kind of operation the request selects, its name and root fields.
    pub(super) fn summary(
        request: &async_graphql::Request,
    ) -> (OperationKind, Option<String>, Vec<String>) {
        let wanted = request.operation_name.as_deref();
        let Ok(document) = async_graphql::parser::parse_query(&request.query) else {
            return (
                OperationKind::Unknown,
                wanted.map(str::to_string),
                Vec::new(),
            );
        };
        // As async-graphql selects: the one named, or the only one there is.
        let selected = match (&document.operations, wanted) {
            (DocumentOperations::Single(only), _) => Some((wanted, only)),
            (DocumentOperations::Multiple(named), Some(wanted)) => {
                named.get(wanted).map(|one| (Some(wanted), one))
            }
            (DocumentOperations::Multiple(named), None) if named.len() == 1 => named
                .iter()
                .next()
                .map(|(name, one)| (Some(name.as_str()), one)),
            (DocumentOperations::Multiple(_), None) => None,
        };
        if let Some((name, operation)) = selected {
            return (
                kind(&operation.node),
                name.map(str::to_string),
                root_fields(&document, &operation.node),
            );
        }
        // Several and none selected, which is refused. A write if any is one,
        // so that what is made of the document here never says less than what
        // may have run.
        let kinds: Vec<_> = document
            .operations
            .iter()
            .map(|(_, each)| kind(&each.node))
            .collect();
        let kind = match kinds.contains(&OperationKind::Write) {
            true => OperationKind::Write,
            false => OperationKind::Unknown,
        };
        (kind, wanted.map(str::to_string), Vec::new())
    }

    fn kind(operation: &OperationDefinition) -> OperationKind {
        match operation.ty {
            OperationType::Query => OperationKind::Read,
            OperationType::Mutation => OperationKind::Write,
            OperationType::Subscription => OperationKind::Subscription,
        }
    }

    fn root_fields(document: &ExecutableDocument, operation: &OperationDefinition) -> Vec<String> {
        let mut fields = Vec::new();
        let mut seen = HashSet::new();
        // Each fragment is walked once: they may spread each other in a
        // circle, and spread one another so often that following each would
        // take for ever.
        let mut spread = HashSet::new();
        let mut left: Vec<&SelectionSet> = vec![&operation.selection_set.node];
        while let Some(set) = left.pop() {
            let mut nested = Vec::new();
            for item in &set.items {
                match &item.node {
                    Selection::Field(field) => {
                        let name = field.node.name.node.as_str();
                        if seen.insert(name) {
                            fields.push(name.to_string());
                        }
                    }
                    Selection::InlineFragment(fragment) => {
                        nested.push(&fragment.node.selection_set.node);
                    }
                    Selection::FragmentSpread(fragment) => {
                        let name = &fragment.node.fragment_name.node;
                        if spread.insert(name.as_str()) {
                            if let Some(fragment) = document.fragments.get(name) {
                                nested.push(&fragment.node.selection_set.node);
                            }
                        }
                    }
                }
            }
            left.extend(nested.into_iter().rev());
        }
        fields
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn read(query: &str, name: Option<&str>) -> (OperationKind, Option<String>, Vec<String>) {
            let mut request = async_graphql::Request::new(query);
            request.operation_name = name.map(str::to_string);
            summary(&request)
        }

        fn names(fields: &[&str]) -> Vec<String> {
            fields.iter().map(|field| field.to_string()).collect()
        }

        #[test]
        fn the_operation_is_named_with_its_root_fields_and_not_their_aliases() {
            assert_eq!(
                read(
                    "mutation Pay { a: insert_x { id } b: insert_x { id } delete_y { id } }",
                    None
                ),
                (
                    OperationKind::Write,
                    Some("Pay".to_string()),
                    names(&["insert_x", "delete_y"])
                )
            );
            assert_eq!(
                read("{ users { id } }", None),
                (OperationKind::Read, None, names(&["users"]))
            );
            assert_eq!(
                read("subscription S { users { id } }", None).0,
                OperationKind::Subscription
            );
        }

        #[test]
        fn root_fields_are_found_in_fragments_even_circular_ones() {
            let (kind, _, fields) = read(
                "mutation { ...a ... on mutation_root { delete_z { id } } }
                 fragment a on mutation_root { insert_x { id } ...b }
                 fragment b on mutation_root { update_y { id } ...a }",
                None,
            );
            assert_eq!(kind, OperationKind::Write);
            assert_eq!(fields.len(), 3, "{fields:?}");
            for field in ["insert_x", "update_y", "delete_z"] {
                assert!(fields.iter().any(|f| f == field), "{fields:?}");
            }
        }

        #[test]
        fn of_several_operations_the_selected_one_counts() {
            let two = "query Q { users { id } } mutation M { delete_users { id } }";
            assert_eq!(read(two, Some("Q")).0, OperationKind::Read);
            assert_eq!(
                read(two, Some("M")),
                (
                    OperationKind::Write,
                    Some("M".to_string()),
                    names(&["delete_users"])
                )
            );
            // Refused by the server, and taken for the worst of them.
            assert_eq!(read(two, None).0, OperationKind::Write);
            assert_eq!(read(two, Some("other")).0, OperationKind::Write);
        }

        #[test]
        fn what_cannot_be_read_is_unknown() {
            assert_eq!(read("mutation {", None).0, OperationKind::Unknown);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn observed(extensions: &mut Extensions) -> Arc<Mutex<Vec<Operation>>> {
        let told = Arc::new(Mutex::new(Vec::new()));
        let into = Arc::clone(&told);
        observe(extensions, move |operation| {
            into.lock().unwrap().push(operation.clone())
        });
        told
    }

    #[test]
    fn a_request_nobody_observes_is_not_watched() {
        let extensions = Extensions::new();
        assert!(Watch::start(extensions.get(), Transport::Rest).is_none());
    }

    #[test]
    fn every_observer_is_told_once() {
        let mut extensions = Extensions::new();
        let (one, two) = (observed(&mut extensions), observed(&mut extensions));
        let watch = Watch::start(extensions.get(), Transport::Rest).unwrap();
        watch.finish(Some(201), false);
        for told in [one, two] {
            let told = told.lock().unwrap();
            assert_eq!(told.len(), 1);
            assert_eq!(told[0].status, Some(201));
            assert_eq!(told[0].outcome, Outcome::Succeeded);
        }
    }

    #[test]
    fn an_operation_that_is_dropped_is_told_of_as_unanswered() {
        let mut extensions = Extensions::new();
        let told = observed(&mut extensions);
        drop(Watch::start(extensions.get(), Transport::GraphQl));
        let told = told.lock().unwrap();
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].outcome, Outcome::Unanswered);
        assert_eq!(told[0].status, None);
    }
}
