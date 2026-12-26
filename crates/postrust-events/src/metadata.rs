//! Reading the event triggers and cron triggers out of exported Hasura metadata.
//!
//! [`EventTrigger::from_hasura_metadata`] walks the whole document. What it
//! does with something it cannot honour follows one rule: nothing is made
//! weaker without the caller being told.
//!
//! | what is found | what happens |
//! |---|---|
//! | a document that is not metadata, or whose lists are not lists | the load fails |
//! | two event triggers, or two cron triggers, of one name | the load fails |
//! | a setting that changes what is captured or what the webhook receives (a payload of selected columns, a transform of another template engine) | that trigger is left out, and listed in [`HasuraTriggers::skipped`] |
//! | a key that is not known | the same: what it would have changed is not known either |
//! | a template that cannot be parsed | the same |
//! | a transform that names a session variable with `_`, `x-hasura-org_id` | the same: the server keeps it as `x-hasura-org-id`, so the transform would fail and the event be lost |
//! | a trigger on another source | the same |
//! | `cleanup_config` | the trigger is loaded, and the key is listed in [`HasuraTriggers::ignored`] |
//! | a `content_type` in a `request_transform`, other than `application/json` | the same: it has no effect in Hasura either, which sends `application/json` unless `request_headers` says otherwise |
//! | a list of `columns` for an insert or a delete | the same: Hasura sends the whole row, and says what of it is sent with `payload` |
//!
//! `cleanup_config` differs because without it every event is still delivered
//! as it would have been. What changes is that the log is kept longer, which
//! [`EventTriggers::keep_delivered_for`](crate::EventTriggers::keep_delivered_for)
//! settles for all triggers at once.
//!
//! `cron_triggers` are read by the same rules, and a schedule that cannot be read
//! is one more reason to leave a trigger out. One-off scheduled events are not in
//! metadata.
//!
//! `{{NAME}}` in a webhook or a header is kept as it is written, and filled in
//! from the environment by [`EventTriggers::new`](crate::EventTriggers::new) and
//! [`EventTriggers::cron_triggers`](crate::EventTriggers::cron_triggers), which
//! fail where a variable is not set.
//!
//! One trigger that cannot be honoured does not stop the others from loading,
//! since a document has many and they are independent. A caller that would
//! rather have all or nothing asks for it with [`HasuraTriggers::complete`].

use crate::config::{self, ConfigError, Definition, Document, EventTrigger, Table};
use crate::schedule::{self, CronTrigger};
use postrust_webhook_transform::metadata::{self as transforms, Flaw};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use std::fmt;

/// The keys of an entry that are read. `trigger_on_replication` is read only
/// to be refused when it is on.
const KNOWN: [&str; 9] = [
    "name",
    "definition",
    "retry_conf",
    "webhook",
    "webhook_from_env",
    "headers",
    "trigger_on_replication",
    REQUEST,
    RESPONSE,
];

/// The same of an entry of `cron_triggers`.
const KNOWN_CRON: [&str; 11] = [
    "name",
    "webhook",
    "webhook_from_env",
    "schedule",
    "payload",
    "headers",
    "retry_conf",
    "include_in_metadata",
    "comment",
    REQUEST,
    RESPONSE,
];

const REQUEST: &str = "request_transform";
const RESPONSE: &str = "response_transform";

/// Something in a transform that has no effect in Hasura either.
const CONTENT_TYPE: &str = "request_transform.content_type";

/// A key that says nothing about delivery, and so costs no trigger.
const CLEANUP: &str = "cleanup_config";

/// What was made of the event triggers in a metadata document.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
#[must_use = "`skipped` lists triggers whose events would not be delivered"]
pub struct HasuraTriggers {
    /// The triggers that can be honoured in full, in the document's order.
    /// Each has been validated, and no two share a name.
    pub triggers: Vec<EventTrigger>,
    /// The same of the cron triggers, for
    /// [`EventTriggers::cron_triggers`](crate::EventTriggers::cron_triggers).
    pub cron_triggers: Vec<CronTrigger>,
    /// Those left out, of both kinds. Their events are neither captured nor
    /// delivered.
    pub skipped: Vec<SkippedTrigger>,
    /// Settings of loaded triggers that have no effect here and change nothing
    /// about delivery.
    pub ignored: Vec<IgnoredSetting>,
}

impl HasuraTriggers {
    /// The triggers, or an error if any was left out. For a caller that would
    /// rather not start than start with some of them.
    ///
    /// Only the event triggers, so cron triggers in the document are an error
    /// too rather than lost here: use [`Self::complete_all`] where there may be
    /// some.
    pub fn complete(self) -> Result<Vec<EventTrigger>, MetadataError> {
        let (triggers, cron) = self.complete_all()?;
        if cron.is_empty() {
            Ok(triggers)
        } else {
            Err(MetadataError::CronTriggers(
                cron.into_iter().map(|trigger| trigger.name).collect(),
            ))
        }
    }

    /// The event triggers and the cron triggers, or an error if any was left
    /// out.
    pub fn complete_all(self) -> Result<(Vec<EventTrigger>, Vec<CronTrigger>), MetadataError> {
        if self.skipped.is_empty() {
            Ok((self.triggers, self.cron_triggers))
        } else {
            Err(MetadataError::Incomplete(self.skipped))
        }
    }
}

/// What kind of trigger something is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TriggerKind {
    /// Fires on a change to a table.
    Event,
    /// Fires on a schedule.
    Cron,
}

/// A trigger in the metadata that was not loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SkippedTrigger {
    pub kind: TriggerKind,
    /// The source it is under, or `None` in version 2 metadata, which has one
    /// database and does not name it, and for a cron trigger, which has none.
    pub source: Option<String>,
    /// The table it is under, as `schema.table`. Empty for a cron trigger.
    pub table: String,
    /// Its name, or `None` if the entry has none.
    pub name: Option<String>,
    /// Why it was left out.
    pub reason: SkipReason,
}

impl fmt::Display for SkippedTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = self.name.as_deref().unwrap_or("(unnamed)");
        match self.kind {
            TriggerKind::Event => write!(f, "{name} on {}: {}", self.table, self.reason),
            TriggerKind::Cron => write!(f, "cron trigger {name}: {}", self.reason),
        }
    }
}

/// Why a trigger was left out. As in [`ConfigError`], no message repeats a
/// webhook URL or a header's value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SkipReason {
    /// It watches a database this server is not connected to.
    #[error("it is on source {source_name:?}, which is not the PostgreSQL database served here")]
    OtherSource {
        /// The name of the source.
        source_name: String,
    },
    /// It has a setting this crate does not implement.
    #[error("{0} is not supported")]
    Unsupported(String),
    /// A key does not hold what Hasura puts there.
    #[error("{0} is missing or malformed")]
    Malformed(String),
    /// A transform looks for a session variable under a name it does not have
    /// here.
    #[error(
        "{0} names a session variable with \"_\" in it, which is kept with \"-\" here and would \
         not be found: write it with \"-\""
    )]
    SessionVariable(String),
    /// It was read, and is not a trigger this crate can run.
    #[error(transparent)]
    Invalid(#[from] ConfigError),
}

/// A setting that was read past. The trigger it belongs to was loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct IgnoredSetting {
    /// The name of the trigger.
    pub trigger: String,
    /// The key in its entry.
    pub key: String,
}

impl fmt::Display for IgnoredSetting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} of {} has no effect", self.key, self.trigger)
    }
}

/// Why no trigger was loaded.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum MetadataError {
    /// Not metadata, or not in a shape that can be walked. Fatal rather than
    /// read as "no triggers", which an error reply saved to a file would be.
    #[error("this is not Hasura metadata: {0}")]
    Shape(String),
    /// Two triggers cannot be told apart.
    #[error(transparent)]
    Invalid(#[from] ConfigError),
    /// From [`HasuraTriggers::complete`].
    #[error("triggers that cannot be loaded: {}", list_of(.0))]
    Incomplete(Vec<SkippedTrigger>),
    /// From [`HasuraTriggers::complete`], with their names.
    #[error("the metadata has cron triggers, which only `complete_all` returns: {}", .0.join(", "))]
    CronTriggers(Vec<String>),
}

fn list_of(skipped: &[SkippedTrigger]) -> String {
    let each: Vec<String> = skipped.iter().map(ToString::to_string).collect();
    each.join("; ")
}

impl EventTrigger {
    /// The event triggers in exported Hasura metadata, each with the schema
    /// and table of the entry it sits under, and the cron triggers.
    ///
    /// Reads version 3 (`sources[].tables[].event_triggers[]`), versions 1 and
    /// 2 (`tables[]` at the top level), and either inside the
    /// `{"metadata": ...}` that `export_metadata` answers with.
    ///
    /// Of a version 3 document's sources one is loaded: the PostgreSQL source
    /// named `default`, or, where none is, the only PostgreSQL source there is.
    /// Triggers on any other are skipped, since this server is connected to
    /// one database.
    ///
    /// Look at [`HasuraTriggers::skipped`]: a trigger listed there delivers
    /// nothing. The [module documentation](crate::metadata) says what is
    /// skipped, what is ignored and what fails the load. The environment is
    /// not read here, so a variable that is not set is found by
    /// [`EventTriggers::new`](crate::EventTriggers::new).
    ///
    /// ```
    /// use postrust_events::EventTrigger;
    ///
    /// let metadata = serde_json::json!({
    ///     "version": 3,
    ///     "sources": [{"name": "default", "kind": "postgres", "tables": [{
    ///         "table": {"schema": "shop", "name": "orders"},
    ///         "event_triggers": [{
    ///             "name": "order_placed",
    ///             "definition": {"insert": {"columns": "*"}},
    ///             "retry_conf": {"num_retries": 3, "interval_sec": 10, "timeout_sec": 60},
    ///             "webhook_from_env": "ORDER_HOOK"
    ///         }]
    ///     }]}]
    /// });
    /// let read = EventTrigger::from_hasura_metadata(&metadata)?;
    /// for skipped in &read.skipped {
    ///     eprintln!("not loaded: {skipped}");
    /// }
    /// assert_eq!(read.triggers[0].schema, "shop");
    /// # Ok::<(), postrust_events::MetadataError>(())
    /// ```
    pub fn from_hasura_metadata(metadata: &Value) -> Result<HasuraTriggers, MetadataError> {
        let metadata = metadata.get("metadata").unwrap_or(metadata);
        let map = metadata
            .as_object()
            .ok_or_else(|| shape("it is not an object"))?;
        match map.get("version") {
            Some(version) if !matches!(version.as_u64(), Some(1..=3)) => {
                return Err(shape("its version is not 1, 2 or 3"));
            }
            None if !map.contains_key("sources") && !map.contains_key("tables") => {
                return Err(shape("it has no version, sources or tables"));
            }
            _ => {}
        }

        let sources = objects(map, "sources")?;
        let tables = objects(map, "tables")?;
        if !sources.is_empty() && !tables.is_empty() {
            return Err(shape("it has tables both at the top level and in sources"));
        }

        let mut read = HasuraTriggers {
            triggers: Vec::new(),
            cron_triggers: Vec::new(),
            skipped: Vec::new(),
            ignored: Vec::new(),
        };
        read.tables(None, true, &tables)?;
        let served = served_source(&sources);
        for (at, source) in sources.iter().enumerate() {
            let name = source.get("name").and_then(Value::as_str).unwrap_or("?");
            read.tables(Some(name), served == Some(at), &objects(source, "tables")?)?;
        }

        for entry in objects(map, "cron_triggers")? {
            match read_cron(entry) {
                Ok(trigger) => {
                    read.note_content_type(&trigger.name, entry);
                    read.cron_triggers.push(trigger);
                }
                Err(reason) => read.skipped.push(SkippedTrigger {
                    kind: TriggerKind::Cron,
                    source: None,
                    table: String::new(),
                    name: name_of(entry),
                    reason,
                }),
            }
        }

        config::validate(&read.triggers)?;
        schedule::validate(&read.cron_triggers)?;
        Ok(read)
    }
}

/// Which of `sources` is the database this server is connected to.
fn served_source(sources: &[&Map<String, Value>]) -> Option<usize> {
    let postgres: Vec<usize> = (0..sources.len())
        .filter(|&at| match sources[at].get("kind") {
            // Hasura leaves it out of a document older than the other kinds.
            None => true,
            Some(kind) => kind == "postgres",
        })
        .collect();
    let named = postgres.iter().find(|&&at| {
        sources[at]
            .get("name")
            .is_some_and(|name| name == "default")
    });
    match (named, postgres.as_slice()) {
        (Some(&at), _) => Some(at),
        (None, &[only]) => Some(only),
        // Several, and nothing says which.
        _ => None,
    }
}

impl HasuraTriggers {
    fn tables(
        &mut self,
        source: Option<&str>,
        served: bool,
        tables: &[&Map<String, Value>],
    ) -> Result<(), MetadataError> {
        for entry in tables {
            let triggers = objects(entry, "event_triggers")?;
            if triggers.is_empty() {
                continue;
            }
            let table = entry.get("table");
            if !served {
                // Named as well as it can be: another kind of source spells
                // its tables another way.
                let table = table.map_or("?".to_string(), |table| {
                    qualified(table).map_or_else(|| table.to_string(), |(s, t)| format!("{s}.{t}"))
                });
                self.skipped
                    .extend(triggers.iter().map(|entry| SkippedTrigger {
                        kind: TriggerKind::Event,
                        source: source.map(str::to_string),
                        table: table.clone(),
                        name: name_of(entry),
                        reason: SkipReason::OtherSource {
                            source_name: source.unwrap_or("?").to_string(),
                        },
                    }));
                continue;
            }

            let (schema, table) = table
                .and_then(qualified)
                .ok_or_else(|| shape("a table with event triggers does not say which it is"))?;
            for entry in triggers {
                match read(entry, &schema, &table) {
                    Ok(trigger) => {
                        if entry.get(CLEANUP).is_some_and(|value| !value.is_null()) {
                            self.ignored.push(IgnoredSetting {
                                trigger: trigger.name.clone(),
                                key: CLEANUP.to_string(),
                            });
                        }
                        self.note_content_type(&trigger.name, entry);
                        self.note_columns(&trigger.name, entry);
                        self.triggers.push(trigger);
                    }
                    Err(reason) => self.skipped.push(SkippedTrigger {
                        kind: TriggerKind::Event,
                        source: source.map(str::to_string),
                        table: format!("{schema}.{table}"),
                        name: name_of(entry),
                        reason,
                    }),
                }
            }
        }
        Ok(())
    }

    /// A list of columns that reads as if the webhook received those alone.
    fn note_columns(&mut self, trigger: &str, entry: &Map<String, Value>) {
        for operation in ["insert", "delete"] {
            let columns = entry
                .get("definition")
                .and_then(|definition| definition.get(operation)?.get("columns"));
            if columns.is_some_and(Value::is_array) {
                self.ignored.push(IgnoredSetting {
                    trigger: trigger.to_string(),
                    key: format!("definition.{operation}.columns"),
                });
            }
        }
    }

    fn note_content_type(&mut self, trigger: &str, entry: &Map<String, Value>) {
        let transform = entry.get(REQUEST).and_then(Value::as_object);
        if transform.is_some_and(transforms::has_idle_content_type) {
            self.ignored.push(IgnoredSetting {
                trigger: trigger.to_string(),
                key: CONTENT_TYPE.to_string(),
            });
        }
    }
}

/// Whether any text in `value` has the name of a session variable with a `_`
/// in it. Hasura keeps a name as it was sent, and the server here keeps
/// `x-hasura-org_id` as `x-hasura-org-id`.
fn names_with_underscore(value: &Value) -> bool {
    match value {
        Value::String(text) => text.split("x-hasura-").skip(1).any(|after| {
            after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                .any(|c| c == '_')
        }),
        Value::Array(items) => items.iter().any(names_with_underscore),
        Value::Object(fields) => fields.values().any(names_with_underscore),
        _ => false,
    }
}

/// The transform under `key`, read by `read`.
fn transform<T>(
    entry: &Map<String, Value>,
    key: &str,
    read: impl Fn(&transforms::Object, &str) -> Result<T, transforms::Refusal>,
) -> Result<Option<T>, SkipReason> {
    if entry.get(key).is_some_and(names_with_underscore) {
        return Err(SkipReason::SessionVariable(key.to_string()));
    }
    transforms::object(entry, "", key)
        .and_then(|of| of.map(|of| read(of, &format!("{key}."))).transpose())
        .map_err(|(key, flaw)| match flaw {
            Flaw::Unsupported => SkipReason::Unsupported(key),
            Flaw::Malformed => SkipReason::Malformed(key),
        })
}

/// One entry of `event_triggers`, in full or not at all.
fn read(entry: &Map<String, Value>, schema: &str, table: &str) -> Result<EventTrigger, SkipReason> {
    known(entry, |key| KNOWN.contains(&key) || key == CLEANUP)?;
    match entry.get("trigger_on_replication") {
        None | Some(Value::Null | Value::Bool(false)) => {}
        // A capture trigger does not fire for a row that replication wrote.
        _ => return Err(SkipReason::Unsupported("trigger_on_replication".into())),
    }

    // Checked key by key because the types read past one they do not know.
    only(
        entry.get("retry_conf"),
        "retry_conf",
        &["num_retries", "interval_sec", "timeout_sec"],
    )?;
    check_headers(entry)?;

    let trigger = EventTrigger::try_from(Document {
        name: field(entry, "name")?.ok_or_else(|| SkipReason::Malformed("name".into()))?,
        schema: Some(schema.to_string()),
        table: Table::Name(table.to_string()),
        operations: None,
        update_columns: None,
        definition: Some(
            field::<Definition>(entry, "definition")?
                .ok_or_else(|| SkipReason::Malformed("definition".into()))?,
        ),
        insert: None,
        update: None,
        delete: None,
        enable_manual: None,
        webhook: field(entry, "webhook")?,
        webhook_from_env: field(entry, "webhook_from_env")?,
        headers: field(entry, "headers")?,
        retry_conf: field(entry, "retry_conf")?,
        request_transform: transform(entry, REQUEST, transforms::request_transform)?,
        response_transform: transform(entry, RESPONSE, transforms::response_transform)?,
    })?;
    trigger.validate()?;
    Ok(trigger)
}

/// One entry of `cron_triggers`, in full or not at all.
fn read_cron(entry: &Map<String, Value>) -> Result<CronTrigger, SkipReason> {
    known(entry, |key| KNOWN_CRON.contains(&key))?;
    only(
        entry.get("retry_conf"),
        "retry_conf",
        &[
            "num_retries",
            "retry_interval_seconds",
            "timeout_seconds",
            "tolerance_seconds",
        ],
    )?;
    check_headers(entry)?;

    let required = |key: &str| {
        field::<String>(entry, key)?.ok_or_else(|| SkipReason::Malformed(key.to_string()))
    };
    let mut trigger = CronTrigger::new(required("name")?, required("schedule")?, "");
    trigger.webhook = field(entry, "webhook")?;
    trigger.webhook_from_env = field(entry, "webhook_from_env")?;
    // As it is, nulls in it included: it is the webhook's and not ours.
    trigger.payload = entry
        .get("payload")
        .filter(|payload| !payload.is_null())
        .cloned();
    trigger.headers = field(entry, "headers")?.unwrap_or_default();
    trigger.retry_conf = field(entry, "retry_conf")?.unwrap_or_default();
    trigger.include_in_metadata = field(entry, "include_in_metadata")?.unwrap_or(true);
    trigger.comment = field(entry, "comment")?;
    trigger.request_transform = transform(entry, REQUEST, transforms::request_transform)?;
    trigger.response_transform = transform(entry, RESPONSE, transforms::response_transform)?;
    trigger.validate()?;
    Ok(trigger)
}

/// Refuse a key of `entry` that is not `known`. A null is how an export may
/// write a setting that was never given.
fn known(entry: &Map<String, Value>, known: impl Fn(&str) -> bool) -> Result<(), SkipReason> {
    match entry
        .iter()
        .find(|(key, value)| !value.is_null() && !known(key))
    {
        Some((key, _)) => Err(SkipReason::Unsupported(key.clone())),
        None => Ok(()),
    }
}

/// Refuse a header with a key or a value this crate would misread.
fn check_headers(entry: &Map<String, Value>) -> Result<(), SkipReason> {
    for header in entry
        .get("headers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        only(
            Some(header),
            "headers",
            &["name", "value", "value_from_env"],
        )?;
    }
    Ok(())
}

/// Refuse a key of `value` that is not in `known`.
fn only(value: Option<&Value>, within: &str, known: &[&str]) -> Result<(), SkipReason> {
    let unknown = value
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .find(|(key, value)| !value.is_null() && !known.contains(&key.as_str()));
    match unknown {
        Some((key, _)) => Err(SkipReason::Unsupported(format!("{within}.{key}"))),
        None => Ok(()),
    }
}

/// `entry[key]` as a `T`. The error names the key and leaves out what serde
/// says, which quotes the value: a header's or a URL, here.
fn field<T: DeserializeOwned>(
    entry: &Map<String, Value>,
    key: &str,
) -> Result<Option<T>, SkipReason> {
    let value = match entry.get(key) {
        None | Some(Value::Null) => return Ok(None),
        // A null within reads as absent too.
        Some(Value::Object(map)) => Value::Object(
            map.iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        ),
        Some(value) => value.clone(),
    };
    serde_json::from_value(value)
        .map(Some)
        .map_err(|_| SkipReason::Malformed(key.to_string()))
}

/// The list of objects under `key`, empty when there is none. Anything else
/// there is an error: skipped, it could be hiding triggers.
fn objects<'a>(
    of: &'a Map<String, Value>,
    key: &str,
) -> Result<Vec<&'a Map<String, Value>>, MetadataError> {
    let list = match of.get(key) {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(list)) => list,
        Some(_) => return Err(shape(&format!("{key} is not a list"))),
    };
    list.iter()
        .map(|entry| {
            entry
                .as_object()
                .ok_or_else(|| shape(&format!("an entry of {key} is not an object")))
        })
        .collect()
}

/// A table's schema and name. Version 2 may write a name alone, for one in
/// `public`.
fn qualified(table: &Value) -> Option<(String, String)> {
    match Table::deserialize_value(table)? {
        Table::Name(name) => Some((config::default_schema(), name)),
        Table::Qualified { schema, name } => Some((schema, name)),
    }
}

fn name_of(entry: &Map<String, Value>) -> Option<String> {
    entry
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn shape(message: &str) -> MetadataError {
    MetadataError::Shape(message.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Operation;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    fn entry(name: &str) -> Value {
        json!({
            "name": name,
            "definition": {"enable_manual": false, "insert": {"columns": "*"}},
            "retry_conf": {"num_retries": 2, "interval_sec": 10, "timeout_sec": 60},
            "webhook": "https://example.com/hook"
        })
    }

    fn with(name: &str, extra: Value) -> Value {
        let mut entry = entry(name);
        entry
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        entry
    }

    fn table(name: &str, triggers: Vec<Value>) -> Value {
        json!({"table": {"schema": "shop", "name": name}, "event_triggers": triggers})
    }

    fn source(name: &str, kind: &str, triggers: Vec<Value>) -> Value {
        json!({"name": name, "kind": kind, "tables": [table("orders", triggers)]})
    }

    fn v3(sources: Vec<Value>) -> Value {
        json!({"version": 3, "sources": sources})
    }

    fn load(metadata: Value) -> HasuraTriggers {
        EventTrigger::from_hasura_metadata(&metadata).unwrap()
    }

    fn names(read: &HasuraTriggers) -> Vec<&str> {
        read.triggers.iter().map(|t| t.name.as_str()).collect()
    }

    #[test]
    fn version_3_is_walked_with_and_without_its_wrapper() {
        let metadata = v3(vec![json!({
            "name": "default",
            "kind": "postgres",
            "tables": [
                {"table": {"schema": "public", "name": "quiet"}},
                table("orders", vec![entry("a"), entry("b")]),
                table("Line items", vec![entry("c")]),
            ],
        })]);
        let read = load(metadata.clone());
        assert_eq!(names(&read), ["a", "b", "c"]);
        assert_eq!(read.triggers[0].schema, "shop");
        assert_eq!(read.triggers[0].table, "orders");
        assert_eq!(read.triggers[0].operations, [Operation::Insert]);
        assert_eq!(read.triggers[0].retry_conf.num_retries, 2);
        assert_eq!(read.triggers[2].table, "Line items");
        assert_eq!((read.skipped.len(), read.ignored.len()), (0, 0));

        assert_eq!(
            load(json!({"resource_version": 7, "metadata": metadata})),
            read
        );
        assert_eq!(read.complete().unwrap().len(), 3);
    }

    #[test]
    fn version_2_is_walked() {
        let read = load(json!({"version": 2, "tables": [
            {"table": "orders", "event_triggers": [entry("a")]},
            table("orders", vec![entry("b")]),
        ]}));
        assert_eq!(names(&read), ["a", "b"]);
        assert_eq!(read.triggers[0].schema, "public");
        assert_eq!(read.triggers[1].schema, "shop");
    }

    #[test]
    fn other_sources_are_reported_and_not_loaded() {
        let read = load(v3(vec![
            source("reports", "postgres", vec![entry("a")]),
            source("default", "postgres", vec![entry("b")]),
            source("legacy", "mssql", vec![entry("c")]),
        ]));
        assert_eq!(names(&read), ["b"]);
        let skipped: Vec<_> = read
            .skipped
            .iter()
            .map(|s| (s.source.as_deref(), s.name.as_deref(), s.table.as_str()))
            .collect();
        assert_eq!(
            skipped,
            [
                (Some("reports"), Some("a"), "shop.orders"),
                (Some("legacy"), Some("c"), "shop.orders")
            ]
        );
        assert!(matches!(
            &read.skipped[1].reason,
            SkipReason::OtherSource { source_name } if source_name == "legacy"
        ));
    }

    #[test]
    fn a_lone_postgres_source_is_the_database_whatever_its_name() {
        let read = load(v3(vec![
            source("default", "mssql", vec![entry("a")]),
            source("main", "postgres", vec![entry("b")]),
        ]));
        assert_eq!(names(&read), ["b"]);
        // With two, and neither the default, nothing says which it is.
        let read = load(v3(vec![
            source("one", "postgres", vec![entry("a")]),
            source("two", "postgres", vec![entry("b")]),
        ]));
        assert_eq!((read.triggers.len(), read.skipped.len()), (0, 2));
    }

    #[test]
    fn what_cannot_be_honoured_is_skipped_with_the_reason() {
        for (extra, says) in [
            (
                json!({"request_transform": {"version": 2, "body": "SECRET"}}),
                "request_transform.body is missing or malformed",
            ),
            (
                json!({"request_transform": {"template_engine": "SECRET"}}),
                "request_transform.template_engine is not supported",
            ),
            (
                json!({"request_transform": {"url": "SECRET{{"}}),
                "request_transform.url of trigger",
            ),
            (
                json!({"response_transform": {"url": "SECRET"}}),
                "response_transform.url is not supported",
            ),
            (
                json!({"response_transform": "SECRET"}),
                "response_transform",
            ),
            (json!({"new_in_v9": 1}), "new_in_v9"),
            (
                json!({"trigger_on_replication": true}),
                "trigger_on_replication",
            ),
            (
                json!({"retry_conf": {"tolerance_seconds": 1}}),
                "retry_conf.tolerance_seconds",
            ),
            (json!({"retry_conf": {"num_retries": -1}}), "retry_conf"),
            (
                json!({"retry_conf": {"timeout_sec": 0}}),
                "timeout_sec is 0",
            ),
            (
                json!({"definition": {"insert": {"columns": "*", "payload": ["id"]}}}),
                "selected columns",
            ),
            (
                json!({"definition": {"delete": {"columns": ["id"], "payload": ["id"]}}}),
                "selected columns",
            ),
            (
                json!({"definition": {"insert": {"columns": []}}}),
                "columns must be",
            ),
            (
                json!({"request_transform": {"version": 2, "query_params":
                    {"a": "{{$session_variables['x-hasura-org_id']}}"}}}),
                "request_transform names a session variable with \"_\"",
            ),
            (
                json!({"definition": {"insert": {"columns": "*", "x": 1}}}),
                "definition",
            ),
            (json!({"definition": null}), "definition"),
            (json!({"definition": {}}), "no operations"),
            (json!({"name": "not valid"}), "not valid"),
            (json!({"webhook": "{{SECRET/hook"}), "never closed"),
            (json!({"webhook": null}), "exactly one of webhook"),
            (
                json!({"headers": [{"name": "a", "value": "x {{SECRET"}]}),
                "never closed",
            ),
            (
                json!({"headers": [{"name": "a", "value": "SECRET", "z": 1}]}),
                "headers.z",
            ),
            (json!({"headers": "SECRET"}), "headers"),
            (
                json!({"headers": [{"name": "a", "value": ["SECRET"]}]}),
                "headers",
            ),
        ] {
            let read = load(v3(vec![source(
                "default",
                "postgres",
                vec![with("bad", extra.clone()), entry("good")],
            )]));
            assert_eq!(names(&read), ["good"], "{extra}");
            assert_eq!(read.skipped.len(), 1, "{extra}");
            let reason = read.skipped[0].to_string();
            assert!(reason.contains(says), "{extra}: {reason}");
            assert!(!reason.contains("SECRET"), "{reason}");
            let refused = read.complete().unwrap_err().to_string();
            assert!(refused.contains(&reason), "{refused}");
        }
    }

    /// Whether the variables are there is for the plugin to find.
    #[test]
    fn templates_are_kept_as_written() {
        let templated = json!({
            "webhook": "{{HOOKS}}/a",
            "headers": [{"name": "authorization", "value": "Bearer {{TOKEN}}"}]
        });
        let mut metadata = v3(vec![source(
            "default",
            "postgres",
            vec![with("a", templated.clone())],
        )]);
        metadata["cron_triggers"] = json!([cron(templated)]);
        let read = load(metadata);
        assert_eq!(read.skipped, []);
        let headers = [config::Header::new("authorization", "Bearer {{TOKEN}}")];
        let (event, cron) = (&read.triggers[0], &read.cron_triggers[0]);
        for (webhook, found) in [
            (&event.webhook, &event.headers),
            (&cron.webhook, &cron.headers),
        ] {
            assert_eq!(webhook.as_deref(), Some("{{HOOKS}}/a"));
            assert_eq!(found, &headers);
        }
    }

    #[test]
    fn a_trigger_may_be_fired_by_hand_only() {
        let read = load(v3(vec![source(
            "default",
            "postgres",
            vec![with("a", json!({"definition": {"enable_manual": true}}))],
        )]));
        assert_eq!(read.skipped, []);
        assert!(read.triggers[0].enable_manual);
        assert_eq!(read.triggers[0].operations, []);
    }

    /// As 2.50.1 does it: the row is sent whole, whatever the list.
    #[test]
    fn columns_of_an_insert_or_a_delete_are_read_past_and_reported() {
        let read = load(v3(vec![source(
            "default",
            "postgres",
            vec![with(
                "a",
                json!({"definition": {
                    "insert": {"columns": ["id"]},
                    "delete": {"columns": ["id"], "payload": "*"},
                    "update": {"columns": ["id"]}
                }}),
            )],
        )]));
        assert_eq!(read.skipped, []);
        assert_eq!(
            read.triggers[0].operations,
            [Operation::Insert, Operation::Delete, Operation::Update]
        );
        assert_eq!(read.triggers[0].update_columns, ["id"]);
        let ignored: Vec<&str> = read.ignored.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(
            ignored,
            ["definition.insert.columns", "definition.delete.columns"]
        );
    }

    #[test]
    fn a_session_variable_is_looked_for_under_the_name_it_has_here() {
        for (text, is_found) in [
            ("{{$session_variables['x-hasura-org_id']}}", true),
            ("a_b x-hasura-org-id c_d", false),
            ("x-hasura-a x-hasura-b_c", true),
            ("no_name", false),
        ] {
            assert_eq!(
                names_with_underscore(&json!({"a": [text]})),
                is_found,
                "{text}"
            );
        }
    }

    #[test]
    fn a_cleanup_setting_is_reported_and_costs_no_trigger() {
        let read = load(v3(vec![source(
            "default",
            "postgres",
            vec![with(
                "a",
                json!({
                    "cleanup_config": {"schedule": "0 0 * * *", "clear_older_than": 168},
                    "trigger_on_replication": false
                }),
            )],
        )]));
        assert_eq!(names(&read), ["a"]);
        assert_eq!(
            read.ignored,
            [IgnoredSetting {
                trigger: "a".into(),
                key: "cleanup_config".into()
            }]
        );
    }

    #[test]
    fn transforms_are_read_for_both_kinds() {
        use crate::{RequestTransform, ResponseTransform};
        let given = json!({
            // Version 1, whose body is a template and no object.
            "request_transform": {
                "template_engine": "Kriti",
                "method": "PUT",
                "url": "{{$base_url}}/a",
                "body": "{{$body}}",
                "content_type": "application/x-www-form-urlencoded"
            },
            "response_transform": {
                "version": 2,
                "body": {"action": "transform", "template": "{{$body.id}}"}
            }
        });
        let mut metadata = v3(vec![source(
            "default",
            "postgres",
            vec![with("a", given.clone())],
        )]);
        metadata["cron_triggers"] = json!([cron(given)]);
        let read = load(metadata);
        assert_eq!(read.skipped, []);
        let request = RequestTransform::new()
            .method("PUT")
            .url("{{$base_url}}/a")
            .body("{{$body}}");
        let response = ResponseTransform::new().body("{{$body.id}}");
        let (event, cron) = (&read.triggers[0], &read.cron_triggers[0]);
        assert_eq!(event.request_transform.as_ref(), Some(&request));
        assert_eq!(cron.request_transform.as_ref(), Some(&request));
        assert_eq!(event.response_transform.as_ref(), Some(&response));
        assert_eq!(cron.response_transform.as_ref(), Some(&response));
        let ignored: Vec<String> = read.ignored.iter().map(ToString::to_string).collect();
        assert_eq!(
            ignored,
            [
                "request_transform.content_type of a has no effect",
                "request_transform.content_type of eod reports has no effect"
            ]
        );
    }

    #[test]
    fn nulls_read_as_absent() {
        let read = load(v3(vec![source(
            "default",
            "postgres",
            vec![with(
                "a",
                json!({
                    "headers": null, "webhook_from_env": null, "request_transform": null,
                    "cleanup_config": null,
                    "retry_conf": {"num_retries": 1, "interval_sec": 5, "timeout_sec": null}
                }),
            )],
        )]));
        assert_eq!(names(&read), ["a"]);
        assert_eq!(read.triggers[0].retry_conf.timeout_sec, 60);
        assert_eq!(read.ignored, []);
    }

    #[test]
    fn what_is_not_metadata_fails() {
        for bad in [
            json!([]),
            json!({"error": "access denied", "code": "access-denied"}),
            json!({"version": 4, "sources": []}),
            json!({"version": 3, "sources": {}}),
            json!({"version": 3, "sources": ["default"]}),
            json!({"version": 3, "sources": [{"name": "default", "tables": {}}]}),
            json!({"version": 2, "tables": [{"table": "a", "event_triggers": {}}]}),
            json!({"version": 2, "tables": [{"table": "a", "event_triggers": ["b"]}]}),
            json!({"version": 2, "tables": [{"event_triggers": [entry("a")]}]}),
            json!({"sources": [{"name": "default"}], "tables": [{"table": "a"}]}),
        ] {
            assert!(
                matches!(
                    EventTrigger::from_hasura_metadata(&bad),
                    Err(MetadataError::Shape(_))
                ),
                "{bad}"
            );
        }
        // Metadata, with nothing in it.
        assert!(load(v3(vec![])).triggers.is_empty());
    }

    #[test]
    fn one_name_twice_fails() {
        let metadata = v3(vec![source(
            "default",
            "postgres",
            vec![entry("a"), entry("a")],
        )]);
        assert_eq!(
            EventTrigger::from_hasura_metadata(&metadata),
            Err(MetadataError::Invalid(ConfigError::DuplicateName(
                "a".into()
            )))
        );
    }

    fn cron(extra: Value) -> Value {
        let mut entry = json!({
            "name": "eod reports",
            "webhook": "https://example.com/eod",
            "schedule": "0 22 * * 1-5",
            "include_in_metadata": true
        });
        entry
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        entry
    }

    #[test]
    fn cron_triggers_are_read() {
        let read = load(json!({"version": 3, "sources": [], "cron_triggers": [
            cron(json!({})),
            cron(json!({
                "name": "b",
                "payload": {"a": null},
                "headers": [{"name": "x", "value_from_env": "TOKEN"}],
                "retry_conf": {
                    "num_retries": 3, "timeout_seconds": 120,
                    "tolerance_seconds": 21675, "retry_interval_seconds": 12
                },
                "comment": "This is a comment",
                "request_transform": null
            })),
        ]}));
        assert_eq!(read.skipped, []);
        let mut full = CronTrigger::new("b", "0 22 * * 1-5", "https://example.com/eod");
        full.payload = Some(json!({"a": null}));
        full.headers = vec![config::Header::from_env("x", "TOKEN")];
        full.retry_conf.num_retries = 3;
        full.retry_conf.timeout_seconds = 120;
        full.retry_conf.tolerance_seconds = 21675;
        full.retry_conf.retry_interval_seconds = 12;
        full.comment = Some("This is a comment".into());
        let expected = [
            CronTrigger::new("eod reports", "0 22 * * 1-5", "https://example.com/eod"),
            full,
        ];
        assert_eq!(read.cron_triggers, expected);

        // Neither way of asking for everything loses them quietly.
        assert_eq!(
            read.clone().complete(),
            Err(MetadataError::CronTriggers(vec![
                "eod reports".into(),
                "b".into()
            ]))
        );
        assert_eq!(read.complete_all().unwrap().1, expected);
    }

    #[test]
    fn a_cron_trigger_that_cannot_be_honoured_is_skipped_with_the_reason() {
        for (extra, says) in [
            (
                json!({"request_transform": {"a": 1}}),
                "request_transform.a is not supported",
            ),
            (
                json!({"response_transform": {"body": "{{SECRET"}}),
                "response_transform.body of trigger",
            ),
            (json!({"new_in_v9": 1}), "new_in_v9"),
            (json!({"webhook": "{{SECRET/eod"}), "never closed"),
            (json!({"webhook": {"from_env": "SECRET"}}), "webhook"),
            (json!({"webhook": null}), "exactly one of webhook"),
            (json!({"schedule": "0 0 30 2 *"}), "never comes due"),
            (json!({"schedule": "0 * * * * *"}), "6 fields"),
            (json!({"schedule": null}), "schedule"),
            (json!({"name": null}), "name"),
            (
                json!({"retry_conf": {"interval_sec": 1}}),
                "retry_conf.interval_sec",
            ),
            (json!({"retry_conf": {"num_retries": -1}}), "retry_conf"),
            (
                json!({"retry_conf": {"timeout_seconds": 0}}),
                "timeout_seconds is 0",
            ),
            (
                json!({"headers": [{"name": "a", "value": "{{SECRET"}]}),
                "never closed",
            ),
            (
                json!({"headers": [{"name": "a", "value": "SECRET", "z": 1}]}),
                "headers.z",
            ),
        ] {
            let read = load(json!({"version": 3, "sources": [], "cron_triggers": [
                cron(extra.clone()), cron(json!({"name": "good"}))
            ]}));
            assert_eq!(read.cron_triggers.len(), 1, "{extra}");
            assert_eq!(read.skipped.len(), 1, "{extra}");
            assert_eq!(read.skipped[0].kind, TriggerKind::Cron);
            let reason = read.skipped[0].to_string();
            assert!(reason.contains(says), "{extra}: {reason}");
            assert!(!reason.contains("SECRET"), "{reason}");
            assert!(read.complete_all().is_err());
        }
    }

    #[test]
    fn cron_triggers_that_cannot_be_walked_or_told_apart_fail() {
        for bad in [json!({}), json!(["a"])] {
            let metadata = json!({"version": 3, "sources": [], "cron_triggers": bad});
            assert!(matches!(
                EventTrigger::from_hasura_metadata(&metadata),
                Err(MetadataError::Shape(_))
            ));
        }
        let twice = json!({"version": 3, "sources": [],
                           "cron_triggers": [cron(json!({})), cron(json!({}))]});
        assert_eq!(
            EventTrigger::from_hasura_metadata(&twice),
            Err(MetadataError::Invalid(ConfigError::DuplicateName(
                "eod reports".into()
            )))
        );
        // One of each kind may share a name, as in Hasura.
        let mut both = v3(vec![source("default", "postgres", vec![entry("a")])]);
        both["cron_triggers"] = json!([cron(json!({"name": "a"}))]);
        let read = load(both);
        assert_eq!((read.triggers.len(), read.cron_triggers.len()), (1, 1));
    }
}
