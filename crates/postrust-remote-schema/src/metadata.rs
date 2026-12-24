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
//! | a key that is not known | refused: what it would have changed is not known either |
//! | a relationship that cannot be served | ignored: the field is not there |
//! | an inherited role whose roles have part of a remote | ignored: it has nothing of the remote unless it is given its own |
//!
//! `{{NAME}}` in the URL or in a header's value is kept as it is written, and
//! filled in from the environment by
//! [`RemoteSchemas::new`](crate::RemoteSchemas::new), which fails where the
//! variable is not set.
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
//!
//! # Relationships to tables
//!
//! `remote_relationships` of a remote with `to_source` become
//! [`RemoteSchema::type_relationship`]s. As above, every PostgreSQL source in
//! the document is taken to be this server's database, and what leads anywhere
//! else, or cannot be read, is left out and listed.
//!
//! # Relationships between remotes
//!
//! Those with `to_remote_schema` become [`RemoteSchema::remote_relationship`]s,
//! read as the ones of tables are, the older form included.

use crate::config::RemoteSchema;
use crate::joined::{OnType, RemoteToRemoteRelationship, RemoteTypeRelationship};
use crate::relationship::{Call, RemoteRelationship};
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
        let section = section(metadata)?;
        // A relationship may lead to one further down.
        let all: BTreeSet<&str> = section
            .iter()
            .filter_map(|entry| entry.get("name")?.as_str())
            .collect();
        for entry in section {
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
                    let remote =
                        type_relationships(remote, entry, metadata, &all, &mut read.ignored);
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
        inherited_roles(metadata, &mut read)?;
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
        (Some(url), None) => RemoteSchema::templated(name, url),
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
            (Some(value), None) => remote.templated_header(name, value),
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

const UNREADABLE: &str = "it is left out: its definition cannot be read";
const NOT_POSTGRES: &str = "it is left out: its source is not PostgreSQL";
const NO_REMOTE: &str = "it is left out: there is no such remote schema";
const NOT_MERGED: &str = "Hasura lets a client add to an argument it gives in part, and here it \
                          is not the client's to give at all";

/// Add the relationships from the types of `remote` that lead to a table here
/// or to one of `remotes`, and list the others.
fn type_relationships(
    mut remote: RemoteSchema,
    entry: &Object,
    metadata: &Value,
    remotes: &BTreeSet<&str>,
    ignored: &mut Vec<IgnoredSetting>,
) -> RemoteSchema {
    let name = remote.name.clone();
    let mut ignore = |key: String, effect| {
        ignored.push(IgnoredSetting {
            remote: Some(name.clone()),
            key,
            effect,
        });
    };
    let Ok(types) = list(entry, "", "remote_relationships") else {
        ignore("remote_relationships".to_string(), UNREADABLE);
        return remote;
    };
    for of_type in types {
        let read = of_type.as_object().and_then(|of_type| {
            only(of_type, "", &["type_name", "relationships"]).ok()?;
            let type_name = of_type.get("type_name")?.as_str()?;
            Some((type_name, list(of_type, "", "relationships").ok()?))
        });
        let Some((type_name, relationships)) = read else {
            ignore("an entry of remote_relationships".to_string(), UNREADABLE);
            continue;
        };
        for relationship in relationships {
            let field = relationship.get("name").and_then(Value::as_str);
            let field = field.unwrap_or("");
            let key = format!("the relationship {field:?} of type {type_name}");
            match type_relationship(type_name, field, relationship, metadata, remotes) {
                Ok((relationship, less)) => {
                    remote = match relationship {
                        // With the aggregate Hasura has beside a list, for
                        // a role that may aggregate the table.
                        OnType::Table(relationship) => match relationship.beside() {
                            Some(beside) => remote
                                .type_relationship(relationship)
                                .type_relationship(beside),
                            None => remote.type_relationship(relationship),
                        },
                        OnType::Remote(relationship) => remote.remote_relationship(relationship),
                    };
                    if let Some(effect) = less {
                        ignore(key, effect);
                    }
                }
                Err(effect) => ignore(key, effect),
            }
        }
    }
    remote
}

/// One relationship from a remote's type, and what it has less of than in
/// Hasura; or what comes of one that is not supported.
fn type_relationship(
    type_name: &str,
    name: &str,
    entry: &Value,
    metadata: &Value,
    remotes: &BTreeSet<&str>,
) -> Result<(OnType, Option<&'static str>), &'static str> {
    let definition = entry
        .get("definition")
        .and_then(Value::as_object)
        .ok_or(UNREADABLE)?;
    let unreadable = |_: Refusal| UNREADABLE;
    if !definition.contains_key("to_source") {
        let (definition, fields) = to_remote_schema(definition);
        let (to, call, is_mergeable) = call(definition, fields).map_err(unreadable)?;
        if !remotes.contains(to) {
            return Err(NO_REMOTE);
        }
        let relationship = RemoteToRemoteRelationship::answered_by(type_name, name, to, call);
        relationship.check().map_err(|_| UNREADABLE)?;
        return Ok((
            OnType::Remote(relationship),
            is_mergeable.then_some(NOT_MERGED),
        ));
    }
    only(definition, "", &["to_source"]).map_err(unreadable)?;
    let to = object(definition, "", "to_source")
        .map_err(unreadable)?
        .ok_or(UNREADABLE)?;
    let known = ["relationship_type", "source", "table", "field_mapping"];
    only(to, "", &known).map_err(unreadable)?;

    // Hasura requires it, so there is no default to take for one left out.
    is_here(
        metadata,
        to.get("source").and_then(Value::as_str).ok_or(UNREADABLE)?,
    )?;
    let (schema, table) = table_name(to.get("table"));
    let relationship = match to.get("relationship_type").and_then(Value::as_str) {
        Some("object") => RemoteTypeRelationship::object(type_name, name, schema, table),
        Some("array") => RemoteTypeRelationship::array(type_name, name, schema, table),
        _ => return Err(UNREADABLE),
    };
    let relationship = object(to, "", "field_mapping")
        .map_err(unreadable)?
        .ok_or(UNREADABLE)?
        .iter()
        .try_fold(relationship, |relationship, (field, column)| {
            Some(relationship.on(field, column.as_str()?))
        })
        .ok_or(UNREADABLE)?;
    relationship.check().map_err(|_| UNREADABLE)?;
    Ok((OnType::Table(relationship), None))
}

/// Where a definition says which remote it leads to, and the key it has what
/// it joins on under there. Hasura's older form is told by its
/// `remote_schema`, whatever else there is.
fn to_remote_schema(definition: &Object) -> (&Object, &'static str) {
    match definition.get("to_remote_schema") {
        Some(Value::Object(new)) if !definition.contains_key("remote_schema") => {
            (new, "lhs_fields")
        }
        _ => (definition, "hasura_fields"),
    }
}

/// Whether the source called `name` is taken to be this server's database, as
/// the tables of every PostgreSQL source are.
fn is_here(metadata: &Value, name: &str) -> Result<(), &'static str> {
    let document = metadata.get("metadata").unwrap_or(metadata);
    let Some(Value::Array(sources)) = document.get("sources") else {
        // Versions 1 and 2 have one database, and the list alone does not say
        // what there is. This is what it is called.
        return match name {
            "default" => Ok(()),
            _ => Err("it is left out: there is no such source in the document"),
        };
    };
    let source = sources
        .iter()
        .find(|source| source.get("name").and_then(Value::as_str) == Some(name))
        .ok_or("it is left out: there is no such source in the document")?;
    match is_postgres(source.get("kind")) {
        true => Ok(()),
        false => Err(NOT_POSTGRES),
    }
}

fn is_postgres(kind: Option<&Value>) -> bool {
    match kind.and_then(Value::as_str) {
        None => true,
        Some(kind) => matches!(kind, "postgres" | "pg" | "citus" | "cockroach"),
    }
}

/// The schema and the name of a table, which is empty where it cannot be read.
fn table_name(table: Option<&Value>) -> (&str, &str) {
    match table {
        Some(Value::String(name)) => ("public", name.as_str()),
        Some(Value::Object(table)) => (
            table
                .get("schema")
                .and_then(Value::as_str)
                .unwrap_or("public"),
            table.get("name").and_then(Value::as_str).unwrap_or(""),
        ),
        _ => ("public", ""),
    }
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
        let is_postgres = is_postgres(source.get("kind"));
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

/// List each inherited role that has part of a remote in Hasura, by way of the
/// roles it is made of, and nothing of it here. Hasura derives a schema for it
/// from theirs. That is not done here, and the role would otherwise lose its
/// fields without a word.
fn inherited_roles(metadata: &Value, read: &mut HasuraRemoteSchemas) -> Result<(), MetadataError> {
    let Some(document) = metadata.get("metadata").unwrap_or(metadata).as_object() else {
        return Ok(());
    };
    let wrong = || shape("inherited_roles is not a list of a role_name and a role_set each");
    let mut inherited = Vec::new();
    for entry in list(document, "", "inherited_roles").map_err(|_| wrong())? {
        let name = entry.get("role_name").and_then(Value::as_str);
        let of = entry.get("role_set").and_then(Value::as_array);
        let of: Option<Vec<&str>> = of.and_then(|of| of.iter().map(Value::as_str).collect());
        inherited.push(name.zip(of).ok_or_else(wrong)?);
    }
    for remote in &read.remotes {
        let mut have: BTreeSet<&str> = remote
            .role_schemas
            .iter()
            .map(|(role, _)| role.as_str())
            .collect();
        // Until nothing changes, for one made of another that is inherited.
        while let Some((name, _)) = inherited
            .iter()
            .find(|(name, of)| !have.contains(name) && of.iter().any(|role| have.contains(role)))
        {
            have.insert(*name);
            read.ignored.push(IgnoredSetting {
                remote: Some(remote.name.clone()),
                key: format!("the inherited role {name:?}"),
                effect: "it has nothing of this remote, though a role it is made of has part of \
                         it: give it a schema with `role_schema`",
            });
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
    let (schema, name) = table_name(table.get("table"));
    let field = entry.get("name").and_then(Value::as_str).unwrap_or("");
    let mut ignore = |remote: Option<&str>, effect| {
        read.ignored.push(IgnoredSetting {
            remote: remote.map(str::to_string),
            key: format!("the relationship {field:?} of table {schema}.{name}"),
            effect,
        });
    };
    if !is_postgres {
        return ignore(None, NOT_POSTGRES);
    }
    let definition = match entry.get("definition").and_then(Value::as_object) {
        Some(definition) if definition.contains_key("to_source") => {
            return ignore(None, "it is left out: it leads to another database");
        }
        Some(definition) => definition,
        None => return ignore(None, UNREADABLE),
    };
    let (definition, columns) = to_remote_schema(definition);
    let to = definition.get("remote_schema").and_then(Value::as_str);
    let Ok((_, call, is_mergeable)) = call(definition, columns) else {
        return ignore(to, UNREADABLE);
    };
    let relationship = RemoteRelationship::answered_by(schema, name, field, call);
    if relationship.check().is_err() {
        return ignore(to, UNREADABLE);
    }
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
        return ignore(to, NO_REMOTE);
    };
    remote.relationships.push(relationship);
    if is_mergeable {
        ignore(to, NOT_MERGED);
    }
}

/// Read which remote a relationship leads to and what it asks of it, and say
/// whether it gives an argument that Hasura lets a client add to. `columns` is
/// the key it has what it joins on under.
fn call<'a>(definition: &'a Object, columns: &str) -> Result<(&'a str, Call, bool), Refusal> {
    only(definition, "", &["remote_schema", columns, "remote_field"])?;
    let to = text(definition, "", "remote_schema")?.ok_or_else(|| malformed("remote_schema"))?;
    let mut given = BTreeSet::new();
    for column in list(definition, "", columns)? {
        given.insert(column.as_str().ok_or_else(|| malformed(columns))?);
    }

    let mut step = definition
        .get("remote_field")
        .ok_or_else(|| malformed("remote_field"))?;
    let mut read: Option<Call> = None;
    let mut is_mergeable;
    loop {
        // One field, by its name.
        let (field, given) = step
            .as_object()
            .filter(|fields| fields.len() == 1)
            .and_then(|fields| fields.iter().next())
            .ok_or_else(|| malformed("remote_field"))?;
        let given = given.as_object().ok_or_else(|| malformed("remote_field"))?;
        only(given, "remote_field.", &["arguments", "field"])?;
        let mut call = match read {
            None => Call::new(field),
            Some(mut call) => {
                call.then(field);
                call
            }
        };
        let arguments = object(given, "", "arguments")?.ok_or_else(|| malformed("arguments"))?;
        is_mergeable = arguments.values().any(|value| match value {
            Value::Array(items) => matches!(items.as_slice(), [Value::Object(_)]),
            value => value.is_object(),
        });
        for (argument, value) in arguments {
            call.template(argument, value);
        }
        read = Some(call);
        match given.get("field") {
            None | Some(Value::Null) => break,
            Some(next) => step = next,
        }
    }
    let mut call = read.ok_or_else(|| malformed("remote_field"))?;
    // Hasura refuses a column that is not among those given.
    if call
        .columns()
        .iter()
        .any(|column| !given.contains(column.as_str()))
    {
        return Err(malformed(columns));
    }
    for column in given {
        call.needs(column);
    }
    Ok((to, call, is_mergeable))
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
            (json!({"url": null}), "definition.url"),
            (json!({"url_from_env": "SECRET"}), "definition.url"),
            (json!({"url": ["SECRET"]}), "definition.url"),
            (json!({"timeout_seconds": -1}), "definition.timeout_seconds"),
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

    /// Hasura's console suggests a URL of this form, and an export has it as it
    /// was written.
    #[test]
    fn a_template_is_filled_in_from_the_environment() {
        std::env::set_var("REMOTE_METADATA_TEST_HOST", "remote.example.com");
        std::env::set_var("REMOTE_METADATA_TEST_TOKEN", "{{sesame}}");
        let resolve = |url: &str, header: &str| {
            let extra = json!({"url": url, "headers": [{"name": "a", "value": header}]});
            load(json!([entry("a", extra)])).remotes[0].resolve()
        };
        let (url, headers) = resolve(
            "https://{{REMOTE_METADATA_TEST_HOST}}/graphql",
            "Bearer {{ REMOTE_METADATA_TEST_TOKEN }}",
        )
        .unwrap();
        assert_eq!(url.as_str(), "https://remote.example.com/graphql");
        // What a variable holds is not a template itself.
        assert_eq!(headers["a"], "Bearer {{sesame}}");

        for (url, header, says) in [
            ("https://{{REMOTE_METADATA_TEST_NONE}}/", "b", "TEST_NONE"),
            (
                "https://a/",
                "SECRET {{REMOTE_METADATA_TEST_NONE}}",
                "TEST_NONE",
            ),
            ("https://SECRET/{{A", "b", "never closed"),
            ("https://a/", "SECRET {{A", "never closed"),
        ] {
            let refused = resolve(url, header).unwrap_err().to_string();
            assert!(refused.contains(says), "{refused}");
            assert!(!refused.contains("SECRET"), "{refused}");
        }
    }

    #[test]
    fn an_inherited_role_that_has_less_than_in_hasura_is_listed() {
        let mut a = entry("a", json!({}));
        a["permissions"] = json!([
            {"role": "user", "definition": {"schema": "type Query { a: Int }"}},
            {"role": "own", "definition": {"schema": "type Query { a: Int }"}}]);
        let read = load(json!({
            "version": 3, "sources": [], "remote_schemas": [a, entry("b", json!({}))],
            "inherited_roles": [
                {"role_name": "outer", "role_set": ["guest", "inner"]},
                {"role_name": "inner", "role_set": ["user", "guest"]},
                {"role_name": "own", "role_set": ["user"]},
                {"role_name": "nothing", "role_set": ["guest"]}]
        }));
        let listed: Vec<String> = read.ignored.iter().map(ToString::to_string).collect();
        assert_eq!(listed.len(), 2, "{listed:?}");
        for (listed, role) in listed.iter().zip(["inner", "outer"]) {
            let start = format!("remote schema \"a\": the inherited role {role:?}: ");
            assert!(listed.starts_with(&start), "{listed}");
        }
        for bad in [
            json!({}),
            json!([1]),
            json!([{"role_name": "a", "role_set": [1]}]),
        ] {
            let metadata = json!({"version": 3, "sources": [], "inherited_roles": bad});
            assert!(RemoteSchema::from_hasura_metadata(&metadata).is_err());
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

    /// The remote `a` with these `remote_relationships`, and two sources.
    fn joined(relationships: Value) -> HasuraRemoteSchemas {
        let mut entry = entry("a", json!({}));
        entry["remote_relationships"] = relationships;
        load(json!({"version": 3, "remote_schemas": [entry], "sources": [
                {"name": "pg1", "kind": "postgres", "tables": []},
                {"name": "ms", "kind": "mssql", "tables": []}]}))
    }

    fn to_source(kind: &str, source: &str, table: Value, mapping: Value) -> Value {
        json!({"to_source": {"relationship_type": kind, "source": source, "table": table,
                             "field_mapping": mapping}})
    }

    #[test]
    fn a_remotes_relationships_to_tables_are_read() {
        let read = joined(json!([
            {"type_name": "User", "relationships": [
                {"name": "account", "definition": to_source(
                    "object", "pg1", json!("accounts"), json!({"id": "user_id"}))},
                {"name": "orders", "definition": to_source(
                    "array", "pg1", json!({"schema": "shop", "name": "orders"}),
                    json!({"id": "user_id", "org": "org_id"}))}]},
            {"type_name": "Empty"}
        ]));
        assert_eq!(
            read.remotes[0].type_relationships,
            [
                RemoteTypeRelationship::object("User", "account", "public", "accounts")
                    .on("id", "user_id"),
                RemoteTypeRelationship::array("User", "orders", "shop", "orders")
                    .on("id", "user_id")
                    .on("org", "org_id"),
                RemoteTypeRelationship::aggregate("User", "orders_aggregate", "shop", "orders")
                    .on("id", "user_id")
                    .on("org", "org_id"),
            ]
        );
        assert!(read.ignored.is_empty(), "{:?}", read.ignored);
        RemoteSchemas::new(read.remotes).unwrap();
    }

    /// In both forms, and to a remote that comes later.
    #[test]
    fn a_remotes_relationships_to_remotes_are_read() {
        let field = json!({"top": {"arguments": {}, "field": {"user": {"arguments": {
            "id": "$user_id", "kind": "x", "where": {"a": {"_eq": "$org"}}}}}}});
        let new = json!({"to_remote_schema": {"remote_schema": "b", "remote_field": field,
                                              "lhs_fields": ["user_id", "org", "unused"]}});
        let old = json!({"remote_schema": "b", "remote_field": field,
                         "hasura_fields": ["user_id", "org", "unused"]});
        let mut call = Call::new("top");
        call.then("user");
        call.column("id", "user_id");
        call.value("kind", "x");
        call.template("where", &json!({"a": {"_eq": "$org"}}));
        for needed in ["org", "unused", "user_id"] {
            call.needs(needed);
        }
        let expected = RemoteToRemoteRelationship::answered_by("Order", "customer", "b", call);
        for definition in [new, old] {
            let mut first = entry("a", json!({}));
            first["remote_relationships"] = json!([{"type_name": "Order", "relationships": [
                {"name": "customer", "definition": definition}]}]);
            let read = load(json!([first, entry("b", json!({}))]));
            let [relationship] = read.remotes[0].remote_relationships.as_slice() else {
                panic!("{read:?}")
            };
            assert_eq!(format!("{relationship:?}"), format!("{expected:?}"));
            assert!(read.remotes[1].remote_relationships.is_empty());
            let [ignored] = read.ignored.as_slice() else {
                panic!("{:?}", read.ignored)
            };
            assert_eq!(ignored.remote.as_deref(), Some("a"));
            assert!(ignored.effect.contains("in part"), "{ignored}");
            RemoteSchemas::new(read.remotes).unwrap();
        }
    }

    #[test]
    fn a_source_is_this_database_as_it_is_for_tables() {
        let with = |source: &str| {
            let mut entry = entry("a", json!({}));
            entry["remote_relationships"] = json!([{"type_name": "User", "relationships": [
                {"name": "row", "definition": to_source(
                    "object", source, json!("rows"), json!({"id": "id"}))}]}]);
            json!([entry])
        };
        // The list alone, and version 2, which had no other source.
        for (metadata, is_read) in [
            (with("default"), true),
            (with("pg1"), false),
            (
                json!({"version": 2, "tables": [], "remote_schemas": with("default")}),
                true,
            ),
            (
                json!({"version": 3, "sources": [], "remote_schemas": with("default")}),
                false,
            ),
            (
                json!({"metadata": {"version": 3, "sources": [{"name": "pg1"}],
                                    "remote_schemas": with("pg1")}}),
                true,
            ),
        ] {
            let read = load(metadata.clone());
            assert_eq!(
                read.remotes[0].type_relationships.len(),
                usize::from(is_read),
                "{metadata}"
            );
            assert_eq!(read.ignored.is_empty(), is_read, "{metadata}");
        }
    }

    #[test]
    fn a_remotes_relationship_that_is_not_supported_is_left_out_and_listed() {
        let id = || json!({"id": "id"});
        for (definition, said) in [
            (
                json!({"to_remote_schema": {"remote_schema": "b", "lhs_fields": ["id"],
                                            "remote_field": {"b": {"arguments": {}}}}}),
                "no such remote schema",
            ),
            // `$other` is not among the fields given.
            (
                json!({"to_remote_schema": {"remote_schema": "a", "lhs_fields": ["id"],
                    "remote_field": {"b": {"arguments": {"id": "$other"}}}}}),
                "cannot be read",
            ),
            (
                json!({"to_remote_schema": {"lhs_fields": ["id"],
                    "remote_field": {"b": {"arguments": {}}}}}),
                "cannot be read",
            ),
            (
                json!({"to_remote_schema": {"remote_schema": "a", "lhs_fields": ["a b"],
                    "remote_field": {"b": {"arguments": {}}}}}),
                "cannot be read",
            ),
            (json!({"to_remote_schema": 1}), "cannot be read"),
            (json!({"new": {}}), "cannot be read"),
            (
                to_source("object", "ms", json!("a"), id()),
                "not PostgreSQL",
            ),
            (
                to_source("object", "pg2", json!("a"), id()),
                "no such source",
            ),
            (to_source("many", "pg1", json!("a"), id()), "cannot be read"),
            (to_source("object", "pg1", json!(1), id()), "cannot be read"),
            (
                to_source("object", "pg1", json!("a"), json!({})),
                "cannot be read",
            ),
            (
                to_source("object", "pg1", json!("a"), json!({"id": 1})),
                "cannot be read",
            ),
            (
                to_source("object", "pg1", json!("a"), json!(["id"])),
                "cannot be read",
            ),
            (
                json!({"to_source": {"relationship_type": "object", "table": "a",
                                     "field_mapping": {"id": "id"}}}),
                "cannot be read",
            ),
            (json!({"to_source": {}, "new": 1}), "cannot be read"),
            (json!(null), "cannot be read"),
        ] {
            let read = joined(json!([{"type_name": "User", "relationships": [
                {"name": "row", "definition": definition.clone()}]}]));
            assert_eq!(read.remotes[0].type_relationships, [], "{definition}");
            assert!(read.remotes[0].remote_relationships.is_empty());
            let [ignored] = read.ignored.as_slice() else {
                panic!("{definition}: {:?}", read.ignored)
            };
            assert!(ignored.effect.contains(said), "{definition}: {ignored}");
            let ignored = ignored.to_string();
            assert!(
                ignored.contains("\"a\"") && ignored.contains("\"row\" of type User"),
                "{ignored}"
            );
        }
        // Not even that far, and it costs no remote.
        for relationships in [json!({}), json!([1]), json!([{"relationships": []}])] {
            let read = joined(relationships.clone());
            assert_eq!(names(&read), ["a"]);
            assert_eq!(read.ignored.len(), 1, "{relationships}");
        }
        assert_eq!(joined(json!([])).ignored, []);
    }
}
