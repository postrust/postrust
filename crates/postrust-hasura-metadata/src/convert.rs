//! From Hasura's metadata to the document.
//!
//! One function, [`convert`], over the metadata as JSON. Its output is what
//! `postrust_graphql::names::NameOverrides::parse` reads; the two are kept in
//! step by tests that convert a fixture and parse the result, not by a shared
//! type, so this crate does not depend on the GraphQL one.
//!
//! Only names that differ from what the server derives on its own are written.
//! Permissions are the exception, and are always written: nothing derives a
//! permission, so one that is not in the document does not exist. Every
//! tracked function is written too, if only as `{}`: with
//! `PGRST_GRAPHQL_TRACKED_ONLY` the server serves those the document names.

use crate::inherit::Inheritance;
use crate::value::{list, name, object, qualified, says_something, text};
use crate::Error;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashSet};

/// A document, and what was left out of it.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Converted {
    /// The document, ready to be handed to `PGRST_GRAPHQL_METADATA`.
    pub document: Value,
    /// What the metadata said that the document does not carry. Never empty
    /// silently: a caller that ignores these has a document that may grant
    /// more than Hasura did.
    pub warnings: Vec<Warning>,
}

/// One thing the metadata said that was not converted.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Warning {
    /// Where in the metadata: `public.article select_permissions[user]`.
    pub at: String,
    /// What was not carried over, and what that means for a caller.
    pub message: String,
}

impl std::fmt::Display for Warning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.at, self.message)
    }
}

/// Parts of the metadata model this server has no counterpart for, and what
/// their absence means.
const NOT_CARRIED: &[(&str, &str)] = &[
    ("actions", "actions are not converted"),
    ("remote_schemas", "remote schemas are not converted"),
    ("cron_triggers", "cron triggers are not converted"),
];

/// The session argument the server knows without being told. Any other has to
/// be named in the document, or it is one more argument for a client to fill
/// in, who may write any session there.
const SESSION_ARGUMENT: &str = "hasura_session";

/// Translate exported metadata (version 3, or the `{"metadata": ...}` wrapper
/// an API reply puts around it) into the document.
///
/// The older version 2, with its tables at the top level, is read too.
///
/// `default_schema` is the schema a table named without one belongs to;
/// Hasura's is `public`.
///
/// Inherited roles come out as ordinary ones, each with the permissions it
/// inherits. Where those cannot be written down exactly the role is granted
/// less than in Hasura, with a warning, and never more. Roles that inherit from
/// each other are [`Error::InheritedRoleCycle`].
pub fn convert(metadata: &Value, default_schema: &str) -> Result<Converted, Error> {
    let metadata = metadata.get("metadata").unwrap_or(metadata);
    check_shape(metadata)?;

    let mut out = Conversion {
        default_schema,
        warnings: Vec::new(),
        inheritance: Inheritance::default(),
    };
    for (key, message) in NOT_CARRIED {
        if metadata.get(key).is_some_and(says_something) {
            out.warn(*key, *message);
        }
    }

    let mut tables = Vec::new();
    let mut functions = Vec::new();
    for source in list(metadata, "sources") {
        tables.extend(list(source, "tables"));
        functions.extend(list(source, "functions"));
        if source.get("customization").is_some_and(says_something) {
            out.warn(
                format!("sources[{}]", name(source, "name").unwrap_or("?")),
                "the source's customization (root field names, type names, naming convention) \
                 is not converted",
            );
        }
    }
    if tables.is_empty() {
        tables.extend(list(metadata, "tables"));
    }
    if functions.is_empty() {
        functions.extend(list(metadata, "functions"));
    }

    out.inheritance = Inheritance::read(metadata, &tables, &mut out.warnings)?;

    let mut names = Map::new();
    for entry in &tables {
        let Some((schema, table)) = qualified(entry.get("table"), default_schema) else {
            out.warn("tables", "an entry does not name its table; it is left out");
            continue;
        };
        let key = format!("{schema}.{table}");
        let given = out.table(entry, &key, &table);
        if names.insert(key.clone(), given).is_some() {
            out.warn(
                key,
                "more than one entry is about this table (two sources may each have one); \
                 only the last is kept",
            );
        }
    }

    let mut placed = out.functions(&functions);
    out.session_arguments(&tables, &functions, &mut placed);
    let introspection_disabled: BTreeSet<&str> = object(metadata, "graphql_schema_introspection")
        .and_then(|options| options.get("disabled_for_roles"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();

    let allowlist = out.allowlist(metadata);

    let grants_a_table = names
        .values()
        .any(|given| given.get("permissions").is_some_and(says_something));
    if names.is_empty() {
        out.warn(
            "tables",
            "no table is tracked, so the document says nothing about any; one with no \
             permissions in it leaves access to PostgreSQL's own grants",
        );
    } else if !grants_a_table {
        out.warn(
            "tables",
            "no table grants any role anything, so with this document only an administrator \
             reaches them, as in Hasura; to leave access to PostgreSQL's own grants instead, \
             remove every \"permissions\" key",
        );
    }

    // The sectioned shape only where there is a second section to write. The
    // flat one came first, is still read, and is shorter.
    let document = if placed.is_empty() && introspection_disabled.is_empty() && allowlist.is_empty()
    {
        names
    } else {
        let mut document = Map::new();
        document.insert("tables".to_string(), Value::Object(names));
        insert_said(&mut document, "functions", placed);
        if !introspection_disabled.is_empty() {
            document.insert(
                "introspection_disabled_for".to_string(),
                json!(introspection_disabled),
            );
        }
        if !allowlist.is_empty() {
            document.insert("allowlist".to_string(), Value::Array(allowlist));
        }
        document
    };
    Ok(Converted {
        document: Value::Object(document),
        warnings: out.warnings,
    })
}

/// Refuse what is not metadata.
///
/// The document made from nothing is empty, and an empty document has no
/// permission layer. So an error reply saved to a file, or a list where a
/// mapping belongs, must not be read as metadata with nothing in it.
fn check_shape(metadata: &Value) -> Result<(), Error> {
    let shape = |message: String| Err(Error::Shape(message));
    let Some(map) = metadata.as_object() else {
        return shape("the metadata is not an object".to_string());
    };
    if let Some(version) = map.get("version") {
        if !matches!(version.as_u64(), Some(1..=3)) {
            return shape(format!("version {version}"));
        }
    } else if !["sources", "tables", "functions"]
        .iter()
        .any(|key| map.contains_key(*key))
    {
        return shape("it has no \"version\", \"sources\" or \"tables\"".to_string());
    }

    entries_are_objects(metadata, "", &["sources", "tables", "functions"])?;
    for source in list(metadata, "sources") {
        entries_are_objects(source, "sources ", &["tables", "functions"])?;
        for table in list(source, "tables") {
            check_table(table)?;
        }
    }
    list(metadata, "tables").iter().try_for_each(check_table)
}

fn check_table(table: &Value) -> Result<(), Error> {
    entries_are_objects(
        table,
        "tables ",
        &[
            "object_relationships",
            "array_relationships",
            "computed_fields",
            "select_permissions",
            "insert_permissions",
            "update_permissions",
            "delete_permissions",
        ],
    )
}

/// Each of `keys`, where it is there at all, is a list of objects. Anything
/// else would otherwise be skipped, and a permission skipped is lost.
fn entries_are_objects(of: &Value, within: &str, keys: &[&str]) -> Result<(), Error> {
    for key in keys {
        let good = match of.get(key) {
            None | Some(Value::Null) => true,
            Some(Value::Array(entries)) => entries.iter().all(Value::is_object),
            Some(_) => false,
        };
        if !good {
            return Err(Error::Shape(format!(
                "{within}\"{key}\" is not a list of objects"
            )));
        }
    }
    Ok(())
}

/// Write a section down only where there is something in it.
fn insert_said(into: &mut Map<String, Value>, key: &str, section: Map<String, Value>) {
    if !section.is_empty() {
        into.insert(key.to_string(), Value::Object(section));
    }
}

/// What the server calls a root field, given a base name. It derives all of
/// them from one word; Hasura names them one at a time. `None` for a root
/// this server does not have.
fn derived_root(root: &str, base: &str) -> Option<String> {
    Some(match root {
        "select" => base.to_string(),
        "select_by_pk" => format!("{base}_by_pk"),
        "select_aggregate" => format!("{base}_aggregate"),
        "insert" => format!("insert_{base}"),
        "insert_one" => format!("insert_{base}_one"),
        "update" => format!("update_{base}"),
        "update_by_pk" => format!("update_{base}_by_pk"),
        "update_many" => format!("update_{base}_many"),
        "delete" => format!("delete_{base}"),
        "delete_by_pk" => format!("delete_{base}_by_pk"),
        _ => return None,
    })
}

/// The key for a foreign key over these columns.
///
/// A composite key has no single column to be named by, and Hasura names one
/// by its columns rather than by its constraint. Sorted, because neither side
/// promises an order; the server sorts them the same way.
fn join_columns(columns: &[Value]) -> Option<String> {
    let mut columns = columns
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()?;
    columns.sort_unstable();
    (!columns.is_empty()).then(|| columns.join(","))
}

/// The key the server will look a relationship up under.
///
/// Hasura identifies a relationship by the column carrying the foreign key,
/// and which side that is on depends on the direction: an object relationship
/// points out through a column of its own table, an array relationship is
/// pointed at through a column of the other one. The server accepts both
/// spellings, so no database is needed to find the constraint.
fn relationship_key(using: Option<&Value>, default_schema: &str) -> Option<String> {
    let columns = |value: &Value| match value {
        Value::String(column) => Some(column.clone()),
        Value::Array(columns) => join_columns(columns),
        _ => None,
    };
    let on = using?.get("foreign_key_constraint_on")?;
    if !on.is_object() {
        return columns(on);
    }
    let columns = ["columns", "column"]
        .iter()
        .filter_map(|key| on.get(key))
        .find(|value| says_something(value))
        .and_then(columns)?;
    Some(match qualified(on.get("table"), default_schema) {
        Some((_, table)) => format!("{table}.{columns}"),
        None => columns,
    })
}

/// Which keys of a permission the server reads, per verb.
pub(crate) const PERMISSION_KEYS: &[(&str, &[&str])] = &[
    (
        "select",
        &[
            "columns",
            "filter",
            "limit",
            "allow_aggregations",
            "computed_fields",
            "query_root_fields",
            "subscription_root_fields",
        ],
    ),
    (
        "insert",
        &["columns", "check", "set", "backend_only", "validate_input"],
    ),
    (
        "update",
        &[
            "columns",
            "filter",
            "check",
            "set",
            "backend_only",
            "validate_input",
        ],
    ),
    ("delete", &["filter", "backend_only", "validate_input"]),
];

/// Keys metadata may carry that Hasura itself discards, as `(verb, key)`.
///
/// Left out of the document without a warning, because leaving them out grants
/// nothing Hasura withheld. `allow_upsert` is not a field of Hasura's insert
/// permission: whether an upsert may overwrite a row is the update
/// permission's to say, whatever this is set to.
const MEANINGLESS_KEYS: &[(&str, &str)] = &[("insert", "allow_upsert")];

/// The part of a permission the server reads, and the keys it does not.
pub(crate) fn keep<'a>(
    verb: &str,
    permission: &'a Map<String, Value>,
) -> (Map<String, Value>, Vec<&'a str>) {
    let wanted = PERMISSION_KEYS
        .iter()
        .find(|(named, _)| *named == verb)
        .map_or(&[][..], |(_, wanted)| wanted);
    let mut kept = Map::new();
    let mut unread = Vec::new();
    for (name, value) in permission {
        if wanted.contains(&name.as_str()) {
            kept.insert(name.clone(), value.clone());
        } else if !MEANINGLESS_KEYS.contains(&(verb, name.as_str())) {
            unread.push(name.as_str());
        }
    }
    unread.sort_unstable();
    // A write permission that names no columns covers all of them. Stated
    // rather than left to a default, because getting it the other way round
    // refuses every insert it was written to allow.
    if wanted.contains(&"columns") {
        kept.entry("columns").or_insert_with(|| "*".into());
    }
    (kept, unread)
}

struct Conversion<'a> {
    default_schema: &'a str,
    warnings: Vec<Warning>,
    inheritance: Inheritance,
}

impl Conversion<'_> {
    fn warn(&mut self, at: impl Into<String>, message: impl Into<String>) {
        self.warnings.push(Warning {
            at: at.into(),
            message: message.into(),
        });
    }

    /// The queries of every collection the allowlist names, each with the
    /// roles its collection is allowed to.
    ///
    /// They are enforced only where the server is told to
    /// (`PGRST_GRAPHQL_ENABLE_ALLOWLIST`), as Hasura enforces them only under
    /// `HASURA_GRAPHQL_ENABLE_ALLOWLIST`. A collection the allowlist does not
    /// name allows nothing, in Hasura and here.
    fn allowlist(&mut self, metadata: &Value) -> Vec<Value> {
        let collections = list(metadata, "query_collections");
        let mut allowed = Vec::new();
        for entry in list(metadata, "allowlist") {
            let Some(collection) = name(entry, "collection") else {
                self.warn("allowlist", "an entry names no collection; it is left out");
                continue;
            };
            let at = format!("allowlist[{collection}]");
            // Absent, the scope is global. One that is not global and names
            // no role allows no one, and is written so.
            let scope = entry.get("scope");
            let global = scope
                .and_then(|scope| scope.get("global"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let roles: Option<Vec<&str>> = (!global).then(|| {
                list(scope.unwrap_or(&Value::Null), "roles")
                    .iter()
                    .filter_map(Value::as_str)
                    .collect()
            });
            let Some(found) = collections
                .iter()
                .find(|given| name(given, "name") == Some(collection))
            else {
                self.warn(
                    at,
                    "no query collection has this name, so the entry allows nothing",
                );
                continue;
            };
            let queries = found
                .get("definition")
                .map(|definition| list(definition, "queries"))
                .unwrap_or_default();
            for query in queries {
                let Some(text) = query.get("query").and_then(Value::as_str) else {
                    self.warn(at.clone(), "a query has no text; it is left out");
                    continue;
                };
                let mut written = Map::new();
                if let Some(label) = name(query, "name") {
                    written.insert("name".to_string(), json!(format!("{collection}/{label}")));
                }
                written.insert("query".to_string(), json!(text));
                if let Some(roles) = &roles {
                    written.insert("roles".to_string(), json!(roles));
                }
                allowed.push(Value::Object(written));
            }
        }
        allowed
    }

    /// Everything the document says about one table.
    fn table(&mut self, entry: &Value, key: &str, table: &str) -> Value {
        let configuration = entry.get("configuration").unwrap_or(&Value::Null);
        let mut given = Map::new();

        // Nothing in the schema says a table is a set of allowed values rather
        // than a set of rows.
        if entry.get("is_enum").is_some_and(says_something) {
            given.insert("enum".to_string(), true.into());
        }

        // Deliberately not inferred from the custom root fields, however
        // neatly they share a stem: in Hasura those rename the root fields and
        // nothing else, while a base name here renames the types too.
        let base = name(configuration, "custom_name").unwrap_or(table);
        if base != table {
            given.insert("name".to_string(), base.into());
        }
        insert_said(&mut given, "roots", self.roots(configuration, key, base));
        insert_said(&mut given, "columns", columns(configuration));
        insert_said(
            &mut given,
            "comments",
            comments(entry, configuration, self.default_schema),
        );

        // Written even when empty. Hasura offers the relationships it was told
        // about where reflection offers one per foreign key, and absent means
        // "reflect", so an empty list is the only way to say there are none.
        given.insert(
            "declared_relationships".to_string(),
            Value::Array(self.relationships(entry, key)),
        );

        let mut computed = Map::new();
        for (field, function) in computed_fields(entry, self.default_schema) {
            if let Some(name) = name(field, "name").filter(|name| *name != function) {
                computed.insert(function, name.into());
            }
        }
        insert_said(&mut given, "computed_fields", computed);

        for (field, what) in [
            ("event_triggers", "event triggers are not converted"),
            (
                "remote_relationships",
                "relationships to another source or a remote schema are not converted",
            ),
        ] {
            if entry.get(field).is_some_and(says_something) {
                self.warn(format!("{key} {field}"), what);
            }
        }

        // Written even when empty, too. In Hasura a tracked table nobody was
        // granted is one only an administrator reaches; here a document with
        // no `permissions` key anywhere is one with no permission layer.
        given.insert(
            "permissions".to_string(),
            Value::Object(self.permissions(entry, key)),
        );
        Value::Object(given)
    }

    /// The root names the base name does not reproduce: `select_by_pk:
    /// Article` beside `select: Articles`, where one word gives
    /// `Articles_by_pk`.
    fn roots(&mut self, configuration: &Value, key: &str, base: &str) -> Map<String, Value> {
        let mut roots = Map::new();
        for (root, value) in object(configuration, "custom_root_fields")
            .into_iter()
            .flatten()
        {
            // A bare name, or `{name, comment}` where a null name says to keep
            // the derived one and change only the comment.
            let Some(given) = value
                .as_str()
                .filter(|given| !given.is_empty())
                .or_else(|| name(value, "name"))
            else {
                continue;
            };
            match derived_root(root, base) {
                Some(derived) if derived == given => {}
                Some(_) => {
                    roots.insert(root.clone(), given.into());
                }
                None => self.warn(
                    format!("{key} custom_root_fields.{root}"),
                    format!("this server has no such root field to call \"{given}\""),
                ),
            }
        }
        roots
    }

    /// Which relationships the table has, and how each is reached.
    fn relationships(&mut self, entry: &Value, key: &str) -> Vec<Value> {
        let mut declared = Vec::new();
        let mut seen = HashSet::new();
        for (to_one, field) in [
            (true, "object_relationships"),
            (false, "array_relationships"),
        ] {
            for relationship in list(entry, field) {
                let Some(name) = name(relationship, "name") else {
                    self.warn(
                        format!("{key} {field}"),
                        "a relationship has no name; it is left out",
                    );
                    continue;
                };
                let at = format!("{key} {field}[{name}]");
                if !seen.insert(name) {
                    self.warn(at, "declared twice; the first is kept");
                    continue;
                }

                let using = relationship.get("using");
                let manual = using
                    .and_then(|using| using.get("manual_configuration"))
                    .unwrap_or(&Value::Null);
                let mapping = object(manual, "column_mapping").filter(|map| !map.is_empty());
                if let Some(mapping) = mapping {
                    let remote = qualified(manual.get("remote_table"), self.default_schema);
                    let Some((schema, table)) = remote else {
                        self.warn(
                            at,
                            "maps columns to a table it does not name; it is left out",
                        );
                        continue;
                    };
                    declared.push(json!({
                        "name": name,
                        "table": format!("{schema}.{table}"),
                        "columns": mapping,
                        "to_one": to_one,
                        // Which row a nested insert writes first. A mapping
                        // says only that two columns are equal, which is equal
                        // in both directions, so Hasura writes the order down.
                        "after_parent":
                            text(manual, "insertion_order") == Some("after_parent"),
                    }));
                } else if let Some(key) = relationship_key(using, self.default_schema) {
                    declared.push(json!({"name": name, "using": key, "to_one": to_one}));
                } else {
                    self.warn(
                        at,
                        "is reached in a way the document cannot describe; it is left out",
                    );
                }
            }
        }
        declared
    }

    /// What each role may do with one table, keyed by role.
    fn permissions(&mut self, entry: &Value, key: &str) -> Map<String, Value> {
        let mut by_role = Map::new();
        for (verb, _) in PERMISSION_KEYS {
            let field = format!("{verb}_permissions");
            for granted in list(entry, &field) {
                let Some(role) = name(granted, "role") else {
                    self.warn(
                        format!("{key} {field}"),
                        "a permission names no role; it is left out",
                    );
                    continue;
                };
                let at = format!("{key} {field}[{role}]");
                let Some(permission) = object(granted, "permission") else {
                    self.warn(at, "says nothing about what is permitted; it is left out");
                    continue;
                };

                let (kept, unread) = keep(verb, permission);
                if !unread.is_empty() {
                    self.warn(
                        at,
                        format!(
                            "says {}, which this server does not read; the converted permission \
                             may allow more than Hasura's",
                            unread.join(", ")
                        ),
                    );
                }
                let role = by_role
                    .entry(role)
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Value::Object(verbs) = role {
                    verbs.insert(verb.to_string(), Value::Object(kept));
                }
            }
        }

        let inherited = self.inheritance.permissions(entry, key, &mut self.warnings);
        for (role, verb, permission) in inherited {
            let role = by_role
                .entry(role)
                .or_insert_with(|| Value::Object(Map::new()));
            if let Value::Object(verbs) = role {
                verbs.insert(verb.to_string(), permission);
            }
        }
        by_role
    }

    /// What metadata says about a function that reflection cannot derive:
    /// which root it is on, where `exposed_as` overrides its volatility, and
    /// which roles may call it. A *query* function's permission follows from
    /// the table it returns; a mutation's is only ever granted by name.
    ///
    /// Whether `exposed_as` agrees with the volatility cannot be checked
    /// without a database, so every one is written down. A function with
    /// nothing to say about it is written down as `{}`, which says that it is
    /// tracked.
    fn functions(&mut self, functions: &[&Value]) -> Map<String, Value> {
        let mut given: Map<String, Value> = Map::new();
        for entry in functions {
            let Some((schema, name)) = qualified(entry.get("function"), self.default_schema) else {
                self.warn(
                    "functions",
                    "an entry does not name its function; it is left out",
                );
                continue;
            };
            let key = format!("{schema}.{name}");
            let mut placed = match given.remove(&key) {
                Some(Value::Object(placed)) => placed,
                _ => Map::new(),
            };

            for (option, value) in object(entry, "configuration").into_iter().flatten() {
                match (option.as_str(), value.as_str()) {
                    ("exposed_as", Some("query" | "mutation")) => {
                        placed.insert(option.clone(), value.clone());
                    }
                    // See `session_arguments`.
                    ("session_argument", Some(_)) => {}
                    _ if says_something(value) => self.warn(
                        format!("{key} configuration.{option}"),
                        "this server does not read it; the function is exposed without it",
                    ),
                    _ => {}
                }
            }

            // An empty list is still a statement: every grant was revoked.
            if entry.get("permissions").is_some_and(|p| !p.is_null()) {
                let mut roles = list(&json!(placed), "roles").to_vec();
                for granted in list(entry, "permissions") {
                    match granted.get("role") {
                        Some(role) if role.is_string() => {
                            if !roles.contains(role) {
                                roles.push(role.clone());
                            }
                        }
                        _ => self.warn(
                            format!("{key} permissions"),
                            "a permission names no role; it is left out",
                        ),
                    }
                }
                placed.insert("roles".to_string(), Value::Array(roles));
            }
            given.insert(key, Value::Object(placed));
        }
        for placed in given.values_mut() {
            if let Some(Value::Array(callers)) = placed.get_mut("roles") {
                self.inheritance.extend_callers(callers);
            }
        }
        given
    }

    /// Name the argument each function takes the session in, for a tracked
    /// function and for one behind a computed field alike: the server looks
    /// both up among the functions.
    ///
    /// One called [`SESSION_ARGUMENT`] is filled in whether or not it is
    /// written down, so it is not, and it contradicts nothing.
    fn session_arguments(
        &mut self,
        tables: &[&Value],
        functions: &[&Value],
        placed: &mut Map<String, Value>,
    ) {
        // Where it is said, about which function, and by what.
        let mut said = Vec::new();
        for entry in functions {
            if let Some((schema, function)) = qualified(entry.get("function"), self.default_schema)
            {
                let key = format!("{schema}.{function}");
                let at = format!("{key} configuration.session_argument");
                said.push((at, key, entry.get("configuration")));
            }
        }
        for entry in tables {
            let Some((schema, table)) = qualified(entry.get("table"), self.default_schema) else {
                continue;
            };
            for field in list(entry, "computed_fields") {
                let definition = field.get("definition");
                let function = definition.and_then(|definition| definition.get("function"));
                if let Some((of, function)) = qualified(function, self.default_schema) {
                    let field = name(field, "name").unwrap_or("?");
                    let at = format!("{schema}.{table} computed_fields[{field}]");
                    said.push((at, format!("{of}.{function}"), definition));
                }
            }
        }

        for (at, key, holder) in said {
            let Some(argument) = holder
                .and_then(|holder| name(holder, "session_argument"))
                .filter(|argument| *argument != SESSION_ARGUMENT)
            else {
                continue;
            };
            let function = placed.entry(key.as_str()).or_insert_with(|| json!({}));
            match name(function, "session_argument") {
                None => function["session_argument"] = argument.into(),
                Some(kept) if kept == argument => {}
                Some(kept) => {
                    let message = format!(
                        "names \"{argument}\" as the session argument of {key}, which is \
                         already \"{kept}\"; \"{kept}\" is kept, and \"{argument}\" is asked of \
                         the client, who may write any session in it"
                    );
                    self.warn(at, message);
                }
            }
        }
    }
}

/// Column names. Hasura keeps them in two places depending on its version:
/// `custom_column_names` maps column to name directly, and `column_config`
/// wraps it in an object beside other per-column settings.
fn columns(configuration: &Value) -> Map<String, Value> {
    let mut columns = object(configuration, "custom_column_names")
        .cloned()
        .unwrap_or_default();
    for (column, config) in object(configuration, "column_config").into_iter().flatten() {
        if let Some(name) = text(config, "custom_name") {
            columns.insert(column.clone(), name.into());
        }
    }
    columns.retain(|column, name| {
        name.as_str()
            .is_some_and(|name| !name.is_empty() && name != column)
    });
    columns
}

/// Descriptions. Where metadata has one, the database's own comment is not
/// what a client sees; an empty string is "no description", not "no opinion".
fn comments(entry: &Value, configuration: &Value, default_schema: &str) -> Map<String, Value> {
    let under = |field: &str| {
        object(configuration, field)
            .into_iter()
            .flatten()
            .filter_map(|(key, value)| Some((key.clone(), Value::from(text(value, "comment")?))))
            .collect::<Map<_, _>>()
    };
    let mut comments = Map::new();
    if let Some(comment) = text(configuration, "comment") {
        comments.insert("table".to_string(), comment.into());
    }
    insert_said(&mut comments, "columns", under("column_config"));
    let mut roots = under("custom_root_fields");
    roots.retain(|root, _| derived_root(root, "").is_some());
    insert_said(&mut comments, "roots", roots);
    let computed = computed_fields(entry, default_schema)
        .filter_map(|(field, function)| Some((function, text(field, "comment")?.into())))
        .collect();
    insert_said(&mut comments, "computed_fields", computed);
    comments
}

/// Each computed field, with the name of the function behind it.
fn computed_fields<'a>(
    entry: &'a Value,
    default_schema: &'a str,
) -> impl Iterator<Item = (&'a Value, String)> {
    list(entry, "computed_fields")
        .iter()
        .filter_map(move |field| {
            let function = field.get("definition")?.get("function");
            Some((field, qualified(function, default_schema)?.1))
        })
}

#[cfg(test)]
mod tests;
