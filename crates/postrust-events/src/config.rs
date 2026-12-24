//! What a trigger is.
//!
//! A trigger can be written in this crate's own flat form, which is what
//! serializing an [`EventTrigger`] gives:
//!
//! ```json
//! {"name": "order_paid", "table": "orders", "operations": ["update"],
//!  "update_columns": ["paid_at"], "webhook": "https://example.com/hook"}
//! ```
//!
//! or as Hasura writes it: the arguments of `create_event_trigger`, or an entry
//! of a table's `event_triggers` in exported metadata. An exported entry does
//! not name its table, since it sits under it;
//! [`EventTrigger::from_hasura_metadata`] reads a whole document and fills it in.
//!
//! `{{NAME}}` in a webhook or in a header's `value` stands for the environment
//! variable `NAME`, as in Hasura. The variables are read when the worker is
//! made, and one that is not set is an error then.
//!
//! `request_transform` and `response_transform` are Hasura's REST connectors.
//! They are read last: a webhook and its headers are first filled in from the
//! environment, once, and the transforms' own templates are evaluated over the
//! result for every delivery. `{{NAME}}` is no environment variable in one of
//! those.
//!
//! A key that is not understood is an error rather than ignored: a payload of
//! selected columns changes the body a handler receives, for one, and dropping
//! it silently would deliver something the handler does not expect.

use crate::template;
use postrust_webhook_transform::{
    Invalid, Request, RequestTransform, Response, ResponseTransform, TemplateError,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// The longest a trigger's name may be: Hasura's own limit, and short enough
/// that the database trigger's name, prefix included, fits in the 63 bytes
/// PostgreSQL keeps of an identifier. A longer one would be cut without an
/// error, and two triggers could end up as one.
pub const MAX_NAME_LEN: usize = 42;

/// The longest interval or timeout accepted, in seconds: a year. Only there
/// so that a typo is an error here and not an overflow in date arithmetic.
const MAX_SECONDS: u64 = 365 * 24 * 60 * 60;

/// One trigger: which changes to which table go to which webhook.
///
/// Build one with [`EventTrigger::new`] and assign the fields that should
/// differ, or deserialize it. Neither checks it: [`EventTrigger::validate`]
/// does, and everything here that uses a trigger calls it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Document")]
#[non_exhaustive]
pub struct EventTrigger {
    /// Unique among triggers. Part of the database trigger's name, so limited
    /// to what an identifier can hold: a letter, then letters, digits, `_` and
    /// `-`, up to [`MAX_NAME_LEN`].
    pub name: String,
    /// The schema of the table watched.
    pub schema: String,
    /// The table watched.
    pub table: String,
    /// Which operations fire it.
    pub operations: Vec<Operation>,
    /// For `Operation::Update`: fire only when one of these columns changed.
    /// Empty means any column. An update that changed nothing never fires; for
    /// what counts as a change, see [`crate::sql::create_trigger_sql`].
    pub update_columns: Vec<String>,
    /// Where the event is delivered. Either this or `webhook_from_env`.
    /// `{{NAME}}` in it stands for the environment variable `NAME`.
    pub webhook: Option<String>,
    /// The name of an environment variable holding the URL, so it need not be
    /// written into a document that is checked in.
    pub webhook_from_env: Option<String>,
    /// Headers sent with every delivery.
    pub headers: Vec<Header>,
    /// How failure is handled.
    pub retry_conf: RetryPolicy,
    /// Whether an administrator may invoke it with a payload of their own, on a
    /// server with
    /// [`EventTriggers::manual_invocation`](crate::EventTriggers::manual_invocation).
    /// With this a trigger needs no operations.
    pub enable_manual: bool,
    /// Changes to the request the webhook is sent, in its body, URL, method and
    /// headers. One that fails is not tried again: the event is `dead`, and
    /// can be redelivered once the template is mended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_transform: Option<RequestTransform>,
    /// What the log of an attempt has of the webhook's answer, in place of the
    /// answer. Evaluated for a 2xx alone. One that fails is a failed attempt,
    /// and **the event is delivered again** if there are retries left, though
    /// the webhook has done its work.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_transform: Option<ResponseTransform>,
}

pub(crate) fn default_schema() -> String {
    "public".to_string()
}

/// A change to a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Operation {
    Insert,
    Update,
    Delete,
}

/// A header sent with a delivery: a value, in which `{{NAME}}` stands for the
/// environment variable `NAME`, or the name of a variable that holds all of it.
/// Either is read when the worker is made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Header {
    pub name: String,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub value_from_env: Option<String>,
}

impl Header {
    /// A header with a value, in which `{{NAME}}` stands for a variable.
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Header {
            name: name.into(),
            value: Some(value.into()),
            value_from_env: None,
        }
    }

    /// A header whose value is in the environment variable `variable`.
    pub fn from_env(name: impl Into<String>, variable: impl Into<String>) -> Self {
        Header {
            name: name.into(),
            value: None,
            value_from_env: Some(variable.into()),
        }
    }
}

/// How many times a delivery is tried again, how long apart, and how long one
/// attempt may take. Hasura's defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RetryPolicy {
    /// Attempts after the first one.
    #[serde(default)]
    pub num_retries: u32,
    /// The least time between two attempts. The next one can be a few seconds
    /// later than this, since due events are found by polling.
    #[serde(default = "default_interval")]
    pub interval_sec: u64,
    #[serde(default = "default_timeout")]
    pub timeout_sec: u64,
}

fn default_interval() -> u64 {
    10
}

fn default_timeout() -> u64 {
    60
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            num_retries: 0,
            interval_sec: default_interval(),
            timeout_sec: default_timeout(),
        }
    }
}

/// Why a trigger was refused.
///
/// No message repeats a webhook URL or a header's value: either may hold a
/// credential, and these end up in logs.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ConfigError {
    #[error(
        "trigger name {0:?} is not valid: it must start with a letter, hold only \
         letters, digits, '_' and '-', and be at most {MAX_NAME_LEN} characters"
    )]
    InvalidName(String),

    #[error("two triggers are named {0:?}")]
    DuplicateName(String),

    /// An empty identifier, or one with a NUL in it, which PostgreSQL has no
    /// way to spell.
    #[error("{what} {value:?} is not a valid identifier")]
    InvalidIdentifier { what: &'static str, value: String },

    #[error("trigger {0:?} has no operations, so it would never fire")]
    NoOperations(String),

    #[error("trigger {0:?} lists update columns but does not fire on update")]
    UpdateColumnsWithoutUpdate(String),

    #[error("trigger {0:?} must have exactly one of webhook and webhook_from_env")]
    WebhookSource(String),

    #[error("the webhook of trigger {trigger:?} is not usable: {reason}")]
    InvalidWebhook { trigger: String, reason: String },

    #[error(
        "header {header:?} of trigger {trigger:?} must have exactly one of value and \
         value_from_env"
    )]
    HeaderSource { trigger: String, header: String },

    #[error("header {header:?} of trigger {trigger:?} is not a valid HTTP header")]
    InvalidHeader { trigger: String, header: String },

    /// A `{{...}}` template in a header's value that cannot be read.
    #[error("the value of header {header:?} of trigger {trigger:?} is not usable: {reason}")]
    HeaderTemplate {
        trigger: String,
        header: String,
        reason: String,
    },

    /// A template of a transform that is not one.
    #[error("the {part} of trigger {trigger:?} is not a usable template: {error}")]
    Template {
        trigger: String,
        /// Which of its templates, by its key in Hasura's metadata.
        part: String,
        /// What is wrong with it, and where in it.
        error: TemplateError,
    },

    /// Anything else in a transform that cannot be used.
    #[error("trigger {trigger:?}: {reason}")]
    InvalidTransform { trigger: String, reason: String },

    #[error("retry_conf of trigger {trigger:?}: {reason}")]
    InvalidRetry { trigger: String, reason: String },

    #[error(
        "trigger {trigger:?} needs the environment variable {variable}, which is not \
         set or is not valid Unicode"
    )]
    MissingVariable { trigger: String, variable: String },

    /// A one-off event asking for a variable the operator did not offer. Whoever
    /// creates one chooses where it goes, and would read the server's own
    /// secrets this way.
    #[error(
        "{trigger:?} may not use the environment variable {variable}; allow it with \
         EventTriggers::scheduled_event_variable"
    )]
    VariableNotAllowed { trigger: String, variable: String },

    /// A cron expression that cannot be read, or that never comes due.
    #[error("the schedule of cron trigger {trigger:?} is not usable: {reason}")]
    InvalidSchedule { trigger: String, reason: String },

    /// A payload or comment PostgreSQL cannot store, or a time it cannot.
    #[error("{what} of {trigger:?} is not usable: {reason}")]
    InvalidContent {
        trigger: String,
        what: &'static str,
        reason: String,
    },

    /// Hasura metadata asking for something this crate does not do.
    #[error("trigger {trigger:?}: {reason}")]
    Unsupported { trigger: String, reason: String },

    #[error("could not set up the HTTP client for webhooks: {0}")]
    HttpClient(String),
}

impl EventTrigger {
    /// A trigger on `public.<table>`, with no headers and no retries.
    pub fn new(
        name: impl Into<String>,
        table: impl Into<String>,
        operations: Vec<Operation>,
        webhook: impl Into<String>,
    ) -> Self {
        EventTrigger {
            name: name.into(),
            schema: default_schema(),
            table: table.into(),
            operations,
            update_columns: Vec::new(),
            webhook: Some(webhook.into()),
            webhook_from_env: None,
            headers: Vec::new(),
            retry_conf: RetryPolicy::default(),
            enable_manual: false,
            request_transform: None,
            response_transform: None,
        }
    }

    /// Check everything that can be checked without reading the environment.
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.validate_capture()?;

        check_endpoint(
            &self.name,
            &self.webhook,
            &self.webhook_from_env,
            &self.headers,
        )?;
        compile(
            &self.name,
            self.request_transform.as_ref(),
            self.response_transform.as_ref(),
        )?;
        check_seconds(
            &self.name,
            ("timeout_sec", self.retry_conf.timeout_sec),
            &[("interval_sec", self.retry_conf.interval_sec)],
        )
    }

    /// The half of [`Self::validate`] the database side depends on. Generating
    /// DDL needs no webhook, and must not fail for want of one.
    pub(crate) fn validate_capture(&self) -> Result<(), ConfigError> {
        self.validate_names()?;
        if self.operations.is_empty() && !self.enable_manual {
            return Err(ConfigError::NoOperations(self.name.clone()));
        }
        if !self.update_columns.is_empty() && !self.operations.contains(&Operation::Update) {
            return Err(ConfigError::UpdateColumnsWithoutUpdate(self.name.clone()));
        }
        for column in &self.update_columns {
            check_identifier("column", column)?;
        }
        Ok(())
    }

    /// What dropping a trigger needs to be right: its name and its table.
    pub(crate) fn validate_names(&self) -> Result<(), ConfigError> {
        let valid = self.name.len() <= MAX_NAME_LEN
            && self.name.starts_with(|c: char| c.is_ascii_alphabetic())
            && self
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if !valid {
            return Err(ConfigError::InvalidName(self.name.clone()));
        }
        check_identifier("schema", &self.schema)?;
        check_identifier("table", &self.table)
    }
}

/// Where deliveries of `trigger` go: one webhook, and headers with one value
/// each. What a variable holds is not looked at, so a URL with a template in it
/// is only known to be one once it is filled in.
pub(crate) fn check_endpoint(
    trigger: &str,
    webhook: &Option<String>,
    webhook_from_env: &Option<String>,
    headers: &[Header],
) -> Result<(), ConfigError> {
    match (webhook, webhook_from_env) {
        (Some(url), None) => {
            let pieces = template::parse(url).map_err(|reason| ConfigError::InvalidWebhook {
                trigger: trigger.to_string(),
                reason: reason.to_string(),
            })?;
            let written_out = pieces
                .iter()
                .all(|piece| matches!(piece, template::Piece::Text(_)));
            if written_out {
                crate::outbound::parse_webhook(trigger, url)?;
            }
        }
        (None, Some(_)) => {}
        _ => return Err(ConfigError::WebhookSource(trigger.to_string())),
    }
    for header in headers {
        if header.value.is_some() == header.value_from_env.is_some() {
            return Err(ConfigError::HeaderSource {
                trigger: trigger.to_string(),
                header: header.name.clone(),
            });
        }
        if let Some(Err(reason)) = header.value.as_deref().map(template::parse) {
            return Err(ConfigError::HeaderTemplate {
                trigger: trigger.to_string(),
                header: header.name.clone(),
                reason: reason.to_string(),
            });
        }
    }
    Ok(())
}

/// The transforms of `trigger`, with their templates parsed.
pub(crate) fn compile(
    trigger: &str,
    request: Option<&RequestTransform>,
    response: Option<&ResponseTransform>,
) -> Result<(Option<Request>, Option<Response>), ConfigError> {
    let refused = |e: Invalid| match e {
        Invalid::Template { part, error } => ConfigError::Template {
            trigger: trigger.to_string(),
            part,
            error,
        },
        other => ConfigError::InvalidTransform {
            trigger: trigger.to_string(),
            reason: other.to_string(),
        },
    };
    let request = request.map(Request::compile).transpose();
    let response = response.map(Response::compile).transpose();
    Ok((request.map_err(refused)?, response.map_err(refused)?))
}

/// The figures of a retry policy, each with the name it is configured by. A
/// timeout of 0 fails every delivery; the others may be 0.
pub(crate) fn check_seconds(
    trigger: &str,
    timeout: (&str, u64),
    others: &[(&str, u64)],
) -> Result<(), ConfigError> {
    let refused = |reason: String| {
        Err(ConfigError::InvalidRetry {
            trigger: trigger.to_string(),
            reason,
        })
    };
    if timeout.1 == 0 {
        return refused(format!("{} is 0, so every delivery would fail", timeout.0));
    }
    for (name, seconds) in std::iter::once(&timeout).chain(others) {
        if *seconds > MAX_SECONDS {
            return refused(format!("{name} must be at most a year"));
        }
    }
    Ok(())
}

pub(crate) fn check_identifier(what: &'static str, value: &str) -> Result<(), ConfigError> {
    if value.is_empty() || value.contains('\0') {
        return Err(ConfigError::InvalidIdentifier {
            what,
            value: value.to_string(),
        });
    }
    Ok(())
}

/// Check each trigger, and that no two share a name.
pub fn validate(triggers: &[EventTrigger]) -> Result<(), ConfigError> {
    let mut seen = HashSet::with_capacity(triggers.len());
    for trigger in triggers {
        trigger.validate()?;
        if !seen.insert(trigger.name.as_str()) {
            return Err(ConfigError::DuplicateName(trigger.name.clone()));
        }
    }
    Ok(())
}

/// Every spelling of a trigger that is read. See the module documentation.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Document {
    pub(crate) name: String,
    pub(crate) schema: Option<String>,
    pub(crate) table: Table,

    // This crate's form.
    pub(crate) operations: Option<Vec<Operation>>,
    pub(crate) update_columns: Option<Vec<String>>,

    // Exported metadata.
    pub(crate) definition: Option<Definition>,

    // `create_event_trigger`, which has the definition's keys beside the rest.
    pub(crate) insert: Option<Changes>,
    pub(crate) update: Option<Changes>,
    pub(crate) delete: Option<Changes>,
    pub(crate) enable_manual: Option<bool>,

    pub(crate) webhook: Option<String>,
    pub(crate) webhook_from_env: Option<String>,
    pub(crate) headers: Option<Vec<Header>>,
    pub(crate) retry_conf: Option<RetryPolicy>,
    pub(crate) request_transform: Option<RequestTransform>,
    pub(crate) response_transform: Option<ResponseTransform>,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum Table {
    Name(String),
    Qualified {
        #[serde(default = "default_schema")]
        schema: String,
        name: String,
    },
}

impl Table {
    pub(crate) fn deserialize_value(value: &serde_json::Value) -> Option<Self> {
        Table::deserialize(value).ok()
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Definition {
    insert: Option<Changes>,
    update: Option<Changes>,
    delete: Option<Changes>,
    enable_manual: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Changes {
    columns: Option<Columns>,
    payload: Option<Columns>,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum Columns {
    Named(Vec<String>),
    /// `"*"`.
    All(String),
}

impl Columns {
    /// Whether it is a list with something in it, or `"*"`.
    fn is_given(columns: &Option<Columns>) -> bool {
        match columns {
            Some(Columns::Named(columns)) => !columns.is_empty(),
            all => Columns::is_all(all),
        }
    }

    fn is_all(columns: &Option<Columns>) -> bool {
        match columns {
            None => true,
            Some(Columns::All(star)) => star == "*",
            Some(Columns::Named(_)) => false,
        }
    }
}

impl TryFrom<Document> for EventTrigger {
    type Error = ConfigError;

    fn try_from(document: Document) -> Result<Self, ConfigError> {
        let trigger = document.name.clone();
        let unsupported = |reason: &str| ConfigError::Unsupported {
            trigger: trigger.clone(),
            reason: reason.to_string(),
        };

        let (schema, table) = match (document.schema, document.table) {
            (schema, Table::Name(table)) => (schema.unwrap_or_else(default_schema), table),
            (None, Table::Qualified { schema, name }) => (schema, name),
            (Some(_), Table::Qualified { .. }) => {
                return Err(unsupported("the table's schema is given twice"))
            }
        };

        let beside = Definition {
            insert: document.insert,
            update: document.update,
            delete: document.delete,
            enable_manual: document.enable_manual,
        };
        let has_beside =
            beside.insert.is_some() || beside.update.is_some() || beside.delete.is_some();
        let definition = match (document.definition, has_beside) {
            (Some(_), true) => {
                return Err(unsupported(
                    "operations are given both in definition and beside it",
                ))
            }
            (Some(definition), false) => Some(definition),
            (None, true) => Some(beside),
            (None, false) => None,
        };

        let enable_manual = definition
            .as_ref()
            .and_then(|definition| definition.enable_manual)
            .or(document.enable_manual)
            .unwrap_or(false);
        let (operations, update_columns) = match definition {
            None => (
                document.operations.unwrap_or_default(),
                document.update_columns.unwrap_or_default(),
            ),
            Some(_) if document.operations.is_some() || document.update_columns.is_some() => {
                return Err(unsupported(
                    "operations are given both as a list and in Hasura's form",
                ))
            }
            Some(definition) => {
                let mut operations = Vec::new();
                let mut update_columns = Vec::new();
                let whole_row = "a payload of selected columns is not supported, only \"*\"";

                // `columns` is what has to change, which says something about
                // an update alone. Hasura 2.50.1 takes a list of them for an
                // insert or a delete too, and sends the whole row all the
                // same: what the payload holds has a key of its own.
                for (operation, changes) in [
                    (Operation::Insert, definition.insert),
                    (Operation::Delete, definition.delete),
                ] {
                    let Some(changes) = changes else { continue };
                    if !Columns::is_all(&changes.payload) {
                        return Err(unsupported(whole_row));
                    }
                    if !Columns::is_given(&changes.columns) {
                        return Err(unsupported("columns must be a list or \"*\""));
                    }
                    operations.push(operation);
                }
                if let Some(changes) = definition.update {
                    if !Columns::is_all(&changes.payload) {
                        return Err(unsupported(whole_row));
                    }
                    match changes.columns {
                        Some(Columns::Named(columns)) if columns.is_empty() => {
                            return Err(unsupported("update lists no columns"))
                        }
                        Some(Columns::Named(columns)) => update_columns = columns,
                        ref all if Columns::is_all(all) => {}
                        _ => return Err(unsupported("columns must be a list or \"*\"")),
                    }
                    operations.push(Operation::Update);
                }
                (operations, update_columns)
            }
        };

        Ok(EventTrigger {
            name: document.name,
            schema,
            table,
            operations,
            update_columns,
            webhook: document.webhook,
            webhook_from_env: document.webhook_from_env,
            headers: document.headers.unwrap_or_default(),
            retry_conf: document.retry_conf.unwrap_or_default(),
            enable_manual,
            request_transform: document.request_transform,
            response_transform: document.response_transform,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    fn trigger(name: &str) -> EventTrigger {
        EventTrigger::new(
            name,
            "orders",
            vec![Operation::Insert],
            "https://example.com/hook",
        )
    }

    fn read(value: serde_json::Value) -> Result<EventTrigger, String> {
        serde_json::from_value(value).map_err(|e| e.to_string())
    }

    #[test]
    fn an_exported_metadata_entry_is_read() {
        let read = read(json!({
            "name": "order_paid",
            // Added by whoever read the entry from under its table.
            "table": {"schema": "shop", "name": "orders"},
            "definition": {
                "enable_manual": true,
                "insert": {"columns": "*"},
                "update": {"columns": ["paid_at", "total"]}
            },
            "retry_conf": {"num_retries": 3, "interval_sec": 15, "timeout_sec": 30},
            "webhook_from_env": "ORDER_HOOK",
            "headers": [
                {"name": "x-source", "value": "shop"},
                {"name": "authorization", "value_from_env": "ORDER_TOKEN"}
            ]
        }))
        .unwrap();

        let mut expected = trigger("order_paid");
        expected.schema = "shop".into();
        expected.operations = vec![Operation::Insert, Operation::Update];
        expected.update_columns = vec!["paid_at".into(), "total".into()];
        expected.webhook = None;
        expected.webhook_from_env = Some("ORDER_HOOK".into());
        expected.headers = vec![
            Header::new("x-source", "shop"),
            Header::from_env("authorization", "ORDER_TOKEN"),
        ];
        expected.retry_conf = RetryPolicy {
            num_retries: 3,
            interval_sec: 15,
            timeout_sec: 30,
        };
        expected.enable_manual = true;
        assert_eq!(read, expected);
        read.validate().unwrap();
    }

    #[test]
    fn create_event_trigger_arguments_are_read() {
        let read = read(json!({
            "name": "gone",
            "table": {"name": "orders"},
            "webhook": "https://example.com/hook",
            "delete": {"columns": "*"},
            "update": {"columns": "*"}
        }))
        .unwrap();
        assert_eq!(read.schema, "public");
        assert_eq!(read.operations, [Operation::Delete, Operation::Update]);
        assert!(read.update_columns.is_empty());
        assert_eq!(read.retry_conf, RetryPolicy::default());
        assert!(!read.enable_manual);
    }

    #[test]
    fn the_flat_form_round_trips() {
        let mut given = trigger("a");
        given.operations = vec![Operation::Update];
        given.update_columns = vec!["x".into()];
        given.headers = vec![Header::new("a", "b")];
        given.enable_manual = true;
        given.request_transform = Some(
            RequestTransform::new()
                .url("{{$base_url}}/a")
                .query("a", "1")
                .remove_body(),
        );
        given.response_transform = Some(ResponseTransform::new().body("$body"));
        assert_eq!(read(serde_json::to_value(&given).unwrap()).unwrap(), given);
    }

    #[test]
    fn metadata_that_cannot_be_honoured_is_refused() {
        let base = json!({"name": "a", "table": "t", "webhook": "https://example.com"});
        for (extra, says) in [
            (json!({"cleanup_config": {}}), "cleanup_config"),
            (
                json!({"request_transform": {"version": 2, "body": "SECRET"}}),
                "body of a transform",
            ),
            (
                json!({"definition": {"insert": {"columns": "*", "payload": ["id"]}}}),
                "payload of selected columns",
            ),
            (
                json!({"definition": {"update": {"columns": "*", "payload": ["id"]}}}),
                "payload of selected columns",
            ),
            (
                json!({"definition": {"update": {"columns": []}}}),
                "no columns",
            ),
            (
                json!({"definition": {}, "operations": ["insert"]}),
                "both as a list",
            ),
        ] {
            let mut document = base.clone();
            document
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let refused = read(document).unwrap_err();
            assert!(refused.contains(says), "{extra}: {refused}");
        }
    }

    #[test]
    fn names_are_checked() {
        for good in ["a", "Order-paid_2", &"a".repeat(42)] {
            trigger(good).validate().unwrap();
        }
        let long = "a".repeat(43);
        for bad in ["", "1a", "_a", "a b", "a\"b", "a'b", "a;b", "é", &long] {
            assert_eq!(
                trigger(bad).validate(),
                Err(ConfigError::InvalidName(bad.into()))
            );
        }
    }

    #[test]
    fn duplicate_names_are_refused() {
        validate(&[trigger("a"), trigger("b")]).unwrap();
        assert_eq!(
            validate(&[trigger("a"), trigger("b"), trigger("a")]),
            Err(ConfigError::DuplicateName("a".into()))
        );
    }

    #[test]
    fn a_trigger_has_exactly_one_webhook() {
        let mut neither = trigger("a");
        neither.webhook = None;
        let mut both = trigger("a");
        both.webhook_from_env = Some("HOOK".into());
        for bad in [neither, both] {
            assert_eq!(bad.validate(), Err(ConfigError::WebhookSource("a".into())));
        }
    }

    #[test]
    fn a_header_has_exactly_one_value() {
        let mut bad = trigger("a");
        bad.headers = vec![Header {
            name: "x".into(),
            value: None,
            value_from_env: None,
        }];
        assert!(matches!(
            bad.validate(),
            Err(ConfigError::HeaderSource { .. })
        ));
    }

    #[test]
    fn templates_are_checked_as_far_as_they_can_be() {
        let mut good = trigger("a");
        good.webhook = Some("{{HOOK}}".into());
        good.headers = vec![Header::new("a", "Bearer {{TOKEN}}")];
        good.validate().unwrap();

        let mut bad = good.clone();
        bad.webhook = Some("https://SECRET/{{HOOK".into());
        let refused = bad.validate().unwrap_err();
        assert!(matches!(refused, ConfigError::InvalidWebhook { .. }));
        assert!(!refused.to_string().contains("SECRET"), "{refused}");

        good.headers = vec![Header::new("a", "SECRET {{TOKEN")];
        let refused = good.validate().unwrap_err();
        assert!(matches!(refused, ConfigError::HeaderTemplate { .. }));
        assert!(!refused.to_string().contains("SECRET"), "{refused}");
    }

    #[test]
    fn a_transform_that_cannot_be_used_is_refused_with_its_place() {
        let mut bad = trigger("a");
        bad.request_transform = Some(RequestTransform::new().body("{\n  \"SECRET\": }"));
        assert_eq!(
            bad.validate().unwrap_err().to_string(),
            "the request_transform.body of trigger \"a\" is not a usable template: \
             line 2, column 13: expected a value and found \"}\""
        );
        for transform in [
            RequestTransform::new().header("content-length", "SECRET"),
            RequestTransform::new().method("CONNECT"),
        ] {
            bad.request_transform = Some(transform);
            let refused = bad.validate().unwrap_err();
            assert!(matches!(refused, ConfigError::InvalidTransform { .. }));
            assert!(!refused.to_string().contains("SECRET"), "{refused}");
        }
        bad.request_transform = None;
        bad.response_transform = Some(ResponseTransform::new().body("{{"));
        assert!(matches!(
            bad.validate(),
            Err(ConfigError::Template { part, .. }) if part == "response_transform.body"
        ));
    }

    #[test]
    fn operations_are_required_and_agree_with_the_columns() {
        let mut bad = trigger("a");
        bad.operations.clear();
        assert_eq!(bad.validate(), Err(ConfigError::NoOperations("a".into())));
        // Fired by hand and by nothing else, as Hasura allows.
        bad.enable_manual = true;
        bad.validate().unwrap();

        let mut bad = trigger("a");
        bad.update_columns = vec!["x".into()];
        assert_eq!(
            bad.validate(),
            Err(ConfigError::UpdateColumnsWithoutUpdate("a".into()))
        );
    }

    #[test]
    fn retry_figures_that_cannot_work_are_refused() {
        for (interval_sec, timeout_sec) in [(1, 0), (u64::MAX, 1), (1, u64::MAX)] {
            let mut bad = trigger("a");
            bad.retry_conf.interval_sec = interval_sec;
            bad.retry_conf.timeout_sec = timeout_sec;
            assert!(matches!(
                bad.validate(),
                Err(ConfigError::InvalidRetry { .. })
            ));
        }
    }
}
