//! Reading actions out of exported Hasura metadata.
//!
//! [`Action::from_hasura_metadata`] reads the `actions` and `custom_types`
//! sections. What it does with something this crate does not have follows one
//! rule: nothing is ever run in another way than it was in Hasura. What
//! cannot be is left out and listed in [`HasuraActions::ignored`], if what it
//! is can be told and leaving it out gives nobody anything. If it cannot be
//! told, nothing is loaded and the error names each entry and the key.
//!
//! | what is found | what happens |
//! |---|---|
//! | `request_transform`, `response_transform`, of version 1 or 2 | read, as [`RequestTransform`] and [`ResponseTransform`] |
//! | `content_type` in a `request_transform`, other than `application/json` | listed: it has no effect in Hasura either, which sends `application/json` unless `request_headers` says otherwise |
//! | `relationships` on an object type, to a table of another source | refused |
//! | a type that is not declared | taken to be a column type of the tables, and listed |
//! | a key that is not known | refused: what it would have changed is not known either |

use crate::config::{Action, ActionKind};
use crate::custom::{
    is_built_in, parse_type, CustomType, EnumType, EnumValue, InputType, ObjectType, ScalarType,
    TableRelationship, Written,
};
use crate::headers::{plain, IGNORED_BY_HASURA};
use crate::transform::{RequestTransform, ResponseTransform};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

/// The actions in a metadata document, and the types they name.
#[derive(Debug, Clone)]
#[non_exhaustive]
#[must_use = "`ignored` lists what is not as it was in Hasura"]
pub struct HasuraActions {
    /// Those that can be served, in the document's order.
    pub actions: Vec<Action>,
    /// Every custom type, for [`Actions::new`](crate::Actions::new).
    pub types: Vec<CustomType>,
    /// What was left out, or needs a look.
    pub ignored: Vec<IgnoredSetting>,
}

/// Something in the document that is not here as it was in Hasura.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct IgnoredSetting {
    /// The action or the custom type it is about, `action "login"`.
    pub entry: String,
    /// The key in its entry.
    pub key: String,
    /// What comes of it.
    pub effect: &'static str,
}

impl fmt::Display for IgnoredSetting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}: {}", self.entry, self.key, self.effect)
    }
}

/// An entry that cannot be read. No message repeats a URL or a header's
/// value.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RefusedEntry {
    /// The action or the custom type, `action "login"`.
    pub entry: String,
    /// The key it is refused for, from its entry down.
    pub key: String,
    /// Why.
    pub reason: &'static str,
}

impl fmt::Display for RefusedEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {} {}", self.entry, self.key, self.reason)
    }
}

/// Why no action was loaded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MetadataError {
    /// Not metadata, or not in a shape that can be walked. Fatal rather than
    /// read as "no actions", which an error reply saved to a file would be.
    #[error("this is not Hasura metadata: {0}")]
    Shape(String),
    /// Every entry that cannot be read, each with the first thing it is
    /// refused for.
    #[error("actions that cannot be loaded: {}", list_of(.0))]
    Refused(Vec<RefusedEntry>),
}

fn list_of(refused: &[RefusedEntry]) -> String {
    let each: Vec<String> = refused.iter().map(ToString::to_string).collect();
    each.join("; ")
}

const UNKNOWN: &str = "is not supported";
const MALFORMED: &str = "is missing or malformed";

/// What a list of ignored headers that is shorter than Hasura's own comes to.
const FORWARDS_LESS: (&str, &str) = (
    "definition.ignored_client_headers",
    "headers about the client's own request are not sent on, though they are not listed",
);

const NO_CONTENT_TYPE: (&str, &str) = (
    "definition.request_transform.content_type",
    "it has no effect, as in Hasura: a Content-Type other than application/json is given in \
     request_headers",
);

/// What an entry has that is not as it was in Hasura: the key, and what comes
/// of it.
type Notes = Vec<(&'static str, &'static str)>;

/// A key and what is wrong with it.
type Refusal = (String, &'static str);
type Object = Map<String, Value>;

impl Action {
    /// The actions in exported Hasura metadata, with their permissions, and
    /// the custom types.
    ///
    /// Reads a whole export of version 2 or 3, with or without the
    /// `{"metadata": ...}` that `export_metadata` answers with, or an object
    /// with `actions` and `custom_types` alone, as `actions.yaml` is.
    ///
    /// Look at [`HasuraActions::ignored`]. The
    /// [module documentation](crate::metadata) says what is left out and what
    /// is refused. The environment is not read and the types are not put
    /// together here: [`Actions::new`](crate::Actions::new) does both.
    ///
    /// ```
    /// use postrust_actions::{Action, Actions};
    ///
    /// let metadata = serde_json::json!({
    ///     "actions": [{
    ///         "name": "login",
    ///         "definition": {
    ///             "kind": "synchronous",
    ///             "handler": "https://auth.example.com/login",
    ///             "arguments": [{"name": "email", "type": "String!"}],
    ///             "output_type": "Session"
    ///         },
    ///         "permissions": [{"role": "anonymous"}]
    ///     }],
    ///     "custom_types": {
    ///         "objects": [{"name": "Session", "fields": [{"name": "token", "type": "String!"}]}]
    ///     }
    /// });
    /// let read = Action::from_hasura_metadata(&metadata)?;
    /// for ignored in &read.ignored {
    ///     eprintln!("{ignored}");
    /// }
    /// let plugin = Actions::new(read.actions, read.types)?;
    /// # let _ = plugin;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn from_hasura_metadata(metadata: &Value) -> Result<HasuraActions, MetadataError> {
        let document = document(metadata)?;
        let mut read = HasuraActions {
            actions: Vec::new(),
            types: Vec::new(),
            ignored: Vec::new(),
        };
        let mut refused = Vec::new();
        // The types named by what is loaded, to find those nobody declared.
        let mut named = BTreeSet::new();

        let nothing = Object::new();
        let types = object(document, "", "custom_types")
            .map_err(|_| shape("custom_types is not an object"))?
            .unwrap_or(&nothing);
        if let Some(key) = unknown(types, &["scalars", "enums", "input_objects", "objects"]) {
            return Err(shape(&format!("custom_types.{key} is not supported")));
        }
        for (key, is) in [
            ("scalars", Is::Scalar),
            ("enums", Is::Enum),
            ("input_objects", Is::Input),
            ("objects", Is::Object),
        ] {
            let entries = list(types, "", key)
                .map_err(|_| shape(&format!("custom_types.{key} is not a list")))?;
            for entry in entries {
                let entry = entry.as_object().ok_or_else(|| {
                    shape(&format!("an entry of custom_types.{key} is no object"))
                })?;
                let label = label("custom type", entry);
                match custom_type(entry, is, &mut named) {
                    // Hasura has these whether or not they are declared.
                    Ok(ty) if is == Is::Scalar && is_built_in(ty.name()) => {}
                    Ok(ty) => read.types.push(ty),
                    Err((key, reason)) => refused.push(RefusedEntry {
                        entry: label.clone(),
                        key,
                        reason,
                    }),
                }
            }
        }

        for entry in list(document, "", "actions").map_err(|_| shape("actions is not a list"))? {
            let entry = entry
                .as_object()
                .ok_or_else(|| shape("an entry of actions is not an object"))?;
            let label = label("action", entry);
            match action(entry, &mut named) {
                Ok((action, notes)) => {
                    read.actions.push(action);
                    let notes = notes.into_iter().map(|(key, effect)| IgnoredSetting {
                        entry: label.clone(),
                        key: key.to_string(),
                        effect,
                    });
                    read.ignored.extend(notes);
                }
                Err((key, reason)) => refused.push(RefusedEntry {
                    entry: label,
                    key,
                    reason,
                }),
            }
        }
        if !refused.is_empty() {
            return Err(MetadataError::Refused(refused));
        }

        // An inherited role may do what any role it is made of may: Hasura's
        // rule for what is permitted or not, with nothing to combine. Until
        // nothing changes, for one made of another that is inherited.
        let inherited = inherited_roles(document)?;
        loop {
            let mut grew = false;
            for action in &mut read.actions {
                for (role, of) in &inherited {
                    if !action.roles.contains(role) && of.iter().any(|r| action.roles.contains(r)) {
                        action.roles.insert(role.clone());
                        grew = true;
                    }
                }
            }
            if !grew {
                break;
            }
        }

        // Hasura lets an action name a column type of its database without
        // declaring it, and exports only metadata in which every other type is
        // declared.
        for ty in &read.types {
            named.remove(ty.name());
        }
        for name in named {
            read.ignored.push(IgnoredSetting {
                entry: format!("type {name:?}"),
                key: "custom_types".to_string(),
                effect: "it is not declared, and taken to be a column type: a role given an \
                         action that names it needs a table with such a column, or is served \
                         nothing",
            });
            read.types.push(ScalarType::of_tables(name).into());
        }
        Ok(read)
    }
}

/// Each inherited role of the document, and the roles it is made of.
fn inherited_roles(document: &Object) -> Result<Vec<(String, Vec<String>)>, MetadataError> {
    const WRONG: &str = "an entry of inherited_roles is not a role_name and a role_set of names";
    let entries = match document.get("inherited_roles") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(entries)) => entries,
        Some(_) => return Err(shape("inherited_roles is not a list")),
    };
    entries
        .iter()
        .map(|entry| {
            let name = entry.get("role_name").and_then(Value::as_str);
            let of = entry.get("role_set").and_then(Value::as_array);
            let (Some(name), Some(of)) = (name, of) else {
                return Err(shape(WRONG));
            };
            let of = of
                .iter()
                .map(|role| {
                    role.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| shape(WRONG))
                })
                .collect::<Result<_, _>>()?;
            Ok((name.to_string(), of))
        })
        .collect()
}

fn shape(message: &str) -> MetadataError {
    MetadataError::Shape(message.to_string())
}

fn document(metadata: &Value) -> Result<&Object, MetadataError> {
    let map = metadata
        .get("metadata")
        .unwrap_or(metadata)
        .as_object()
        .ok_or_else(|| shape("it is not an object"))?;
    match map.get("version") {
        Some(version) if !matches!(version.as_u64(), Some(1..=3)) => {
            Err(shape("its version is not 1, 2 or 3"))
        }
        None if !["sources", "tables", "actions", "custom_types"]
            .iter()
            .any(|key| map.contains_key(*key)) =>
        {
            Err(shape(
                "it has no version, sources, tables, actions or custom_types",
            ))
        }
        _ => Ok(map),
    }
}

/// What an entry is called in a message.
fn label(what: &str, entry: &Object) -> String {
    match entry.get("name").and_then(Value::as_str) {
        Some(name) => format!("{what} {name:?}"),
        None => format!("{what} (unnamed)"),
    }
}

/// One entry of `actions`, in full or not at all, and what about it is not as
/// it was.
fn action(entry: &Object, named: &mut BTreeSet<String>) -> Result<(Action, Notes), Refusal> {
    only(entry, "", &["name", "comment", "definition", "permissions"])?;
    let name = needed(entry, "", "name")?;

    const WITHIN: &str = "definition.";
    let definition = object(entry, "", "definition")?.ok_or_else(|| malformed("definition"))?;
    let known = [
        "type",
        "kind",
        "handler",
        "arguments",
        "output_type",
        "headers",
        "forward_client_headers",
        "ignored_client_headers",
        "timeout",
        "request_transform",
        "response_transform",
    ];
    only(definition, WITHIN, &known)?;
    let kind = match text(definition, WITHIN, "type")? {
        None | Some("mutation") => match text(definition, WITHIN, "kind")? {
            None | Some("synchronous") => ActionKind::Mutation,
            Some("asynchronous") => ActionKind::Asynchronous,
            Some(_) => return Err(malformed("definition.kind")),
        },
        // A query has no kind in Hasura, which passes over one it finds.
        Some("query") => ActionKind::Query,
        Some(_) => return Err(malformed("definition.type")),
    };
    let handler = needed(definition, WITHIN, "handler")?;
    let output = needed(definition, WITHIN, "output_type")?;
    note(output, "definition.output_type", named)?;
    let mut action = Action::new(kind, name.to_string(), handler.to_string()).returns(output);

    for argument in written(definition, WITHIN, "arguments", named)? {
        action = action.argument_written(argument);
    }
    if let Some(comment) = text(entry, "", "comment")? {
        action = action.comment(comment);
    }
    if let Some(seconds) = given(definition, "timeout") {
        let seconds = seconds
            .as_u64()
            .ok_or_else(|| malformed("definition.timeout"))?;
        action = action.timeout(Duration::from_secs(seconds));
    }
    action = headers(action, definition)?;
    let forwards = match given(definition, "forward_client_headers") {
        None => false,
        Some(Value::Bool(forwards)) => *forwards,
        Some(_) => return Err(malformed("definition.forward_client_headers")),
    };
    if forwards {
        action = action.forward_client_headers();
    }
    let mut notes = Notes::new();
    if given(definition, "ignored_client_headers").is_some() {
        let mut ignored = BTreeSet::new();
        for name in list(definition, WITHIN, "ignored_client_headers")? {
            let name = name
                .as_str()
                .ok_or_else(|| malformed("definition.ignored_client_headers"))?;
            ignored.insert(plain(name));
        }
        // Hasura's own list is what it has where none is given, so one that
        // lacks some of it sends more on.
        if forwards && !IGNORED_BY_HASURA.iter().all(|name| ignored.contains(*name)) {
            notes.push(FORWARDS_LESS);
        }
        action = action.ignore_client_headers(ignored);
    }

    if let Some(transform) = object(definition, WITHIN, "request_transform")? {
        if given(transform, "content_type").is_some_and(|is| is != "application/json") {
            notes.push(NO_CONTENT_TYPE);
        }
        action = action.request_transform(request_transform(transform)?);
    }
    if let Some(transform) = object(definition, WITHIN, "response_transform")? {
        action = action.response_transform(response_transform(transform)?);
    }

    for permission in list(entry, "", "permissions")? {
        const WITHIN: &str = "permissions.";
        let permission = permission
            .as_object()
            .ok_or_else(|| malformed("permissions"))?;
        only(permission, WITHIN, &["role", "comment"])?;
        action = action.roles([needed(permission, WITHIN, "role")?]);
    }
    Ok((action, notes))
}

/// The `version` of a transform, once it is seen to be of the one template
/// engine there is.
fn version(transform: &Object, within: &str) -> Result<u64, Refusal> {
    match text(transform, within, "template_engine")? {
        None | Some("Kriti") => {}
        Some(_) => return Err((format!("{within}template_engine"), UNKNOWN)),
    }
    match given(transform, "version") {
        None => Ok(1),
        Some(version) => version
            .as_u64()
            .filter(|version| matches!(version, 1 | 2))
            .ok_or_else(|| malformed(&format!("{within}version"))),
    }
}

/// What a transform makes of a body.
enum Body<'t> {
    Template(&'t str),
    Form(Vec<(&'t str, &'t str)>),
    Remove,
}

/// The `body` of a transform. In version 1 it is the template of a JSON value,
/// and in version 2 an object that says what to do.
fn body<'t>(transform: &'t Object, within: &str) -> Result<Option<Body<'t>>, Refusal> {
    if version(transform, within)? == 1 {
        return Ok(text(transform, within, "body")?.map(Body::Template));
    }
    let Some(body) = object(transform, within, "body")? else {
        return Ok(None);
    };
    let within = &format!("{within}body.");
    only(body, within, &["action", "template", "form_template"])?;
    Ok(Some(match needed(body, within, "action")? {
        "remove" => Body::Remove,
        "transform" => Body::Template(needed(body, within, "template")?),
        "x_www_form_urlencoded" => {
            let key = "form_template";
            let fields = texts(body, within, key)?;
            Body::Form(fields.ok_or_else(|| malformed(&format!("{within}{key}")))?)
        }
        _ => return Err((format!("{within}action"), UNKNOWN)),
    }))
}

/// An object whose every value is text.
fn texts<'t>(
    of: &'t Object,
    within: &str,
    key: &str,
) -> Result<Option<Vec<(&'t str, &'t str)>>, Refusal> {
    let Some(all) = object(of, within, key)? else {
        return Ok(None);
    };
    let text = |(name, value): (&'t String, &'t Value)| Some((name.as_str(), value.as_str()?));
    let all: Option<_> = all.iter().map(text).collect();
    all.map(Some)
        .ok_or_else(|| malformed(&format!("{within}{key}")))
}

fn request_transform(of: &Object) -> Result<RequestTransform, Refusal> {
    const WITHIN: &str = "definition.request_transform.";
    let known = [
        "version",
        "template_engine",
        "method",
        "url",
        "query_params",
        "body",
        "content_type",
        "request_headers",
    ];
    only(of, WITHIN, &known)?;
    text(of, WITHIN, "content_type")?;
    let mut transform = RequestTransform::new();
    if let Some(method) = text(of, WITHIN, "method")? {
        transform = transform.method(method);
    }
    if let Some(url) = text(of, WITHIN, "url")? {
        transform = transform.url(url);
    }
    match given(of, "query_params") {
        None => {}
        Some(Value::String(template)) => transform = transform.query_string(template),
        Some(Value::Object(all)) => {
            // One with nothing in it takes the handler's away all the same.
            transform = transform.without_query();
            for (name, value) in all {
                let value = match value {
                    Value::Null => None,
                    Value::String(value) => Some(value.clone()),
                    _ => return Err(malformed(&format!("{WITHIN}query_params"))),
                };
                transform = transform.query_written(name.clone(), value);
            }
        }
        Some(_) => return Err(malformed(&format!("{WITHIN}query_params"))),
    }
    transform = match body(of, WITHIN)? {
        None => transform,
        Some(Body::Remove) => transform.remove_body(),
        Some(Body::Template(template)) => transform.body(template),
        Some(Body::Form(fields)) => transform.whole_form(&fields),
    };
    if let Some(headers) = object(of, WITHIN, "request_headers")? {
        const WITHIN: &str = "definition.request_transform.request_headers.";
        only(headers, WITHIN, &["add_headers", "remove_headers"])?;
        for (name, value) in texts(headers, WITHIN, "add_headers")?.unwrap_or_default() {
            transform = transform.header(name, value);
        }
        for name in list(headers, WITHIN, "remove_headers")? {
            let name = name.as_str();
            let name = name.ok_or_else(|| malformed(&format!("{WITHIN}remove_headers")))?;
            transform = transform.remove_header(name);
        }
    }
    Ok(transform)
}

fn response_transform(of: &Object) -> Result<ResponseTransform, Refusal> {
    const WITHIN: &str = "definition.response_transform.";
    only(of, WITHIN, &["version", "template_engine", "body"])?;
    let transform = ResponseTransform::new();
    Ok(match body(of, WITHIN)? {
        None => transform,
        Some(Body::Remove) => transform.remove_body(),
        Some(Body::Template(template)) => transform.body(template),
        Some(Body::Form(fields)) => transform.whole_form(&fields),
    })
}

fn headers(mut action: Action, definition: &Object) -> Result<Action, Refusal> {
    const WITHIN: &str = "definition.headers.";
    for header in list(definition, "definition.", "headers")? {
        let header = header
            .as_object()
            .ok_or_else(|| malformed("definition.headers"))?;
        only(header, WITHIN, &["name", "value", "value_from_env"])?;
        let name = needed(header, WITHIN, "name")?;
        let source = (
            text(header, WITHIN, "value")?,
            text(header, WITHIN, "value_from_env")?,
        );
        // Hasura puts its own before one that is configured.
        if name.eq_ignore_ascii_case("content-type") {
            continue;
        }
        action = match source {
            (Some(value), None) => action.header(name, value),
            (None, Some(variable)) => action.header_from_env(name, variable),
            _ => return Err(malformed("definition.headers.value")),
        };
    }
    Ok(action)
}

/// Which list of `custom_types` an entry is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Is {
    Scalar,
    Enum,
    Input,
    Object,
}

fn custom_type(
    entry: &Object,
    is: Is,
    named: &mut BTreeSet<String>,
) -> Result<CustomType, Refusal> {
    let known: &[&str] = match is {
        Is::Scalar => &["name", "description"],
        Is::Enum => &["name", "description", "values"],
        Is::Input => &["name", "description", "fields"],
        Is::Object => &["name", "description", "fields", "relationships"],
    };
    only(entry, "", known)?;
    let name = needed(entry, "", "name")?.to_string();
    let description = text(entry, "", "description")?.map(str::to_string);
    Ok(match is {
        Is::Scalar => CustomType::Scalar(ScalarType {
            name,
            description,
            of_tables: false,
        }),
        Is::Input => CustomType::Input(InputType {
            name,
            description,
            fields: written(entry, "", "fields", named)?,
        }),
        Is::Object => CustomType::Object(ObjectType {
            name,
            description,
            fields: written(entry, "", "fields", named)?,
            relationships: relationships(entry)?,
        }),
        Is::Enum => {
            let mut values = Vec::new();
            for value in list(entry, "", "values")? {
                let value = value.as_object().ok_or_else(|| malformed("values"))?;
                const WITHIN: &str = "values.";
                only(value, WITHIN, &["value", "description", "is_deprecated"])?;
                values.push(EnumValue {
                    name: needed(value, WITHIN, "value")?.to_string(),
                    description: text(value, WITHIN, "description")?.map(str::to_string),
                    is_deprecated: match given(value, "is_deprecated") {
                        None => false,
                        Some(Value::Bool(is)) => *is,
                        Some(_) => return Err(malformed("values.is_deprecated")),
                    },
                });
            }
            CustomType::Enum(EnumType {
                name,
                description,
                values,
            })
        }
    })
}

/// The relationships of an object type to tables.
///
/// `remote_table` is a name in the `public` schema or `{schema, name}`. A
/// relationship that cannot be read whole is refused: a join on fewer columns
/// than Hasura's would answer rows Hasura's does not.
fn relationships(entry: &Object) -> Result<Vec<TableRelationship>, Refusal> {
    const WITHIN: &str = "relationships.";
    let mut read = Vec::new();
    for relationship in list(entry, "", "relationships")? {
        let relationship = relationship
            .as_object()
            .ok_or_else(|| malformed("relationships"))?;
        only(
            relationship,
            WITHIN,
            &["name", "type", "remote_table", "field_mapping", "source"],
        )?;
        // One database is served here, and Hasura's name for its first is
        // "default". Another source's table is not this one's.
        if text(relationship, WITHIN, "source")?.is_some_and(|source| source != "default") {
            return Err(("relationships.source".to_string(), UNKNOWN));
        }
        let name = needed(relationship, WITHIN, "name")?;
        let (schema, table) = match given(relationship, "remote_table") {
            Some(Value::String(table)) => ("public", table.as_str()),
            Some(Value::Object(table)) => {
                const WITHIN: &str = "relationships.remote_table.";
                only(table, WITHIN, &["schema", "name"])?;
                (
                    text(table, WITHIN, "schema")?.unwrap_or("public"),
                    needed(table, WITHIN, "name")?,
                )
            }
            _ => return Err(malformed("relationships.remote_table")),
        };
        let mut found = match needed(relationship, WITHIN, "type")? {
            "object" => TableRelationship::object(name, schema, table),
            "array" => TableRelationship::array(name, schema, table),
            _ => return Err(malformed("relationships.type")),
        };
        let mapping = given(relationship, "field_mapping")
            .and_then(Value::as_object)
            .ok_or_else(|| malformed("relationships.field_mapping"))?;
        for (field, column) in mapping {
            let column = column
                .as_str()
                .ok_or_else(|| malformed("relationships.field_mapping"))?;
            found = found.on(field, column);
        }
        read.push(found);
    }
    Ok(read)
}

/// A list of arguments or fields: a name, a type and a description each.
fn written(
    of: &Object,
    within: &str,
    key: &str,
    named: &mut BTreeSet<String>,
) -> Result<Vec<Written>, Refusal> {
    let place = format!("{within}{key}");
    let within = format!("{place}.");
    let mut all = Vec::new();
    for entry in list(of, "", key).map_err(|_| malformed(&place))? {
        let entry = entry.as_object().ok_or_else(|| malformed(&place))?;
        only(entry, &within, &["name", "type", "description"])?;
        let ty = needed(entry, &within, "type")?;
        note(ty, &format!("{within}type"), named)?;
        all.push(Written {
            name: needed(entry, &within, "name")?.to_string(),
            ty: ty.to_string(),
            description: text(entry, &within, "description")?.map(str::to_string),
        });
    }
    Ok(all)
}

/// Remember the name in the type `written`, unless every schema has it.
fn note(written: &str, key: &str, named: &mut BTreeSet<String>) -> Result<(), Refusal> {
    let ty = parse_type(written).map_err(|_| malformed(key))?;
    if !is_built_in(ty.type_name()) {
        named.insert(ty.type_name().to_string());
    }
    Ok(())
}

fn malformed(key: &str) -> Refusal {
    (key.to_string(), MALFORMED)
}

/// A key of `of` that is not `known`. A null is how an export may write a
/// setting that was never given.
fn unknown<'a>(of: &'a Object, known: &[&str]) -> Option<&'a str> {
    of.iter()
        .find(|(key, value)| !value.is_null() && !known.contains(&key.as_str()))
        .map(|(key, _)| key.as_str())
}

fn only(of: &Object, within: &str, known: &[&str]) -> Result<(), Refusal> {
    match unknown(of, known) {
        Some(key) => Err((format!("{within}{key}"), UNKNOWN)),
        None => Ok(()),
    }
}

fn given<'a>(of: &'a Object, key: &str) -> Option<&'a Value> {
    of.get(key).filter(|value| !value.is_null())
}

fn text<'a>(of: &'a Object, within: &str, key: &str) -> Result<Option<&'a str>, Refusal> {
    match given(of, key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(malformed(&format!("{within}{key}"))),
    }
}

fn needed<'a>(of: &'a Object, within: &str, key: &str) -> Result<&'a str, Refusal> {
    text(of, within, key)?.ok_or_else(|| malformed(&format!("{within}{key}")))
}

fn object<'a>(of: &'a Object, within: &str, key: &str) -> Result<Option<&'a Object>, Refusal> {
    match given(of, key) {
        None => Ok(None),
        Some(Value::Object(map)) => Ok(Some(map)),
        Some(_) => Err(malformed(&format!("{within}{key}"))),
    }
}

fn list<'a>(of: &'a Object, within: &str, key: &str) -> Result<&'a [Value], Refusal> {
    match given(of, key) {
        None => Ok(&[]),
        Some(Value::Array(list)) => Ok(list),
        Some(_) => Err(malformed(&format!("{within}{key}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Actions, DEFAULT_TIMEOUT};
    use pretty_assertions::assert_eq;
    use serde_json::json;

    /// An action, with `extra` laid over its definition.
    fn entry(name: &str, extra: Value) -> Value {
        let mut definition = json!({"handler": "https://example.com/a", "output_type": "Int"});
        definition
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        json!({"name": name, "definition": definition})
    }

    fn read(metadata: Value) -> HasuraActions {
        Action::from_hasura_metadata(&metadata).unwrap()
    }

    fn ignored(read: &HasuraActions) -> Vec<String> {
        read.ignored.iter().map(ToString::to_string).collect()
    }

    fn refused(metadata: Value) -> String {
        Action::from_hasura_metadata(&metadata)
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn everything_an_entry_has_is_read() {
        let metadata = json!({"metadata": {"version": 3, "sources": [], "actions": [{
            "name": "login",
            "comment": "Log in",
            "definition": {
                "type": "mutation",
                "kind": "synchronous",
                "handler": "https://example.com/login",
                "arguments": [
                    {"name": "email", "type": "String!", "description": "Where to"},
                    {"name": "how", "type": "Options"}
                ],
                "output_type": "[Session!]",
                "headers": [
                    {"name": "x-a", "value": "b"},
                    {"name": "Content-Type", "value": "application/json"}
                ],
                "forward_client_headers": true,
                "timeout": 7,
                "request_transform": null
            },
            "permissions": [{"role": "user"}, {"role": "anonymous", "comment": "all"}]
        }], "custom_types": {
            "scalars": [{"name": "Any"}, {"name": "String"}],
            "enums": [{"name": "Color", "values": [
                {"value": "RED", "description": "r", "is_deprecated": true}]}],
            "input_objects": [{"name": "Options", "description": "o", "fields": [
                {"name": "color", "type": "Color"}]}],
            "objects": [{"name": "Session", "fields": [{"name": "any", "type": "Any"}]}]
        }}});
        let read = read(metadata);
        assert_eq!(ignored(&read), [""; 0]);
        let names: Vec<_> = read.types.iter().map(CustomType::name).collect();
        assert_eq!(names, ["Any", "Color", "Options", "Session"]);
        let action = &read.actions[0];
        assert_eq!(action.kind, ActionKind::Mutation);
        assert_eq!(action.comment.as_deref(), Some("Log in"));
        assert_eq!(action.timeout, Duration::from_secs(7));
        assert!(action.client_headers);
        assert!(action.allows(Some("user")) && action.allows(Some("anonymous")));
        assert!(!action.allows(Some("other")) && !action.allows(None));
        Actions::new(read.actions, read.types).unwrap();
    }

    #[test]
    fn the_defaults_are_hasuras() {
        let read = read(json!({"actions": [
            entry("a", json!({})),
            entry("b", json!({"type": "query", "kind": "asynchronous"})),
        ]}));
        assert_eq!(ignored(&read), [""; 0]);
        assert_eq!(read.actions[0].kind, ActionKind::Mutation);
        assert_eq!(read.actions[0].timeout, DEFAULT_TIMEOUT);
        assert!(!read.actions[0].client_headers);
        assert!(!read.actions[0].allows(Some("user")));
        assert_eq!(read.actions[1].kind, ActionKind::Query);
    }

    #[test]
    fn an_asynchronous_action_is_read() {
        let read = read(json!({"actions": [
            entry("later", json!({"type": "mutation", "kind": "asynchronous"})),
        ]}));
        assert_eq!(read.actions[0].kind, ActionKind::Asynchronous);
        let ignored = ignored(&read);
        assert!(ignored.is_empty(), "{ignored:#?}");
        Actions::new(read.actions, read.types).unwrap();
    }

    #[test]
    fn a_relationship_to_a_table_is_read() {
        let read = read(json!({"actions": [
            entry("plain", json!({"output_type": "User"})),
        ], "custom_types": {"objects": [{
            "name": "User",
            "fields": [{"name": "id", "type": "Int!"}],
            "relationships": [{"name": "orders", "type": "array",
                "remote_table": {"schema": "shop", "name": "orders"},
                "field_mapping": {"id": "user_id"}}]
        }]}}));
        let Some(CustomType::Object(user)) = read.types.first() else {
            panic!("{:?}", read.types);
        };
        assert_eq!(
            user.relationships,
            [TableRelationship::array("orders", "shop", "orders").on("id", "user_id")]
        );
        assert_eq!(ignored(&read), [""; 0]);
        Actions::new(read.actions, read.types).unwrap();
    }

    #[test]
    fn transforms_are_read_in_both_versions() {
        let read = read(json!({"actions": [
            entry("console", json!({
                "request_transform": {
                    "version": 2, "template_engine": "Kriti", "method": "PATCH",
                    "url": "{{$base_url}}/{{$body.input.id}}",
                    "query_params": {"a": "{{$body.input.id}}", "b": null},
                    "body": {"action": "transform", "template": "{{$body.input}}"},
                    "content_type": "application/json",
                    "request_headers": {"add_headers": {"x-a": "1"},
                                        "remove_headers": ["content-type"]}},
                "response_transform": {
                    "version": 2, "template_engine": "Kriti",
                    "body": {"action": "transform", "template": "{{$body.id}}"}}})),
            entry("first", json!({
                "kind": "asynchronous",
                "request_transform": {"body": "{{$body.input}}", "query_params": "a=1"},
                "response_transform": {"version": 1, "template_engine": null, "body": "$body"}})),
            entry("form", json!({
                "request_transform": {"version": 2, "content_type": "application/x-www-form-urlencoded",
                    "body": {"action": "x_www_form_urlencoded", "form_template": {"a": "1"}}},
                "response_transform": {"version": 2, "body": {"action": "remove"}}})),
            entry("bare", json!({"request_transform": {"version": 2},
                                 "response_transform": {"version": 2}})),
        ]}));
        let ignored = ignored(&read);
        assert_eq!(ignored.len(), 1, "{ignored:#?}");
        let start = "action \"form\": definition.request_transform.content_type: ";
        assert!(ignored[0].starts_with(start), "{}", ignored[0]);
        assert_eq!(read.actions.len(), 4);
        Actions::new(read.actions, read.types).unwrap();
    }

    #[test]
    fn a_transform_that_cannot_be_read_is_refused_by_its_key() {
        for (which, transform, key) in [
            ("request", json!({"version": 3}), "version"),
            (
                "request",
                json!({"version": 2, "template_engine": "Jinja"}),
                "template_engine",
            ),
            ("request", json!({"version": 2, "surprise": 1}), "surprise"),
            ("request", json!({"version": 2, "method": 1}), "method"),
            ("request", json!({"version": 2, "url": {}}), "url"),
            (
                "request",
                json!({"version": 2, "content_type": 1}),
                "content_type",
            ),
            (
                "request",
                json!({"version": 2, "query_params": {"a": 1}}),
                "query_params",
            ),
            (
                "request",
                json!({"version": 2, "query_params": []}),
                "query_params",
            ),
            // Each version has a body of its own shape.
            ("request", json!({"version": 2, "body": "{}"}), "body"),
            ("request", json!({"body": {"action": "remove"}}), "body"),
            (
                "request",
                json!({"version": 2, "body": {"action": "bake"}}),
                "body.action",
            ),
            (
                "request",
                json!({"version": 2, "body": {"action": "transform"}}),
                "body.template",
            ),
            (
                "request",
                json!({"version": 2, "body": {"action": "x_www_form_urlencoded"}}),
                "body.form_template",
            ),
            (
                "request",
                json!({"version": 2, "body": {"action": "remove", "x": 1}}),
                "body.x",
            ),
            (
                "request",
                json!({"request_headers": {"add_headers": {"a": 1}}}),
                "request_headers.add_headers",
            ),
            (
                "request",
                json!({"request_headers": {"remove_headers": [1]}}),
                "request_headers.remove_headers",
            ),
            (
                "request",
                json!({"request_headers": {"x": 1}}),
                "request_headers.x",
            ),
            ("response", json!({"version": 2, "url": "a"}), "url"),
            ("response", json!({"version": 0}), "version"),
        ] {
            let named = format!("{which}_transform");
            let message = refused(json!({"actions": [entry("a", json!({&named: transform}))]}));
            let key = format!("definition.{named}.{key} ");
            assert!(message.contains(&key), "{key}: {message}");
        }
    }

    #[test]
    fn a_type_nobody_declared_is_a_column_type_and_is_listed() {
        let read = read(json!({"actions": [entry("a", json!({
            "output_type": "[uuid!]",
            "arguments": [{"name": "at", "type": "timestamptz"}, {"name": "id", "type": "uuid"}]
        }))]}));
        let names: Vec<_> = read.types.iter().map(CustomType::name).collect();
        assert_eq!(names, ["timestamptz", "uuid"]);
        assert_eq!(read.ignored.len(), 2);
        Actions::new(read.actions, read.types).unwrap();
    }

    #[test]
    fn a_shorter_list_of_ignored_headers_is_listed_where_it_matters() {
        let listed = |forwards: bool, names: Value| {
            let extra = json!({"forward_client_headers": forwards,
                               "ignored_client_headers": names});
            read(json!({"actions": [entry("a", extra)]})).ignored.len()
        };
        let mut names = IGNORED_BY_HASURA.to_vec();
        names.push("Cookie");
        assert_eq!(listed(true, json!(names)), 0);
        assert_eq!(listed(true, json!(["Cookie"])), 1);
        assert_eq!(listed(false, json!(["Cookie"])), 0);
    }

    #[test]
    fn what_cannot_be_read_is_refused_by_its_key_and_all_at_once() {
        let message = refused(json!({"actions": [
            entry("a", json!({"surprise": 1})),
            entry("b", json!({"handler": null})),
            entry("c", json!({"kind": "sometimes"})),
            entry("d", json!({"timeout": -1})),
            entry("e", json!({"headers": [{"name": "x", "value": "secret", "value_from_env": "Y"}]})),
            entry("f", json!({"arguments": [{"name": "x", "type": "[Int"}]})),
            {"name": "g", "definition": {"handler": "h", "output_type": "Int"},
             "permissions": [{"role": "user", "filter": {}}]},
            {"definition": {}},
        ]}));
        for expected in [
            "action \"a\": definition.surprise is not supported",
            "action \"b\": definition.handler is missing or malformed",
            "action \"c\": definition.kind",
            "action \"d\": definition.timeout",
            "action \"e\": definition.headers.value",
            "action \"f\": definition.arguments.type",
            "action \"g\": permissions.filter is not supported",
            "action (unnamed): name",
        ] {
            assert!(message.contains(expected), "{expected}: {message}");
        }
        assert!(!message.contains("secret"), "{message}");
        let message = refused(
            json!({"custom_types": {"objects": [{"name": "A", "fields": [
            {"name": "a", "type": "Int", "arguments": {}}]}]}}),
        );
        assert!(
            message.contains("custom type \"A\": fields.arguments"),
            "{message}"
        );
    }

    #[test]
    fn what_is_not_metadata_is_not_taken_for_none() {
        for metadata in [
            json!([]),
            json!({"error": "no"}),
            json!({"version": 9}),
            json!({"actions": {}}),
            json!({"actions": ["a"]}),
            json!({"custom_types": {"unions": []}}),
            json!({"custom_types": []}),
        ] {
            assert!(refused(metadata).contains("not Hasura metadata"));
        }
        assert!(read(json!({"version": 3, "sources": []}))
            .actions
            .is_empty());
    }

    #[test]
    fn an_inherited_role_has_the_actions_of_its_roles() {
        let permitted = |roles: &[&str]| {
            let roles: Vec<Value> = roles.iter().map(|role| json!({"role": role})).collect();
            json!(roles)
        };
        let mut a = entry("a", json!({}));
        a["permissions"] = permitted(&["user"]);
        let mut b = entry("b", json!({}));
        b["permissions"] = permitted(&["editor"]);
        let read = read(json!({"actions": [a, b], "inherited_roles": [
            {"role_name": "both", "role_set": ["staff", "editor"]},
            {"role_name": "staff", "role_set": ["user", "guest"]},
        ]}));
        let roles: Vec<Vec<&str>> = read
            .actions
            .iter()
            .map(|action| action.roles.iter().map(String::as_str).collect())
            .collect();
        assert_eq!(
            roles,
            [vec!["both", "staff", "user"], vec!["both", "editor"]]
        );
    }
}
