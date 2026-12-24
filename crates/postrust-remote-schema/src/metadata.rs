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
//! | `forward_client_headers: true` | refused: a remote that decides by the client's token would answer everyone as this server |
//! | an `x-hasura-admin-secret` header with no `x-hasura-role` beside it | refused: Hasura sends the caller's role with it, and without one the remote answers as its administrator |
//! | `type_names.mapping`, `field_names` | refused: names would not be those clients use |
//! | a `{{...}}` template in the URL or a header | refused: it would be sent as it is |
//! | a key that is not known | refused: what it would have changed is not known either |
//! | `remote_relationships` | ignored: the fields are not there |
//! | that Hasura sends session variables to every remote as headers | reported for each remote: they are not sent |
//!
//! `permissions` become [`RemoteSchema::role_schema`]s, and a remote without
//! any is open to administrators alone. That is what Hasura does with
//! `HASURA_GRAPHQL_ENABLE_REMOTE_SCHEMA_PERMISSIONS` on. With it off, its
//! default, every role has every remote; the metadata does not say which it
//! was, so the stricter is taken. Call [`RemoteSchema::roles`] or
//! [`RemoteSchema::public`] on what is returned for the other.
//!
//! Relationships from tables to a remote are under `sources` and not read.

use crate::config::RemoteSchema;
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

/// Something of a loaded remote that has no effect here.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct IgnoredSetting {
    /// The name of the remote.
    pub remote: String,
    /// The key in its entry, or what Hasura does without one.
    pub key: String,
    /// What comes of it.
    pub effect: &'static str,
}

impl fmt::Display for IgnoredSetting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "remote schema {:?}: {}: {}",
            self.remote, self.key, self.effect
        )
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
    /// is given.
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
        match refused.is_empty() {
            true => Ok(read),
            false => Err(MetadataError::Refused(refused)),
        }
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
    };
    match definition.get("forward_client_headers") {
        None | Some(Value::Null | Value::Bool(false)) => {}
        Some(Value::Bool(true)) => {
            return Err((
                "definition.forward_client_headers".to_string(),
                "is on, and client headers are not forwarded: a remote that decides by them \
                 would answer everyone alike. Turn it off if this one does not",
            ));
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
    let mut names = BTreeSet::new();
    for header in list(definition, "definition.", "headers")? {
        let header = header
            .as_object()
            .ok_or_else(|| malformed("definition.headers"))?;
        only(header, WITHIN, &["name", "value", "value_from_env"])?;
        let name =
            text(header, WITHIN, "name")?.ok_or_else(|| malformed("definition.headers.name"))?;
        names.insert(name.to_ascii_lowercase());
        remote = match (
            text(header, WITHIN, "value")?,
            text(header, WITHIN, "value_from_env")?,
        ) {
            (Some(value), None) => remote.header(name, literal(value, "definition.headers")?),
            (None, Some(variable)) => remote.header_from_env(name, variable),
            _ => return Err(malformed("definition.headers.value")),
        };
    }
    if names.contains("x-hasura-admin-secret") && !names.contains("x-hasura-role") {
        return Err((
            "definition.headers".to_string(),
            "has x-hasura-admin-secret and no x-hasura-role: the caller's role is not sent, so \
             the remote would answer everyone as its administrator. Give it the role to answer as",
        ));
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
fn ignored(entry: &Object, remote: &str) -> Vec<IgnoredSetting> {
    let setting = |key: &str, effect| IgnoredSetting {
        remote: remote.to_string(),
        key: key.to_string(),
        effect,
    };
    let mut ignored = vec![setting(
        "session variables",
        "Hasura sends them to the remote as x-hasura-* headers, and here they are not sent; a \
         remote that decides by them cannot",
    )];
    let has_relationships = match entry.get("remote_relationships") {
        None | Some(Value::Null) => false,
        Some(Value::Array(list)) => !list.is_empty(),
        Some(_) => true,
    };
    if has_relationships {
        ignored.push(setting(
            "remote_relationships",
            "the fields they add to the remote's types are not there",
        ));
    }
    ignored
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
                "forward_client_headers": false,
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
        assert_eq!(read.ignored.len(), 1, "{:?}", read.ignored);
        assert_eq!(read.ignored[0].key, "session variables");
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
        assert!(!remote.public && remote.roles.is_empty() && remote.role_schemas.is_empty());
        RemoteSchemas::new(read.remotes).unwrap();
    }

    #[test]
    fn what_would_not_be_as_it_was_is_refused_by_remote_and_key() {
        for (extra, key) in [
            (
                json!({"forward_client_headers": true}),
                "definition.forward_client_headers",
            ),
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
            (
                json!({"headers": [{"name": "X-Hasura-Admin-Secret", "value": "SECRET"}]}),
                "definition.headers",
            ),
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
        // With a role of its own the other Hasura is nobody's administrator.
        let _ = load(json!([entry(
            "a",
            json!({"headers": [{"name": "x-hasura-admin-secret", "value": "s"},
                               {"name": "x-hasura-role", "value": "user"}]})
        )]));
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

    #[test]
    fn relationships_are_reported_and_cost_no_remote() {
        let mut entry = entry("a", json!({}));
        entry["remote_relationships"] = json!([{"type_name": "User", "relationships": []}]);
        let read = load(json!([entry]));
        assert_eq!(names(&read), ["a"]);
        let keys: Vec<&str> = read.ignored.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(keys, ["session variables", "remote_relationships"]);
        assert!(read.ignored[1].to_string().contains("\"a\""));
    }
}
