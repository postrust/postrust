//! What a remote schema is.

use crate::introspection::is_name;
use crate::joined::{OnType, RemoteToRemoteRelationship, RemoteTypeRelationship};
use crate::relationship::RemoteRelationship;
use crate::subset;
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

/// How many rows of a relationship are looked up in one request unless told
/// otherwise. Some servers refuse a query with too many fields in it.
pub const DEFAULT_BATCH_SIZE: usize = 100;

/// A value written down, or the name of the variable it is in.
#[derive(Clone)]
enum Source {
    Literal(String),
    /// With `{{NAME}}` in it for what is in the environment, as Hasura exports
    /// a URL or a header that was written that way.
    Template(String),
    Env(String),
}

impl Source {
    fn read(&self, remote: &str) -> Result<String, ConfigError> {
        let variable = |name: &str| {
            std::env::var(name).map_err(|_| ConfigError::MissingVariable {
                remote: remote.to_string(),
                variable: name.to_string(),
            })
        };
        let written = match self {
            Source::Literal(value) => return Ok(value.clone()),
            Source::Env(name) => return variable(name),
            Source::Template(written) => written,
        };
        // Read as the actions and the event triggers read one: spaces around
        // the name do not count, and what a variable holds is not looked at
        // for more templates.
        let mut filled = String::with_capacity(written.len());
        let mut rest = written.as_str();
        while let Some((before, after)) = rest.split_once("{{") {
            let (name, after) = after.split_once("}}").ok_or_else(|| ConfigError::Invalid {
                remote: remote.to_string(),
                reason: "a \"{{\" in the URL or in a header is never closed".to_string(),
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
            Source::Literal(_) | Source::Template(_) => f.write_str("<given>"),
            Source::Env(variable) => write!(f, "<from {variable}>"),
        }
    }
}

/// A role's schema as it was given. Not shown, since a preset in it may be a
/// credential for the remote.
#[derive(Clone)]
pub(crate) struct Sdl(pub(crate) String);

impl fmt::Debug for Sdl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<given>")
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
    /// A list, so that a role given two is found rather than given the last.
    pub(crate) role_schemas: Vec<(String, Sdl)>,
    pub(crate) public: bool,
    pub(crate) optional: bool,
    pub(crate) session_variables: bool,
    pub(crate) client_headers: bool,
    pub(crate) relationships: Vec<RemoteRelationship>,
    pub(crate) type_relationships: Vec<RemoteTypeRelationship>,
    pub(crate) remote_relationships: Vec<RemoteToRemoteRelationship>,
    pub(crate) batch_size: usize,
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

    /// As [`new`](Self::new), with `{{NAME}}` in `url` for the environment
    /// variable of that name. Only for a URL out of Hasura's metadata: one
    /// given in code goes out as it is written.
    pub(crate) fn templated(name: impl Into<String>, url: impl Into<String>) -> Self {
        Self::at(name.into(), Source::Template(url.into()))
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
            role_schemas: Vec::new(),
            public: false,
            optional: false,
            session_variables: false,
            client_headers: false,
            relationships: Vec::new(),
            type_relationships: Vec::new(),
            remote_relationships: Vec::new(),
            batch_size: DEFAULT_BATCH_SIZE,
        }
    }

    /// Send a header with every request, the introspection query's included.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers
            .push((name.into(), Source::Literal(value.into())));
        self
    }

    /// As [`header`](Self::header), with templates as in
    /// [`templated`](Self::templated).
    pub(crate) fn templated_header(
        mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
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

    /// Tell the remote who is asking: send each of the caller's session
    /// variables, `x-hasura-role` among them, as a header of that name.
    /// Hasura does this for every remote. Here it is asked for, because it
    /// gives whoever runs the remote your users' identities.
    ///
    /// They are the session this server verified, never what a client put in
    /// a header of its own. A [`header`](Self::header) of the same name is sent
    /// instead, and the admin secret never is.
    ///
    /// A caller with a variable that cannot be a header (a line break in it,
    /// or a space at an end) is refused and nothing is sent. Without the
    /// variable the remote might take it for somebody with more rights.
    ///
    /// The introspection query has no caller, and so none of these.
    pub fn send_session_variables(mut self) -> Self {
        self.session_variables = true;
        self
    }

    /// Send the headers of the client's own request on to the remote,
    /// `Authorization` and `Cookie` among them. Hasura's
    /// `forward_client_headers`. Only for a remote that may act as your users.
    ///
    /// Not sent on are those about the request itself (`Host`, `Accept`,
    /// `Content-Type` and such) and any `x-hasura-*` header, the admin secret
    /// included: see [`send_session_variables`](Self::send_session_variables)
    /// for those. A [`header`](Self::header) of the same name is sent instead
    /// of the client's.
    ///
    /// The introspection query has no client, and so none of these.
    pub fn forward_client_headers(mut self) -> Self {
        self.client_headers = true;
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

    /// Let one role use part of the remote: what `sdl` declares and nothing
    /// else. Hasura's `add_remote_schema_permissions`.
    ///
    /// `sdl` is a GraphQL schema in the remote's own names, whatever the
    /// [prefix](Self::type_prefix) or [namespace](Self::namespace) here. Each
    /// type, field, argument and enum value in it has to be the remote's, with
    /// the same type. An argument may have `@preset(value: ...)`, which takes
    /// it from the role and sends the value, or the session variable it names.
    ///
    /// ```
    /// # use postrust_remote_schema::{RemoteSchema, RemoteSchemas};
    /// let billing = RemoteSchema::new("billing", "https://billing.example.com/graphql")
    ///     .role_schema("customer", r#"
    ///         type Query {
    ///             invoices(customer: ID! @preset(value: "x-hasura-user-id")): [Invoice!]!
    ///         }
    ///         type Invoice { id: ID! due: String }
    ///     "#);
    /// RemoteSchemas::new([billing])?;
    /// # Ok::<(), postrust_remote_schema::ConfigError>(())
    /// ```
    ///
    /// The role gets this part and no more even where the remote is
    /// [`public`](Self::public). Naming it in [`roles`](Self::roles) as well is
    /// refused, as is a schema for the administrator, who has everything.
    ///
    /// A schema that does not parse is refused by
    /// [`RemoteSchemas::new`](crate::RemoteSchemas::new). One that does not fit
    /// the remote stops the start or, with
    /// [`start_without_it`](Self::start_without_it), leaves the role with
    /// nothing of this remote. It never gets the whole instead.
    ///
    /// This needs a permission document that names the role: without one there
    /// is a single schema for everybody, and the role is refused.
    pub fn role_schema(mut self, role: impl Into<String>, sdl: impl Into<String>) -> Self {
        self.role_schemas.push((role.into(), Sdl(sdl.into())));
        self
    }

    /// Put one of the remote's fields on the rows of a table. Hasura's remote
    /// relationship.
    ///
    /// Who may use the remote's root field may use the relationship: an
    /// administrator, the roles given the whole, and a role with a
    /// [`role_schema`](Self::role_schema) that has the field and every argument
    /// the relationship gives. Where the role's schema has a `@preset` on one
    /// of those the role does not get the relationship. Nor does a role that
    /// may not read the table, or a column it is answered from.
    ///
    /// The rows of one operation are looked up together, and never with those
    /// of another; see [`batch_size`](Self::batch_size).
    ///
    /// One that does not fit the remote or the table stops the start. With
    /// [`start_without_it`](Self::start_without_it), one that does not fit the
    /// remote is left out and an error logged.
    pub fn relationship(mut self, relationship: RemoteRelationship) -> Self {
        self.relationships.push(relationship);
        self
    }

    /// Put the rows of a table on one of the remote's object types. Hasura's
    /// remote relationship from a remote schema to a database.
    ///
    /// The field is there wherever the type is: below the remote's root
    /// fields, and below a [`relationship`](Self::relationship). Who has it is
    /// who has the type and may read the table and the columns joined on. A
    /// role with a [`role_schema`](Self::role_schema) that leaves out a field
    /// joined on, or has a `@preset` on it, does not: the rows would tell it
    /// what the field is.
    ///
    /// **One query is made to the database for each object**, however many the
    /// remote answers with.
    ///
    /// One that does not fit the remote or the table stops the start. With
    /// [`start_without_it`](Self::start_without_it), one that does not fit the
    /// remote is left out and an error logged.
    pub fn type_relationship(mut self, relationship: RemoteTypeRelationship) -> Self {
        self.type_relationships.push(relationship);
        self
    }

    /// Put a field of a remote's query root on one of this remote's object
    /// types: another remote's, or this one's own. Hasura's remote relationship
    /// from a remote schema to a remote schema.
    ///
    /// The field is there wherever the type is, as that of a
    /// [`type_relationship`](Self::type_relationship). A role has it if it has
    ///
    /// - the type and every field joined on, of this remote. With a `@preset`
    ///   on one of those, it does not;
    /// - the root field and every argument the relationship gives, of the
    ///   other remote. With a `@preset` on one of those, it does not either.
    ///
    /// The other remote is sent what a query of the caller's own to it would
    /// be: its own configured headers and its own settings on whom to tell it
    /// of, and none of this one's.
    ///
    /// The objects of one operation are looked up together, up to the other
    /// remote's [`batch_size`](Self::batch_size) in one request.
    ///
    /// One to a remote that is not configured is refused by
    /// [`RemoteSchemas::new`](crate::RemoteSchemas::new). One that does not fit
    /// either remote stops the start. With
    /// [`start_without_it`](Self::start_without_it) on *this* remote it is left
    /// out and an error logged. While the other remote is away the field is
    /// not there.
    pub fn remote_relationship(mut self, relationship: RemoteToRemoteRelationship) -> Self {
        self.remote_relationships.push(relationship);
        self
    }

    /// The relationships on its types, whatever answers them.
    pub(crate) fn on_types(&self) -> impl Iterator<Item = OnType> + '_ {
        let tables = self.type_relationships.iter().cloned().map(OnType::Table);
        let remotes = self.remote_relationships.iter().cloned();
        tables.chain(remotes.map(OnType::Remote))
    }

    /// How many rows of a [`relationship`](Self::relationship) to this remote,
    /// or objects of a [`remote_relationship`](Self::remote_relationship) to
    /// it, go in one request at most. [`DEFAULT_BATCH_SIZE`] unless given.
    /// Lower it for a remote that limits how large a query may be.
    pub fn batch_size(mut self, rows: usize) -> Self {
        self.batch_size = rows;
        self
    }

    /// Let everyone use every field of the remote: each role the permission
    /// document names and, on a server with no such document, every caller,
    /// an anonymous one included. A role with a
    /// [`role_schema`](Self::role_schema) still has only that.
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

    /// Whether `role` was given part of the remote.
    pub(crate) fn has_part(&self, role: &str) -> bool {
        self.role_schemas.iter().any(|(given, _)| given == role)
    }

    /// Whether the schema built for `scope` gets every field of the remote.
    pub(crate) fn whole_in_scope(&self, scope: Option<&str>) -> bool {
        match scope {
            None => true,
            Some(role) => !self.has_part(role) && (self.public || self.roles.contains(role)),
        }
    }

    /// Whether a caller speaking as `role` may use the remote's fields as they
    /// are in the whole schema, or in the part that is `part_of` a role's.
    ///
    /// Asked for each request as well as for each schema, because the
    /// unrestricted schema answers *everyone* on a server with no permission
    /// document. There the fields can be seen by all, and used only by those
    /// this lets through. A role with a part of its own is not among them: the
    /// schema it was validated against there is the whole.
    pub(crate) fn allows(&self, role: Option<&str>, part_of: Option<&str>) -> bool {
        if part_of.is_some() {
            return role == part_of;
        }
        if role.is_some_and(|role| self.has_part(role)) {
            return false;
        }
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
        if self.batch_size == 0 {
            return Err(invalid("batch_size is 0, so no row could be looked up"));
        }
        for relationship in &self.relationships {
            relationship
                .check()
                .map_err(|reason| ConfigError::Relationship {
                    remote: remote(),
                    relationship: relationship.label(),
                    reason,
                })?;
        }
        let mut seen = BTreeSet::new();
        for relationship in self.on_types() {
            let label = relationship.label();
            relationship
                .check()
                .and_then(|()| match seen.insert(label.clone()) {
                    true => Ok(()),
                    false => Err("the type has another of that name".to_string()),
                })
                .map_err(|reason| ConfigError::Relationship {
                    remote: remote(),
                    relationship: label,
                    reason,
                })?;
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
        let mut seen = BTreeSet::new();
        for (role, sdl) in &self.role_schemas {
            let refused = |reason: String| ConfigError::RoleSchema {
                remote: remote(),
                role: role.clone(),
                reason,
            };
            let reason = if role.trim().is_empty() {
                "the role has an empty name"
            } else if role == postrust_auth::hasura::ADMIN_ROLE {
                "an administrator has the whole remote"
            } else if self.roles.contains(role) {
                "the role is also given the whole remote, by `roles`"
            } else if !seen.insert(role) {
                "the role is given two"
            } else {
                subset::parse(&sdl.0).map_err(refused)?;
                continue;
            };
            return Err(refused(reason.to_string()));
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

    /// A role's schema that is not one, whatever the remote has.
    #[error("the schema for role {role:?} of remote schema {remote:?} is not usable: {reason}")]
    RoleSchema {
        /// The remote.
        remote: String,
        /// The role.
        role: String,
        /// What is wrong.
        reason: String,
    },

    /// A relationship that could not be one, whatever the remote has, or that
    /// is declared twice.
    #[error("relationship {relationship:?} of remote schema {remote:?} is not usable: {reason}")]
    Relationship {
        /// The remote.
        remote: String,
        /// The table, or the remote's type, and the field's name.
        relationship: String,
        /// What is wrong.
        reason: String,
    },

    /// The HTTP client could not be made.
    #[error("could not set up the HTTP client for remote schemas: {0}")]
    HttpClient(String),
}
