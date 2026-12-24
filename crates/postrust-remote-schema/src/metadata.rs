//! Reading remote schemas out of exported Hasura metadata.
//!
//! [`RemoteSchema::from_hasura_metadata`] reads the `remote_schemas` section.
//! What it does with something this crate does not have follows one rule. If
//! passing over it could give a caller more than Hasura would, or give a
//! client an answer that is wrong, nothing is loaded and the error names each
//! remote and the key. If all it could do is give less, the remote is loaded
//! and the key is listed in [`HasuraRemoteSchemas::ignored`].
//!
//! | what is found | what happens |
//! |---|---|
//! | `type_names.mapping`, `field_names` | refused: names would not be those clients use |
//! | a `{{...}}` template in the URL or a header | refused: it would be sent as it is |
//! | a key that is not known | refused: what it would have changed is not known either |
//! | `remote_relationships` of a remote | ignored: the fields are not there |
//!
//! Hasura sends the caller's session variables to every remote, so each one
//! read here has [`RemoteSchema::send_session_variables`] on, and
//! [`RemoteSchema::forward_client_headers`] where its entry says so. An
//! `x-hasura-admin-secret` among the configured headers is therefore safe with
//! no `x-hasura-role` beside it: the caller's own role goes with it, and the
//! other server answers as that role.
//!
//! `permissions` become [`RemoteSchema::role_schema`]s, and a remote without
//! any is open to administrators alone. That is what Hasura does with
//! `HASURA_GRAPHQL_ENABLE_REMOTE_SCHEMA_PERMISSIONS` on. With it off, its
//! default, every role has every remote; the metadata does not say which it
//! was, so the stricter is taken. Call [`RemoteSchema::roles`] or
//! [`RemoteSchema::public`] on what is returned for the other.
//!
//! # Relationships from tables
//!
//! Hasura keeps these with each table (`remote_relationships` there), and they
//! are read from a whole export into [`RemoteSchema::relationship`]s, in the
//! form of `definition.to_remote_schema` and in the older one with
//! `hasura_fields`. One that cannot be served is left out and listed, since a
//! field that is not there gives nobody anything: one to another database, one
//! answered from a computed field, one on a table of a source that is not
//! PostgreSQL, or one to a remote the document does not have.

use crate::config::RemoteSchema;
use crate::relationship::RemoteRelationship;
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

/// The remote schemas in a metadata document.
#[derive(Debug, Clone)]
#[non_exhaustive]
#[must_use = "`ignored` lists what is not as it was in Hasura"]
pub struct HasuraRemoteSchemas {
    /// All of them, in the document's order.
    pub remotes: Vec<RemoteSchema>,
    /// What was read past. Each leaves a caller with less than in Hasura.
    pub ignored: Vec<IgnoredSetting>,
}

/// Something in the document that has no effect here.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct IgnoredSetting {
    /// The name of the remote. `None` for a relationship to something else.
    pub remote: Option<String>,
    /// The key in its entry, or the relationship and its table.
    pub key: String,
    /// What comes of it.
    pub effect: &'static str,
}

impl fmt::Display for IgnoredSetting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(remote) = &self.remote {
            write!(f, "remote schema {remote:?}: ")?;
        }
        write!(f, "{}: {}", self.key, self.effect)
    }
}

/// A remote that cannot be served as Hasura served it. No message repeats a
/// URL, a header's value or a role's schema.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RefusedRemote {
    /// Its name, or `None` if the entry has none.
    pub remote: Option<String>,
    /// The key it is refused for, from its entry down.
    pub key: String,
    /// Why.
    pub reason: &'static str,
}

impl fmt::Display for RefusedRemote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let remote = self.remote.as_deref().unwrap_or("(unnamed)");
        write!(f, "{remote:?}: {} {}", self.key, self.reason)
    }
}

/// Why no remote schema was loaded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MetadataError {
    /// Not metadata, or not in a shape that can be walked. Fatal rather than
    /// read as "no remote schemas", which an error reply saved to a file
    /// would be.
    #[error("this is not Hasura metadata: {0}")]
    Shape(String),
    /// Two remotes cannot be told apart.
    #[error("two remote schemas are named {0:?}")]
    DuplicateName(String),
    /// Every remote that cannot be loaded, each with the first thing it is
    /// refused for.
    #[error("remote schemas that cannot be loaded: {}", list_of(.0))]
    Refused(Vec<RefusedRemote>),
}

fn list_of(refused: &[RefusedRemote]) -> String {
    let each: Vec<String> = refused.iter().map(ToString::to_string).collect();
    each.join("; ")
}

const UNKNOWN: &str = "is not supported";
const MALFORMED: &str = "is missing or malformed";
const TEMPLATE: &str = "has a {{...}} template, which is not supported; use the `from_env` key";

/// A key and what is wrong with it.
type Refusal = (String, &'static str);
type Object = Map<String, Value>;

impl RemoteSchema {
    /// The remote schemas in exported Hasura metadata, with the part each role
    /// is given and the relationships tables have to them.
    ///
    /// Reads a whole export of version 1, 2 or 3, with or without the
    /// `{"metadata": ...}` that `export_metadata` answers with, or the
    /// `remote_schemas` list alone.
    ///
    /// Look at [`HasuraRemoteSchemas::ignored`]. The
    /// [module documentation](crate::metadata) says what is ignored and what
    /// is refused. The environment is not read and the roles' schemas are not
    /// parsed here: [`RemoteSchemas::new`](crate::RemoteSchemas::new) does
    /// both.
    ///
    /// ```
    /// use postrust_remote_schema::{RemoteSchema, RemoteSchemas};
    ///
    /// let metadata = serde_json::json!({"version": 3, "sources": [], "remote_schemas": [{
    ///     "name": "countries",
    ///     "definition": {
    ///         "url": "https://countries.example.com/graphql",
    ///         "timeout_seconds": 10,
    ///         "customization": {"type_names": {"prefix": "Countries_"}}
    ///     },
    ///     "permissions": [{
    ///         "role": "user",
    ///         "definition": {"schema": "type Query { count: Int }"}
    ///     }]
    /// }]});
    /// let read = RemoteSchema::from_hasura_metadata(&metadata)?;
    /// for ignored in &read.ignored {
    ///     eprintln!("{ignored}");
    /// }
    /// let plugin = RemoteSchemas::new(read.remotes)?;
    /// # let _ = plugin;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn from_hasura_metadata(metadata: &Value) -> Result<HasuraRemoteSchemas, MetadataError> {
        let mut read = HasuraRemoteSchemas {
            remotes: Vec::new(),
            ignored: Vec::new(),
        };
        let (mut refused, mut names) = (Vec::new(), BTreeSet::new());
        for entry in section(metadata)? {
            let entry = entry
                .as_object()
                .ok_or_else(|| shape("an entry of remote_schemas is not an object"))?;
            let name = entry.get("name").and_then(Value::as_str);
            if let Some(name) = name {
                if !names.insert(name) {
                    return Err(MetadataError::DuplicateName(name.to_string()));
                }
            }
            match remote(entry) {
                Ok(remote) => {
                    read.ignored.extend(ignored(entry, &remote.name));
                    read.remotes.push(remote);
                }
                Err((key, reason)) => refused.push(RefusedRemote {
                    remote: name.map(str::to_string),
                    key,
                    reason,
                }),
            }
        }
        if !refused.is_empty() {
            return Err(MetadataError::Refused(refused));
        }
        relationships(metadata, &mut read)?;
        Ok(read)
    }
}

fn shape(message: &str) -> MetadataError {
    MetadataError::Shape(message.to_string())
}

/// The list of remotes in `metadata`, which may be the list itself.
fn section(metadata: &Value) -> Result<&[Value], MetadataError> {
    if let Value::Array(list) = metadata {
        return Ok(list);
    }
    let metadata = metadata.get("metadata").unwrap_or(metadata);
    let map = metadata
        .as_object()
        .ok_or_else(|| shape("it is neither an object nor a list"))?;
    match map.get("version") {
        Some(version) if !matches!(version.as_u64(), Some(1..=3)) => {
            return Err(shape("its version is not 1, 2 or 3"));
        }
        None if !["sources", "tables", "remote_schemas"]
            .iter()
            .any(|key| map.contains_key(*key)) =>
        {
            return Err(shape(
                "it has no version, sources, tables or remote_schemas",
            ));
        }
        _ => {}
    }
    match map.get("remote_schemas") {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(list)) => Ok(list),
        Some(_) => Err(shape("remote_schemas is not a list")),
    }
}

/// One entry of `remote_schemas`, in full or not at all.
fn remote(entry: &Object) -> Result<RemoteSchema, Refusal> {
    let known = [
        "name",
        "comment",
        "definition",
        "permissions",
        "remote_relationships",
    ];
    only(entry, "", &known)?;
    let name = text(entry, "", "name")?.ok_or_else(|| malformed("name"))?;

    const WITHIN: &str = "definition.";
    let definition = object(entry, "", "definition")?.ok_or_else(|| malformed("definition"))?;
    let known = [
        "url",
        "url_from_env",
        "headers",
        "forward_client_headers",
        "timeout_seconds",
        "customization",
    ];
    only(definition, WITHIN, &known)?;
    let mut remote = match (
        text(definition, WITHIN, "url")?,
        text(definition, WITHIN, "url_from_env")?,
    ) {
        (Some(url), None) => RemoteSchema::new(name, literal(url, "definition.url")?),
        (None, Some(variable)) => RemoteSchema::from_env(name, variable),
        _ => return Err(malformed("definition.url")),
    }
    // Not a setting there: Hasura does it for every remote.
    .send_session_variables();
    match definition.get("forward_client_headers") {
        None | Some(Value::Null | Value::Bool(false)) => {}
        Some(Value::Bool(true)) => {
            remote = remote.forward_client_headers();
        }
        Some(_) => return Err(malformed("definition.forward_client_headers")),
    }
    match definition.get("timeout_seconds") {
        None | Some(Value::Null) => {}
        Some(seconds) => {
            let seconds = seconds
                .as_u64()
                .ok_or_else(|| malformed("definition.timeout_seconds"))?;
            remote = remote.timeout(Duration::from_secs(seconds));
        }
    }
    remote = headers(remote, definition)?;
    if let Some(customization) = object(definition, WITHIN, "customization")? {
        remote = customized(remote, customization)?;
    }

    for permission in list(entry, "", "permissions")? {
        const WITHIN: &str = "permissions.";
        let permission = permission
            .as_object()
            .ok_or_else(|| malformed("permissions"))?;
        only(permission, WITHIN, &["role", "definition", "comment"])?;
        let role =
            text(permission, WITHIN, "role")?.ok_or_else(|| malformed("permissions.role"))?;
        let definition = object(permission, WITHIN, "definition")?
            .ok_or_else(|| malformed("permissions.definition"))?;
        const DEFINITION: &str = "permissions.definition.";
        only(definition, DEFINITION, &["schema"])?;
        let sdl = text(definition, DEFINITION, "schema")?
            .ok_or_else(|| malformed("permissions.definition.schema"))?;
        remote = remote.role_schema(role, sdl);
    }
    Ok(remote)
}

fn headers(mut remote: RemoteSchema, definition: &Object) -> Result<RemoteSchema, Refusal> {
    const WITHIN: &str = "definition.headers.";
    for header in list(definition, "definition.", "headers")? {
        let header = header
            .as_object()
            .ok_or_else(|| malformed("definition.headers"))?;
        only(header, WITHIN, &["name", "value", "value_from_env"])?;
        let name =
            text(header, WITHIN, "name")?.ok_or_else(|| malformed("definition.headers.name"))?;
        remote = match (
            text(header, WITHIN, "value")?,
            text(header, WITHIN, "value_from_env")?,
        ) {
            (Some(value), None) => remote.header(name, literal(value, "definition.headers")?),
            (None, Some(variable)) => remote.header_from_env(name, variable),
            _ => return Err(malformed("definition.headers.value")),
        };
    }
    Ok(remote)
}

fn customized(mut remote: RemoteSchema, given: &Object) -> Result<RemoteSchema, Refusal> {
    const WITHIN: &str = "definition.customization.";
    only(
        given,
        WITHIN,
        &["root_fields_namespace", "type_names", "field_names"],
    )?;
    let renames = |key: &str| {
        (
            format!("{WITHIN}{key}"),
            "is not supported: clients would find other names",
        )
    };
    if !list(given, WITHIN, "field_names")?.is_empty() {
        return Err(renames("field_names"));
    }
    if let Some(namespace) = text(given, WITHIN, "root_fields_namespace")? {
        remote = remote.namespace(namespace);
    }
    if let Some(types) = object(given, WITHIN, "type_names")? {
        const WITHIN: &str = "definition.customization.type_names.";
        only(types, WITHIN, &["prefix", "suffix", "mapping"])?;
        if object(types, WITHIN, "mapping")?.is_some_and(|mapping| !mapping.is_empty()) {
            return Err(renames("type_names.mapping"));
        }
        if let Some(prefix) = text(types, WITHIN, "prefix")? {
            remote = remote.type_prefix(prefix);
        }
        if let Some(suffix) = text(types, WITHIN, "suffix")? {
            remote = remote.type_suffix(suffix);
        }
    }
    Ok(remote)
}

/// What of a loaded entry has no effect.
fn ignored(entry: &Object, remote: &str) -> Option<IgnoredSetting> {
    let has_relationships = match entry.get("remote_relationships") {
        None | Some(Value::Null) => false,
        Some(Value::Array(list)) => !list.is_empty(),
        Some(_) => true,
    };
    has_relationships.then(|| IgnoredSetting {
        remote: Some(remote.to_string()),
        key: "remote_relationships".to_string(),
        effect: "the fields they add to the remote's types are not there",
    })
}

/// Add the relationships of every table in the document to the remotes they
/// lead to.
fn relationships(metadata: &Value, read: &mut HasuraRemoteSchemas) -> Result<(), MetadataError> {
    // The list alone, which has no tables with it.
    let Some(document) = metadata.get("metadata").unwrap_or(metadata).as_object() else {
        return Ok(());
    };
    let not_a_list = |_| shape("the tables or the sources are not lists");
    // Versions 1 and 2 have the tables themselves, and 3 has them by source.
    let mut tables = vec![(true, list(document, "", "tables").map_err(not_a_list)?)];
    for source in list(document, "", "sources").map_err(not_a_list)? {
        let source = source
            .as_object()
            .ok_or_else(|| shape("a source is not an object"))?;
        let is_postgres = match source.get("kind").and_then(Value::as_str) {
            None => true,
            Some(kind) => matches!(kind, "postgres" | "pg" | "citus" | "cockroach"),
        };
        tables.push((is_postgres, list(source, "", "tables").map_err(not_a_list)?));
    }
    for (is_postgres, tables) in tables {
        for table in tables {
            let table = table
                .as_object()
                .ok_or_else(|| shape("a table is not an object"))?;
            for entry in list(table, "", "remote_relationships")
                .map_err(|_| shape("a table's remote_relationships are not a list"))?
            {
                add_relationship(table, entry, is_postgres, read);
            }
        }
    }
    Ok(())
}

/// Add one relationship, or say why it is left out.
fn add_relationship(
    table: &Object,
    entry: &Value,
    is_postgres: bool,
    read: &mut HasuraRemoteSchemas,
) {
    let (schema, name) = match table.get("table") {
        Some(Value::String(name)) => ("public", name.as_str()),
        Some(Value::Object(table)) => (
            table
                .get("schema")
                .and_then(Value::as_str)
                .unwrap_or("public"),
            table.get("name").and_then(Value::as_str).unwrap_or(""),
        ),
        _ => ("public", ""),
    };
    let field = entry.get("name").and_then(Value::as_str).unwrap_or("");
    let mut ignore = |remote: Option<&str>, effect| {
        read.ignored.push(IgnoredSetting {
            remote: remote.map(str::to_string),
            key: format!("the relationship {field:?} of table {schema}.{name}"),
            effect,
        });
    };
    if !is_postgres {
        return ignore(None, "it is left out: its source is not PostgreSQL");
    }
    let definition = match entry.get("definition").and_then(Value::as_object) {
        Some(definition) if definition.contains_key("to_source") => {
            return ignore(None, "it is left out: it leads to another database");
        }
        Some(definition) => definition,
        None => return ignore(None, "it is left out: its definition cannot be read"),
    };
    // Hasura's older form is told by this key, wherever else it is.
    let (definition, columns) = match definition.get("to_remote_schema") {
        Some(Value::Object(new)) if !definition.contains_key("remote_schema") => {
            (new, "lhs_fields")
        }
        _ => (definition, "hasura_fields"),
    };
    let to = definition.get("remote_schema").and_then(Value::as_str);
    let Ok((relationship, is_mergeable)) = relationship((schema, name, field), definition, columns)
    else {
        return ignore(to, "it is left out: its definition cannot be read");
    };
    let computed = list(table, "", "computed_fields").unwrap_or_default();
    let is_computed = relationship.columns().iter().any(|column| {
        computed
            .iter()
            .any(|field| field.get("name").and_then(Value::as_str) == Some(column))
    });
    if is_computed {
        return ignore(to, "it is left out: it is answered from a computed field");
    }
    let Some(remote) = read
        .remotes
        .iter_mut()
        .find(|remote| Some(remote.name.as_str()) == to)
    else {
        return ignore(to, "it is left out: there is no such remote schema");
    };
    remote.relationships.push(relationship);
    if is_mergeable {
        ignore(
            to,
            "Hasura lets a client add to an argument it gives in part, and here it is not the \
             client's to give at all",
        );
    }
}

/// Read what a relationship leads to, and say whether it gives an argument
/// that Hasura lets a client add to.
fn relationship(
    (schema, table, name): (&str, &str, &str),
    definition: &Object,
    columns: &str,
) -> Result<(RemoteRelationship, bool), Refusal> {
    only(definition, "", &["remote_schema", columns, "remote_field"])?;
    let mut given = BTreeSet::new();
    for column in list(definition, "", columns)? {
        given.insert(column.as_str().ok_or_else(|| malformed(columns))?);
    }

    let mut step = definition
        .get("remote_field")
        .ok_or_else(|| malformed("remote_field"))?;
    let mut read: Option<RemoteRelationship> = None;
    let mut is_mergeable;
    loop {
        // One field, by its name.
        let call = step.as_object().filter(|fields| fields.len() == 1);
        let (field, call) = call
            .and_then(|fields| fields.iter().next())
            .ok_or_else(|| malformed("remote_field"))?;
        let call = call.as_object().ok_or_else(|| malformed("remote_field"))?;
        only(call, "remote_field.", &["arguments", "field"])?;
        let mut relationship = match read {
            None => RemoteRelationship::new(schema, table, name, field),
            Some(relationship) => relationship.then(field),
        };
        let arguments = object(call, "", "arguments")?.ok_or_else(|| malformed("arguments"))?;
        is_mergeable = arguments.values().any(|value| match value {
            Value::Array(items) => matches!(items.as_slice(), [Value::Object(_)]),
            value => value.is_object(),
        });
        for (argument, value) in arguments {
            relationship = relationship.template(argument, value);
        }
        read = Some(relationship);
        match call.get("field") {
            None | Some(Value::Null) => break,
            Some(next) => step = next,
        }
    }
    let mut relationship = read.ok_or_else(|| malformed("remote_field"))?;
    // Hasura refuses a column that is not among those given.
    if relationship
        .columns()
        .iter()
        .any(|column| !given.contains(column.as_str()))
    {
        return Err(malformed(columns));
    }
    for column in given {
        relationship = relationship.needs(column);
    }
    relationship.check().map_err(|_| malformed("name"))?;
    Ok((relationship, is_mergeable))
}

fn malformed(key: &str) -> Refusal {
    (key.to_string(), MALFORMED)
}

/// Refuse a key of `of` that is not `known`. A null is how an export may write
/// a setting that was never given.
fn only(of: &Object, within: &str, known: &[&str]) -> Result<(), Refusal> {
    match of
        .iter()
        .find(|(key, value)| !value.is_null() && !known.contains(&key.as_str()))
    {
        Some((key, _)) => Err((format!("{within}{key}"), UNKNOWN)),
        None => Ok(()),
    }
}

/// Hasura fills a template in. Sent as it is, it would be another URL or a
/// wrong credential.
fn literal<'a>(value: &'a str, key: &str) -> Result<&'a str, Refusal> {
    match value.contains("{{") {
        true => Err((key.to_string(), TEMPLATE)),
        false => Ok(value),
    }
}

fn text<'a>(of: &'a Object, within: &str, key: &str) -> Result<Option<&'a str>, Refusal> {
    match of.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(malformed(&format!("{within}{key}"))),
    }
}

fn object<'a>(of: &'a Object, within: &str, key: &str) -> Result<Option<&'a Object>, Refusal> {
    match of.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => Ok(Some(map)),
        Some(_) => Err(malformed(&format!("{within}{key}"))),
    }
}

fn list<'a>(of: &'a Object, within: &str, key: &str) -> Result<&'a [Value], Refusal> {
    match of.get(key) {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(list)) => Ok(list),
        Some(_) => Err(malformed(&format!("{within}{key}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RemoteSchemas, DEFAULT_TIMEOUT};
    use pretty_assertions::assert_eq;
    use serde_json::json;

    /// `entry`, with `extra` laid over its definition.
    fn entry(name: &str, extra: Value) -> Value {
        let mut definition = json!({"url": "https://example.com/graphql"});
        definition
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        json!({"name": name, "definition": definition})
    }

    fn load(metadata: Value) -> HasuraRemoteSchemas {
        RemoteSchema::from_hasura_metadata(&metadata).unwrap()
    }

    fn names(read: &HasuraRemoteSchemas) -> Vec<&str> {
        read.remotes.iter().map(|r| r.name.as_str()).collect()
    }

    /// What an entry with everything supported in it comes to.
    #[test]
    fn a_full_entry_is_read() {
        let full = json!({
            "name": "billing",
            "comment": "invoices",
            "definition": {
                "url_from_env": "BILLING_URL",
                "timeout_seconds": 15,
                "forward_client_headers": true,
                "headers": [
                    {"name": "authorization", "value_from_env": "BILLING_TOKEN"},
                    {"name": "x-from", "value": "gateway"}
                ],
                "customization": {
                    "root_fields_namespace": "billing",
                    "type_names": {"prefix": "B_", "suffix": "_x", "mapping": {}},
                    "field_names": []
                }
            },
            "permissions": [
                {"role": "user", "definition": {"schema": "type Query { a: Int }"}},
                {"role": "staff", "definition": {"schema": "type Query { b: Int }"}}
            ]
        });
        let read = load(json!({"version": 3, "sources": [], "remote_schemas": [full]}));
        let expected = RemoteSchema::from_env("billing", "BILLING_URL")
            .send_session_variables()
            .forward_client_headers()
            .timeout(Duration::from_secs(15))
            .header_from_env("authorization", "BILLING_TOKEN")
            .header("x-from", "gateway")
            .namespace("billing")
            .type_prefix("B_")
            .type_suffix("_x");
        let [remote] = read.remotes.as_slice() else {
            panic!("{read:?}")
        };
        let schemas: Vec<(&str, &str)> = remote
            .role_schemas
            .iter()
            .map(|(role, sdl)| (role.as_str(), sdl.0.as_str()))
            .collect();
        assert_eq!(
            schemas,
            [
                ("user", "type Query { a: Int }"),
                ("staff", "type Query { b: Int }")
            ]
        );
        let mut rest = remote.clone();
        rest.role_schemas.clear();
        assert_eq!(format!("{rest:?}"), format!("{expected:?}"));
        assert_eq!(read.ignored, []);
    }

    #[test]
    fn every_shape_of_document_is_walked() {
        let remotes = json!([entry("a", json!({})), entry("b", json!({}))]);
        for metadata in [
            remotes.clone(),
            json!({ "remote_schemas": remotes }),
            json!({"version": 2, "tables": [], "remote_schemas": remotes}),
            json!({"resource_version": 4,
                   "metadata": {"version": 3, "sources": [], "remote_schemas": remotes}}),
        ] {
            assert_eq!(names(&load(metadata.clone())), ["a", "b"], "{metadata}");
        }
        assert!(load(json!({"version": 3, "sources": []}))
            .remotes
            .is_empty());
        for bad in [
            json!(3),
            json!({"error": "access denied", "code": "access-denied"}),
            json!({"version": 4, "remote_schemas": []}),
            json!({"version": 3, "remote_schemas": {}}),
            json!({"version": 3, "remote_schemas": ["a"]}),
        ] {
            assert!(
                matches!(
                    RemoteSchema::from_hasura_metadata(&bad),
                    Err(MetadataError::Shape(_))
                ),
                "{bad}"
            );
        }
        let twice = json!([entry("a", json!({})), entry("a", json!({}))]);
        assert_eq!(
            RemoteSchema::from_hasura_metadata(&twice).err(),
            Some(MetadataError::DuplicateName("a".into()))
        );
    }

    #[test]
    fn nulls_and_nothing_are_the_defaults_and_open_to_nobody() {
        let read = load(json!([entry(
            "a",
            json!({"url_from_env": null, "headers": null, "forward_client_headers": null,
                   "timeout_seconds": null, "customization": null, "new_in_v9": null})
        )]));
        let remote = &read.remotes[0];
        assert_eq!(remote.timeout, DEFAULT_TIMEOUT);
        assert!(remote.session_variables && !remote.client_headers);
        assert!(!remote.public && remote.roles.is_empty() && remote.role_schemas.is_empty());
        RemoteSchemas::new(read.remotes).unwrap();
    }

    #[test]
    fn what_would_not_be_as_it_was_is_refused_by_remote_and_key() {
        for (extra, key) in [
            (
                json!({"forward_client_headers": "SECRET"}),
                "definition.forward_client_headers",
            ),
            (
                json!({"customization": {"type_names": {"mapping": {"A": "B"}}}}),
                "definition.customization.type_names.mapping",
            ),
            (
                json!({"customization": {"field_names": [{"parent_type": "A", "prefix": "b"}]}}),
                "definition.customization.field_names",
            ),
            (
                json!({"customization": {"new": 1}}),
                "definition.customization.new",
            ),
            (
                json!({"customization": {"type_names": {"new": 1}}}),
                "definition.customization.type_names.new",
            ),
            (json!({"new_in_v9": 1}), "definition.new_in_v9"),
            (json!({"url": "https://{{SECRET}}/"}), "definition.url"),
            (json!({"url": null}), "definition.url"),
            (json!({"url_from_env": "SECRET"}), "definition.url"),
            (json!({"url": ["SECRET"]}), "definition.url"),
            (json!({"timeout_seconds": -1}), "definition.timeout_seconds"),
            (
                json!({"headers": [{"name": "a", "value": "x {{SECRET}}"}]}),
                "definition.headers",
            ),
            (
                json!({"headers": [{"name": "a", "value": "SECRET", "value_from_env": "B"}]}),
                "definition.headers.value",
            ),
            (
                json!({"headers": [{"name": "a", "value": "SECRET", "z": 1}]}),
                "definition.headers.z",
            ),
            (json!({"headers": {"a": "SECRET"}}), "definition.headers"),
        ] {
            let metadata = json!([entry("good", json!({})), entry("bad", extra.clone())]);
            let refused = RemoteSchema::from_hasura_metadata(&metadata).unwrap_err();
            let MetadataError::Refused(remotes) = &refused else {
                panic!("{extra}: {refused}")
            };
            assert_eq!(remotes.len(), 1, "{refused}");
            assert_eq!(remotes[0].remote.as_deref(), Some("bad"));
            assert_eq!(remotes[0].key, key, "{extra}");
            let refused = refused.to_string();
            assert!(refused.contains("\"bad\"") && refused.contains(key));
            assert!(!refused.contains("SECRET"), "{refused}");
        }
    }

    #[test]
    fn a_permission_that_cannot_be_read_refuses_the_remote() {
        for (permissions, key) in [
            (json!({}), "permissions"),
            (json!(["user"]), "permissions"),
            (json!([{"definition": {"schema": ""}}]), "permissions.role"),
            (json!([{"role": "user"}]), "permissions.definition"),
            (
                json!([{"role": "user", "definition": {}}]),
                "permissions.definition.schema",
            ),
            (
                json!([{"role": "user", "definition": {"schema": "", "limit": 1}}]),
                "permissions.definition.limit",
            ),
        ] {
            let mut entry = entry("bad", json!({}));
            entry["permissions"] = permissions.clone();
            let refused = RemoteSchema::from_hasura_metadata(&json!([entry])).unwrap_err();
            let MetadataError::Refused(remotes) = &refused else {
                panic!("{permissions}: {refused}")
            };
            assert_eq!(remotes[0].key, key, "{permissions}");
        }
        // Read, and refused where every other configuration is.
        let mut entry = entry("bad", json!({}));
        entry["permissions"] = json!([{"role": "user", "definition": {"schema": "type {"}}]);
        assert!(RemoteSchemas::new(load(json!([entry])).remotes).is_err());
    }

    /// What a table's relationships come to, beside a remote called `a`.
    fn related(relationships: Value) -> HasuraRemoteSchemas {
        load(
            json!({"version": 3, "remote_schemas": [entry("a", json!({}))], "sources": [
            {"name": "default", "kind": "postgres", "tables": [{
                "table": {"schema": "shop", "name": "orders"},
                "computed_fields": [{"name": "total", "definition": {}}],
                "remote_relationships": relationships}]}]}),
        )
    }

    #[test]
    fn a_tables_relationships_are_read_in_both_forms() {
        let arguments = json!({"id": "$user_id", "kind": "x", "where": {"a": {"_eq": "$org"}}});
        let new = json!([{"name": "user", "definition": {"to_remote_schema": {
            "remote_schema": "a", "lhs_fields": ["user_id", "org", "unused"],
            "remote_field": {"top": {"arguments": {}, "field":
                {"user": {"arguments": arguments}}}}}}}]);
        let old = json!([{"name": "user", "definition": {
            "remote_schema": "a", "hasura_fields": ["user_id", "org", "unused"],
            "remote_field": {"top": {"arguments": {}, "field":
                {"user": {"arguments": arguments}}}}}}]);
        let expected = RemoteRelationship::new("shop", "orders", "user", "top")
            .then("user")
            .column("id", "user_id")
            .value("kind", "x")
            .template("where", &json!({"a": {"_eq": "$org"}}))
            .needs("org")
            .needs("unused")
            .needs("user_id");
        for relationships in [new, old] {
            let read = related(relationships);
            let [relationship] = read.remotes[0].relationships.as_slice() else {
                panic!("{read:?}")
            };
            assert_eq!(format!("{relationship:?}"), format!("{expected:?}"));
            assert_eq!(relationship.columns(), ["org", "unused", "user_id"]);
            // An object given in part, which Hasura would let a client add to.
            assert_eq!(read.ignored.len(), 1, "{:?}", read.ignored);
            assert!(read.ignored[0].effect.contains("in part"));
        }

        // Version 2, and a table by its name alone.
        let read = load(
            json!({"version": 2, "remote_schemas": [entry("a", json!({}))],
            "tables": [{"table": "orders", "remote_relationships": [{"name": "user",
                "definition": {"remote_schema": "a", "hasura_fields": ["id"],
                               "remote_field": {"user": {"arguments": {"id": "$id"}}}}}]}]}),
        );
        assert_eq!(read.ignored, []);
        assert_eq!(
            read.remotes[0].relationships[0].label(),
            "public.orders.user"
        );
        RemoteSchemas::new(read.remotes).unwrap();
    }

    #[test]
    fn a_relationship_that_is_not_supported_is_left_out_and_listed() {
        let to = |remote: &str, columns: Value, field: Value| {
            json!({"to_remote_schema": {
                "remote_schema": remote, "lhs_fields": columns, "remote_field": field}})
        };
        let call = |argument: &str| json!({"user": {"arguments": {"id": argument}}});
        for (definition, remote, said) in [
            (
                json!({"to_source": {"source": "b"}}),
                None,
                "another database",
            ),
            (json!(null), None, "cannot be read"),
            (json!({"new": {}}), None, "cannot be read"),
            (to("b", json!(["id"]), call("$id")), Some("b"), "no such"),
            (
                to("a", json!(["total"]), call("$total")),
                Some("a"),
                "computed field",
            ),
            // `$other` is not among the columns given.
            (
                to("a", json!(["id"]), call("$other")),
                Some("a"),
                "cannot be read",
            ),
            (
                to("a", json!(["id"]), call("$")),
                Some("a"),
                "cannot be read",
            ),
            (
                to("a", json!("id"), call("$id")),
                Some("a"),
                "cannot be read",
            ),
            (to("a", json!([]), json!({})), Some("a"), "cannot be read"),
            (
                to(
                    "a",
                    json!([]),
                    json!({"b": {"arguments": {}}, "c": {"arguments": {}}}),
                ),
                Some("a"),
                "cannot be read",
            ),
            (
                to("a", json!([]), json!({"b": {"arguments": {}, "new": 1}})),
                Some("a"),
                "cannot be read",
            ),
        ] {
            let read = related(json!([{"name": "user", "definition": definition.clone()}]));
            assert!(read.remotes[0].relationships.is_empty(), "{definition}");
            let [ignored] = read.ignored.as_slice() else {
                panic!("{definition}: {:?}", read.ignored)
            };
            assert_eq!(ignored.remote.as_deref(), remote, "{definition}");
            assert!(ignored.effect.contains(said), "{definition}: {ignored}");
            let ignored = ignored.to_string();
            assert!(
                ignored.contains("\"user\"") && ignored.contains("shop.orders"),
                "{ignored}"
            );
        }

        let mssql = load(
            json!({"version": 3, "remote_schemas": [entry("a", json!({}))],
            "sources": [{"kind": "mssql", "tables": [{"table": "orders",
                "remote_relationships": [{"name": "user",
                    "definition": to("a", json!(["id"]), call("$id"))}]}]}]}),
        );
        assert!(mssql.remotes[0].relationships.is_empty());
        assert!(mssql.ignored[0].effect.contains("not PostgreSQL"));
    }

    #[test]
    fn relationships_are_reported_and_cost_no_remote() {
        let mut entry = entry("a", json!({}));
        entry["remote_relationships"] = json!([{"type_name": "User", "relationships": []}]);
        let read = load(json!([entry]));
        assert_eq!(names(&read), ["a"]);
        let keys: Vec<&str> = read.ignored.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(keys, ["remote_relationships"]);
        assert!(read.ignored[0].to_string().contains("\"a\""));
    }
}
