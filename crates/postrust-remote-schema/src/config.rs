//! What a remote schema is.

use crate::introspection::is_name;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::Url;
use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

/// How long a remote has to answer unless told otherwise. Hasura's default.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// The longest timeout accepted: an hour. A mutation holds a database
/// connection while it waits, and a typo should not hold one for a year.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// How large an answer may be unless told otherwise: 16 MiB. The answer to the
/// introspection query counts too, and some public schemas run to several.
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// A value written down, or the name of the variable it is in.
#[derive(Clone)]
enum Source {
    Literal(String),
    Env(String),
}

impl Source {
    fn read(&self, remote: &str) -> Result<String, ConfigError> {
        match self {
            Source::Literal(value) => Ok(value.clone()),
            Source::Env(variable) => {
                std::env::var(variable).map_err(|_| ConfigError::MissingVariable {
                    remote: remote.to_string(),
                    variable: variable.clone(),
                })
            }
        }
    }
}

/// Neither a URL nor a header's value is ever shown: either may hold a
/// credential.
impl fmt::Debug for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Source::Literal(_) => f.write_str("<given>"),
            Source::Env(variable) => write!(f, "<from {variable}>"),
        }
    }
}

/// Another GraphQL server, and how its fields are added to this one's.
///
/// ```
/// use postrust_remote_schema::RemoteSchema;
/// use std::time::Duration;
///
/// let billing = RemoteSchema::from_env("billing", "BILLING_GRAPHQL_URL")
///     .header_from_env("authorization", "BILLING_TOKEN")
///     .timeout(Duration::from_secs(10))
///     .namespace("billing")
///     .type_prefix("Billing_")
///     .roles(["accountant"]);
/// ```
///
/// Nothing is checked here: [`RemoteSchemas::new`](crate::RemoteSchemas::new)
/// does that, and reads the environment.
#[derive(Debug, Clone)]
pub struct RemoteSchema {
    pub(crate) name: String,
    url: Source,
    headers: Vec<(String, Source)>,
    pub(crate) timeout: Duration,
    pub(crate) max_response_bytes: usize,
    pub(crate) type_prefix: String,
    pub(crate) type_suffix: String,
    pub(crate) namespace: Option<String>,
    pub(crate) roles: BTreeSet<String>,
    pub(crate) public: bool,
    pub(crate) optional: bool,
}

impl RemoteSchema {
    /// The remote called `name` at `url`, for administrators only.
    pub fn new(name: impl Into<String>, url: impl Into<String>) -> Self {
        Self::at(name.into(), Source::Literal(url.into()))
    }

    /// The remote called `name`, whose URL is in the environment variable
    /// `variable`. The better choice for a URL that holds a credential.
    pub fn from_env(name: impl Into<String>, variable: impl Into<String>) -> Self {
        Self::at(name.into(), Source::Env(variable.into()))
    }

    fn at(name: String, url: Source) -> Self {
        RemoteSchema {
            name,
            url,
            headers: Vec::new(),
            timeout: DEFAULT_TIMEOUT,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            type_prefix: String::new(),
            type_suffix: String::new(),
            namespace: None,
            roles: BTreeSet::new(),
            public: false,
            optional: false,
        }
    }

    /// Send a header with every request, the introspection query's included.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers
            .push((name.into(), Source::Literal(value.into())));
        self
    }

    /// Send a header whose value is in the environment variable `variable`.
    pub fn header_from_env(mut self, name: impl Into<String>, variable: impl Into<String>) -> Self {
        self.headers
            .push((name.into(), Source::Env(variable.into())));
        self
    }

    /// How long one request may take, from connecting to the last byte of the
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

    /// Put this before the name of each of the remote's types, so they cannot
    /// clash with a table's. Hasura's `customization.type_names.prefix`.
    ///
    /// The five built-in scalars keep their names. So do the remote's root
    /// types, which are named after the [`namespace`](Self::namespace) where
    /// there is one, as Hasura names them.
    pub fn type_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.type_prefix = prefix.into();
        self
    }

    /// Put this after the name of each of the remote's types. Hasura's
    /// `customization.type_names.suffix`. See [`Self::type_prefix`].
    pub fn type_suffix(mut self, suffix: impl Into<String>) -> Self {
        self.type_suffix = suffix.into();
        self
    }

    /// Put the remote's root fields under one field of this name, on the query
    /// root and on the mutation root, rather than on the roots themselves.
    /// Hasura's `customization.root_fields_namespace`.
    pub fn namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = Some(namespace.into());
        self
    }

    /// Let these Hasura roles use every field of the remote, beside an
    /// administrator. Added to those given before.
    ///
    /// A role has to be named by the server's permission document to have a
    /// schema at all; one that is not gets nothing, this included. An
    /// inherited role has to be named here itself.
    pub fn roles<R: Into<String>>(mut self, roles: impl IntoIterator<Item = R>) -> Self {
        self.roles.extend(roles.into_iter().map(Into::into));
        self
    }

    /// Let everyone use every field of the remote: each role the permission
    /// document names and, on a server with no such document, every caller,
    /// an anonymous one included.
    pub fn public(mut self) -> Self {
        self.public = true;
        self
    }

    /// Start the server even if this remote cannot be introspected, without
    /// its fields. It is asked again in the background, and its fields appear
    /// the next time the GraphQL schema is rebuilt after it has answered,
    /// which is on the next reload of the schema cache.
    ///
    /// Without this the server does not start.
    pub fn start_without_it(mut self) -> Self {
        self.optional = true;
        self
    }

    /// Whether the schema built for `scope` gets the remote's fields.
    pub(crate) fn in_scope(&self, scope: Option<&str>) -> bool {
        match scope {
            None => true,
            Some(role) => self.public || self.roles.contains(role),
        }
    }

    /// Whether a caller speaking as `role` may use the remote's fields.
    ///
    /// Asked for each request as well as for each schema, because the
    /// unrestricted schema answers *everyone* on a server with no permission
    /// document. There the fields can be seen by all, and used only by those
    /// this lets through.
    pub(crate) fn allows(&self, role: Option<&str>) -> bool {
        self.public
            || role.is_some_and(|role| {
                role == postrust_auth::hasura::ADMIN_ROLE || self.roles.contains(role)
            })
    }

    /// Check everything, read the environment, and return where requests go
    /// and what headers they carry.
    pub(crate) fn resolve(&self) -> Result<(Url, HeaderMap), ConfigError> {
        let remote = || self.name.clone();
        let invalid = |reason: &str| ConfigError::Invalid {
            remote: remote(),
            reason: reason.to_string(),
        };

        if self.name.trim().is_empty() || self.name.chars().any(char::is_control) {
            return Err(ConfigError::InvalidName(self.name.clone()));
        }
        if self.timeout.is_zero() || self.timeout > MAX_TIMEOUT {
            return Err(invalid(
                "the timeout must be above zero and at most an hour",
            ));
        }
        if self.max_response_bytes == 0 {
            return Err(invalid(
                "max_response_bytes is 0, so every answer is refused",
            ));
        }
        if !self.type_prefix.is_empty() && !is_name(&self.type_prefix) {
            return Err(invalid("the type prefix cannot start a GraphQL name"));
        }
        // Checked behind a letter, since a suffix may start with a digit.
        if !is_name(&format!("a{}", self.type_suffix)) {
            return Err(invalid("the type suffix cannot end a GraphQL name"));
        }
        if let Some(namespace) = &self.namespace {
            if !is_name(namespace) || namespace.starts_with("__") {
                return Err(invalid("the namespace is not a GraphQL name"));
            }
        }
        if self.roles.iter().any(|role| role.trim().is_empty()) {
            return Err(invalid("a role has an empty name"));
        }

        let url = self.url.read(&self.name)?;
        // The parser's reason does not repeat the URL.
        let url = Url::parse(url.trim()).map_err(|e| ConfigError::InvalidUrl {
            remote: remote(),
            reason: e.to_string(),
        })?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(ConfigError::InvalidUrl {
                remote: remote(),
                reason: "the scheme is not http or https".to_string(),
            });
        }

        let mut headers = HeaderMap::new();
        for (name, value) in &self.headers {
            let refused = |reason: &'static str| ConfigError::InvalidHeader {
                remote: remote(),
                header: name.clone(),
                reason,
            };
            let parsed = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| refused("it is not a valid header name"))?;
            // What the body is and how it is framed is not configuration.
            if matches!(
                parsed.as_str(),
                "content-type" | "content-length" | "transfer-encoding" | "connection"
            ) {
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
        Ok((url, headers))
    }
}

/// Why a remote schema was refused before it was asked anything.
///
/// No message repeats a URL or a header's value: either may hold a credential,
/// and these end up in logs.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ConfigError {
    /// An empty name, or one that would garble a log line.
    #[error("remote schema name {0:?} is empty or has a control character in it")]
    InvalidName(String),

    /// Two remotes of one name.
    #[error("two remote schemas are named {0:?}")]
    DuplicateName(String),

    /// A URL no request can be sent to.
    #[error("the URL of remote schema {remote:?} is not usable: {reason}")]
    InvalidUrl {
        /// The remote.
        remote: String,
        /// What is wrong with it.
        reason: String,
    },

    /// A header that cannot be sent.
    #[error("header {header:?} of remote schema {remote:?} is not usable: {reason}")]
    InvalidHeader {
        /// The remote.
        remote: String,
        /// The header's name.
        header: String,
        /// What is wrong with it.
        reason: &'static str,
    },

    /// A variable that is not there to read.
    #[error(
        "remote schema {remote:?} needs the environment variable {variable}, which is not set \
         or is not valid Unicode"
    )]
    MissingVariable {
        /// The remote.
        remote: String,
        /// The variable's name.
        variable: String,
    },

    /// Any other setting out of range.
    #[error("remote schema {remote:?}: {reason}")]
    Invalid {
        /// The remote.
        remote: String,
        /// What is wrong.
        reason: String,
    },

    /// The HTTP client could not be made.
    #[error("could not set up the HTTP client for remote schemas: {0}")]
    HttpClient(String),
}
