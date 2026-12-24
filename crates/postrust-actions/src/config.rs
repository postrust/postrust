//! What an action is.

use crate::custom::{fields, is_declarable, parse_type, Fields, Side, Types, Written};
use crate::headers::is_framing;
use postrust_server::graphql::async_graphql::dynamic::TypeRef;
use postrust_webhook_transform::{
    Invalid, Request, RequestTransform, Response, ResponseTransform, TemplateError,
};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE};
use reqwest::Url;
use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

/// How long a handler has to answer unless told otherwise. Hasura's default.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// The longest timeout accepted: an hour. A mutation may hold a database
/// connection while it waits, and a typo should not hold one for a year.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// How large an answer may be unless told otherwise: 16 MiB.
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Which root an action is a field of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ActionKind {
    /// One that only reads.
    Query,
    /// One that does something.
    Mutation,
    /// A mutation that answers with an id before the handler is called, and a
    /// query field of the same name that answers with the result.
    Asynchronous,
}

/// Text with `{{NAME}}` in it for what is in the environment, or the name of
/// the variable that is the whole of it.
#[derive(Clone)]
enum Source {
    Template(String),
    Env(String),
}

impl Source {
    fn read(&self, action: &str) -> Result<String, ConfigError> {
        let variable = |name: &str| {
            std::env::var(name).map_err(|_| ConfigError::MissingVariable {
                action: action.to_string(),
                variable: name.to_string(),
            })
        };
        let written = match self {
            Source::Env(name) => return variable(name),
            Source::Template(written) => written,
        };
        let mut filled = String::with_capacity(written.len());
        let mut rest = written.as_str();
        while let Some((before, after)) = rest.split_once("{{") {
            let (name, after) = after.split_once("}}").ok_or_else(|| ConfigError::Invalid {
                action: action.to_string(),
                reason: "a \"{{\" in the handler or in a header is never closed".to_string(),
            })?;
            filled.push_str(before);
            filled.push_str(&variable(name.trim())?);
            rest = after;
        }
        filled.push_str(rest);
        Ok(filled)
    }
}

/// Neither a URL nor a header's value is ever shown: either may hold a
/// credential.
impl fmt::Debug for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Source::Template(_) => f.write_str("<given>"),
            Source::Env(variable) => write!(f, "<from {variable}>"),
        }
    }
}

/// A root field answered by an HTTP handler.
///
/// ```
/// use postrust_actions::Action;
///
/// let login = Action::mutation("login", "{{AUTH_URL}}/login")
///     .argument("email", "String!")
///     .argument("password", "String!")
///     .returns("Session!")
///     .header_from_env("x-action-secret", "ACTION_SECRET")
///     .roles(["anonymous"]);
/// ```
///
/// Nothing is checked here: [`Actions::new`](crate::Actions::new) does that,
/// and reads the environment.
#[derive(Debug, Clone)]
pub struct Action {
    pub(crate) name: String,
    pub(crate) kind: ActionKind,
    handler: Source,
    arguments: Vec<Written>,
    output: Option<String>,
    headers: Vec<(String, Source)>,
    pub(crate) client_headers: bool,
    pub(crate) ignored_headers: BTreeSet<String>,
    pub(crate) timeout: Duration,
    pub(crate) max_response_bytes: usize,
    pub(crate) roles: BTreeSet<String>,
    pub(crate) comment: Option<String>,
    request: Option<RequestTransform>,
    response: Option<ResponseTransform>,
}

impl Action {
    /// A field of the query root called `name`, answered by `handler`, for
    /// administrators only.
    ///
    /// `handler` is a URL. `{{NAME}}` in it stands for the environment
    /// variable of that name, as in Hasura.
    pub fn query(name: impl Into<String>, handler: impl Into<String>) -> Self {
        Self::new(ActionKind::Query, name.into(), handler.into())
    }

    /// A field of the mutation root. See [`query`](Self::query).
    pub fn mutation(name: impl Into<String>, handler: impl Into<String>) -> Self {
        Self::new(ActionKind::Mutation, name.into(), handler.into())
    }

    /// A field of the mutation root that answers with a `uuid!` at once, and
    /// has the handler called in the background. A field of the query root of
    /// the same name takes that as `id` and answers with `id`, `created_at`,
    /// `output` and `errors`. Hasura's `kind: asynchronous`.
    ///
    /// The result can be read by an administrator, and by a caller of a role
    /// given to [`roles`](Self::roles) whose session variables are all those
    /// of the caller that started it.
    ///
    /// Needs the table of [`crate::sql`], and a host that runs background
    /// work.
    pub fn asynchronous(name: impl Into<String>, handler: impl Into<String>) -> Self {
        Self::new(ActionKind::Asynchronous, name.into(), handler.into())
    }

    pub(crate) fn new(kind: ActionKind, name: String, handler: String) -> Self {
        Action {
            name,
            kind,
            handler: Source::Template(handler),
            arguments: Vec::new(),
            output: None,
            headers: Vec::new(),
            client_headers: false,
            ignored_headers: BTreeSet::new(),
            timeout: DEFAULT_TIMEOUT,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            roles: BTreeSet::new(),
            comment: None,
            request: None,
            response: None,
        }
    }

    /// Add an argument. `ty` is a GraphQL type, `[ItemInput!]!` say, of a
    /// built-in scalar or a custom type.
    pub fn argument(self, name: impl Into<String>, ty: impl Into<String>) -> Self {
        self.argument_written(Written::new(name, ty))
    }

    pub(crate) fn argument_written(mut self, argument: Written) -> Self {
        self.arguments.push(argument);
        self
    }

    /// The type of the answer. It has to be given.
    pub fn returns(mut self, ty: impl Into<String>) -> Self {
        self.output = Some(ty.into());
        self
    }

    /// Send a header with every request. `{{NAME}}` in the value stands for an
    /// environment variable.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers
            .push((name.into(), Source::Template(value.into())));
        self
    }

    /// Send a header whose value is in the environment variable `variable`.
    pub fn header_from_env(mut self, name: impl Into<String>, variable: impl Into<String>) -> Self {
        self.headers
            .push((name.into(), Source::Env(variable.into())));
        self
    }

    /// Send the headers of the client's own request on to the handler,
    /// `Authorization` and `Cookie` among them. Hasura's
    /// `forward_client_headers`. Only for a handler that may act as your
    /// users.
    ///
    /// Those of an [`asynchronous`](Self::asynchronous) action are kept in the
    /// database until its handler was called.
    ///
    /// Not sent on are those about the request itself (`Host`, `Accept`,
    /// `Content-Type` and such) and any `x-hasura-*` header, the admin secret
    /// included: the session the handler may believe is in the body. A
    /// [`header`](Self::header) of the same name is sent instead of the
    /// client's.
    pub fn forward_client_headers(mut self) -> Self {
        self.client_headers = true;
        self
    }

    /// Of the client's headers, do not send these on either. Hasura's
    /// `ignored_client_headers`, except that it adds to what is never sent and
    /// cannot take from it.
    pub fn ignore_client_headers<N: Into<String>>(
        mut self,
        names: impl IntoIterator<Item = N>,
    ) -> Self {
        self.ignored_headers
            .extend(names.into_iter().map(Into::into));
        self
    }

    /// How long the handler may take, from connecting to the last byte of the
    /// answer. [`DEFAULT_TIMEOUT`] unless given, and at most [`MAX_TIMEOUT`].
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// How large an answer may be before it is dropped and the field fails.
    /// [`DEFAULT_MAX_RESPONSE_BYTES`] unless given.
    pub fn max_response_bytes(mut self, bytes: usize) -> Self {
        self.max_response_bytes = bytes;
        self
    }

    /// Let these Hasura roles use the action, beside an administrator. Hasura's
    /// `permissions`. Added to those given before.
    ///
    /// A role has to be named by the server's permission document to have a
    /// schema at all; one that is not gets nothing, this included. An
    /// inherited role has to be named here itself.
    pub fn roles<R: Into<String>>(mut self, roles: impl IntoIterator<Item = R>) -> Self {
        self.roles.extend(roles.into_iter().map(Into::into));
        self
    }

    /// What the schema says of the field.
    pub fn comment(mut self, text: impl Into<String>) -> Self {
        self.comment = Some(text.into());
        self
    }

    /// Change the request the handler is sent. Hasura's `request_transform`.
    /// Replaces one given before.
    pub fn request_transform(mut self, transform: RequestTransform) -> Self {
        self.request = Some(transform);
        self
    }

    /// Change what the handler's answer is read as, before it is checked
    /// against the action's type. Hasura's `response_transform`. Replaces one
    /// given before.
    pub fn response_transform(mut self, transform: ResponseTransform) -> Self {
        self.response = Some(transform);
        self
    }

    /// Whether the schema built for `scope` has the field.
    pub(crate) fn in_scope(&self, scope: Option<&str>) -> bool {
        scope.is_none_or(|role| self.roles.contains(role))
    }

    /// Whether a caller speaking as `role` may use the field.
    ///
    /// Asked for each request as well as for each schema, because the
    /// unrestricted schema answers *everyone* on a server with no permission
    /// document. There the field can be seen by all, and used only by those
    /// this lets through.
    pub(crate) fn allows(&self, role: Option<&str>) -> bool {
        role.is_some_and(|role| {
            role == postrust_auth::hasura::ADMIN_ROLE || self.roles.contains(role)
        })
    }

    /// Check everything and read the environment.
    pub(crate) fn resolve(&self, types: &Types) -> Result<Resolved, ConfigError> {
        let action = || self.name.clone();
        let invalid = |reason: String| ConfigError::Invalid {
            action: action(),
            reason,
        };

        if !is_declarable(&self.name) {
            return Err(ConfigError::InvalidName(self.name.clone()));
        }
        if self.timeout.is_zero() || self.timeout > MAX_TIMEOUT {
            return Err(invalid(
                "the timeout must be above zero and at most an hour".to_string(),
            ));
        }
        if self.max_response_bytes == 0 {
            return Err(invalid(
                "max_response_bytes is 0, so every answer is refused".to_string(),
            ));
        }
        if self.roles.iter().any(|role| role.trim().is_empty()) {
            return Err(invalid("a role has an empty name".to_string()));
        }

        let arguments = fields("argument", self.arguments.clone()).map_err(invalid)?;
        for (name, argument) in &arguments {
            types
                .fits(&argument.ty, Side::Input)
                .map_err(|e| invalid(format!("the argument {name:?}: {e}")))?;
        }
        let output = self
            .output
            .as_deref()
            .ok_or_else(|| invalid("it has no output type".to_string()))?;
        let output = parse_type(output)
            .and_then(|ty| types.fits(&ty, Side::Output).map(|()| ty))
            .map_err(|e| invalid(format!("the output type: {e}")))?;

        // The parser's reason does not repeat the URL.
        let refused = |reason: String| ConfigError::InvalidUrl {
            action: action(),
            reason,
        };
        let url = self.handler.read(&self.name)?;
        let base_url = url.trim().to_string();
        let url = Url::parse(&base_url).map_err(|e| refused(e.to_string()))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(refused("the scheme is not http or https".to_string()));
        }

        let mut headers = HeaderMap::new();
        for (name, value) in &self.headers {
            let refused = |reason: &'static str| ConfigError::InvalidHeader {
                action: action(),
                header: name.clone(),
                reason,
            };
            let parsed = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| refused("it is not a valid header name"))?;
            // What the body is and how it is framed is not configuration.
            if parsed == CONTENT_TYPE || is_framing(parsed.as_str()) {
                return Err(refused("it is set by the server itself"));
            }
            let mut value = HeaderValue::from_str(&value.read(&self.name)?)
                .map_err(|_| refused("its value is not a valid header value"))?;
            // Kept out of any `Debug` output further down.
            value.set_sensitive(true);
            if headers.insert(parsed, value).is_some() {
                return Err(refused("it is given twice"));
            }
        }
        let unusable = |e: Invalid| match e {
            Invalid::Template { part, error } => ConfigError::Template {
                action: action(),
                part,
                error,
            },
            Invalid::Header { header, reason } => ConfigError::InvalidHeader {
                action: action(),
                header,
                reason,
            },
            other => invalid(other.to_string()),
        };
        let request = self.request.as_ref().map(Request::compile);
        let response = self.response.as_ref().map(Response::compile);
        Ok(Resolved {
            arguments,
            output,
            url,
            base_url,
            headers,
            request: request.transpose().map_err(unusable)?,
            response: response.transpose().map_err(unusable)?,
        })
    }
}

/// What was read out of an [`Action`].
pub(crate) struct Resolved {
    pub(crate) arguments: Fields,
    pub(crate) output: TypeRef,
    pub(crate) url: Url,
    pub(crate) base_url: String,
    pub(crate) headers: HeaderMap,
    pub(crate) request: Option<Request>,
    pub(crate) response: Option<Response>,
}

/// Why actions were refused.
///
/// No message repeats a URL or a header's value: either may hold a credential,
/// and these end up in logs.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ConfigError {
    /// A name no field can have.
    #[error("action name {0:?} is not a GraphQL name")]
    InvalidName(String),

    /// Two actions of one name, whichever root each is on.
    #[error("two actions are named {0:?}")]
    DuplicateAction(String),

    /// Two custom types of one name.
    #[error("two custom types are named {0:?}")]
    DuplicateType(String),

    /// A custom type that cannot be served.
    #[error("custom type {name:?} is not usable: {reason}")]
    Type {
        /// The type.
        name: String,
        /// What is wrong with it.
        reason: String,
    },

    /// A handler no request can be sent to.
    #[error("the handler of action {action:?} is not usable: {reason}")]
    InvalidUrl {
        /// The action.
        action: String,
        /// What is wrong with its URL.
        reason: String,
    },

    /// A header that cannot be sent.
    #[error("header {header:?} of action {action:?} is not usable: {reason}")]
    InvalidHeader {
        /// The action.
        action: String,
        /// The header's name.
        header: String,
        /// What is wrong with it.
        reason: &'static str,
    },

    /// A variable that is not there to read.
    #[error(
        "action {action:?} needs the environment variable {variable:?}, which is not set or is \
         not valid Unicode"
    )]
    MissingVariable {
        /// The action.
        action: String,
        /// The variable's name.
        variable: String,
    },

    /// A template that is not one.
    #[error("the {part} of action {action:?} is not a usable template: {error}")]
    Template {
        /// The action.
        action: String,
        /// Which of its templates, by its key in Hasura's metadata.
        part: String,
        /// What is wrong with it, and where in it.
        error: TemplateError,
    },

    /// Any other setting that cannot be used.
    #[error("action {action:?}: {reason}")]
    Invalid {
        /// The action.
        action: String,
        /// What is wrong.
        reason: String,
    },

    /// Actions and types that are each well-formed and do not make a schema.
    #[error("the actions and their types do not make a GraphQL schema: {0}")]
    Schema(String),

    /// A database role that cannot be named in SQL.
    #[error("{0:?} is not the name of a database role")]
    InvalidRole(String),

    /// The HTTP client could not be made.
    #[error("could not set up the HTTP client for actions: {0}")]
    HttpClient(String),
}
