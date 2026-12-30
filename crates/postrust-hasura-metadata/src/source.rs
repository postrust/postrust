//! Where metadata is read from, before [`convert`](crate::convert()) sees it.
//!
//! Each function returns the metadata as one JSON value in the export's shape,
//! whatever it was read from, so there is one translation and four readers.
//!
//! # Where this differs from the script
//!
//! `scripts/hasura-names.py` is the reference, and these are deliberate:
//!
//! - **Stale files in a metadata directory.** The script reads every YAML file
//!   in a directory called `tables` or `functions`. [`from_directory`] reads
//!   what the index includes and warns about the rest, because a file left
//!   behind would otherwise grant access Hasura has stopped giving. The two
//!   agree on a directory with no such file.
//! - **Tables kept elsewhere.** Includes are followed out of the directory, and
//!   tables written into `databases.yaml` or a version 2 `tables.yaml` at the
//!   top are read. The script finds neither.
//! - **Inherited roles.** [`convert`](crate::convert()) resolves them into
//!   ordinary permissions, whichever source they came from, and
//!   [`from_commands`] applies `add_inherited_role` and `drop_inherited_role`.
//!   The script does the same.
//! - **The allowlist.** [`from_commands`] folds the commands about query
//!   collections and the allowlist, those that take away included.

use crate::convert::Warning;
use crate::value::{list, name, qualified, says_something, text};
use crate::yaml::{self, INCLUDE};
use crate::Error;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

fn read(path: &Path) -> Result<String, Error> {
    std::fs::read_to_string(path).map_err(|source| Error::Io {
        path: path.display().to_string(),
        source,
    })
}

fn read_yaml(path: &Path) -> Result<Value, Error> {
    yaml::parse(&read(path)?, &path.display().to_string())
}

/// An export: the file `hasura metadata export -o json` writes, its YAML
/// spelling, or the body of an `export_metadata` reply.
pub fn from_export(path: &Path) -> Result<Value, Error> {
    let text = read(path)?;
    // PowerShell's redirection puts a byte order mark in front.
    let text = text.trim_start_matches('\u{feff}');
    let origin = path.display().to_string();
    match serde_json::from_str(text) {
        Ok(document) => Ok(document),
        // Something that opens like JSON was meant as JSON, and the YAML
        // parser's complaint about it would send a reader the wrong way.
        Err(e) if text.trim_start().starts_with(['{', '[']) => {
            yaml::parse(text, &origin).map_err(|_| Error::Parse {
                origin,
                message: e.to_string(),
            })
        }
        Err(_) => yaml::parse(text, &origin),
    }
}

/// Metadata as one value, and what reading it left out.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Reading {
    /// The metadata, in the export's shape.
    pub metadata: Value,
    /// What was there and not read, or not applied. Like
    /// [`Converted::warnings`](crate::Converted::warnings), these are for a
    /// person to see: the document may not grant what Hasura did.
    pub warnings: Vec<Warning>,
}

/// A metadata directory, as the Hasura CLI lays it out: `databases/`,
/// `tables.yaml` and its `!include`s, `functions/`, `inherited_roles.yaml`.
///
/// Only what an index includes is read. The outermost index decides, as it
/// does for the Hasura CLI: `databases/databases.yaml` where there is one,
/// else a `tables.yaml` (or `functions.yaml`) at the top, else the one in each
/// `tables` directory. A YAML file in such a directory that nothing includes
/// is left behind by a table no longer tracked, or a database no longer
/// connected, and its permissions are ones Hasura does not give; it is ignored
/// with a warning. An include naming a file that is not there is an error.
///
/// A `tables` directory with no index over it is read whole, there being
/// nothing to say which files are current, and that is a warning too.
///
/// The tables of every database are returned as one source, since the
/// document has one namespace for them.
pub fn from_directory(path: &Path) -> Result<Reading, Error> {
    let mut found = Directory::default();

    // Config v3 keeps the list of databases here; v2 had one database, and
    // its tables at the top.
    let databases = index(&path.join("databases"), "databases");
    let mut sources = Vec::new();
    if let Some(databases) = &databases {
        found.recognised = true;
        for database in database_entries(databases)? {
            for holds in [Holds::Tables, Holds::Functions] {
                if let Some(section) = database.get(holds.key()) {
                    found.take(section, databases, holds)?;
                }
            }
            // Not where its tables are, but still something it says.
            if let Some(customization) = database.get("customization") {
                sources.push(json!({
                    "name": database.get("name"),
                    "customization": customization,
                }));
            }
        }
    }
    for holds in [Holds::Tables, Holds::Functions] {
        let top = index(path, holds.key());
        if let Some(top) = &top {
            found.recognised = true;
            if databases.is_some() {
                // A project moved to config v3 may still have its v2 file.
                found.candidates.push(top.clone());
            } else {
                found.file(top, holds)?;
            }
        }
        found.walk(path, holds, databases.is_some() || top.is_some())?;
    }
    // After every index, so that a file one database includes from another's
    // directory is not taken for a stale one.
    let warnings = found.unread()?;
    if !found.recognised {
        // An empty document has no permission layer, so the wrong path must
        // not quietly become one.
        return Err(Error::Shape(format!(
            "{} holds no databases, tables or functions",
            path.display()
        )));
    }

    sources.insert(
        0,
        json!({"name": "default", "tables": found.tables, "functions": found.functions}),
    );
    let mut metadata = Map::new();
    metadata.insert("version".to_string(), json!(3));
    metadata.insert("sources".to_string(), Value::Array(sources));
    // Read so that `convert` can carry them, or say that it did not. Remote
    // schemas and actions also name roles an inherited one may have as parent.
    for key in [
        "inherited_roles",
        "remote_schemas",
        "cron_triggers",
        "graphql_schema_introspection",
        "query_collections",
        "allowlist",
    ] {
        // The one section whose file is not named as its key is.
        let file = match key {
            "allowlist" => path.join("allow_list.yaml"),
            _ => path.join(format!("{key}.yaml")),
        };
        if file.is_file() {
            metadata.insert(key.to_string(), read_yaml(&file)?);
        }
    }
    // The one file whose content is not the export's value for its key.
    let actions = path.join("actions.yaml");
    if actions.is_file() {
        let document = read_yaml(&actions)?;
        metadata.insert("actions".to_string(), json!(list(&document, "actions")));
    }
    Ok(Reading {
        metadata: Value::Object(metadata),
        warnings,
    })
}

/// The index called `name` in `directory`. The CLI writes `.yaml`; a `.yml`
/// one is an index as well, since taking it for an ordinary file would have
/// the directory read whole.
fn index(directory: &Path, name: &str) -> Option<PathBuf> {
    ["yaml", "yml"]
        .iter()
        .map(|extension| directory.join(format!("{name}.{extension}")))
        .find(|path| path.is_file())
}

/// The databases `databases.yaml` lists.
///
/// Anything but a list of mappings is refused. It decides which files are
/// read, so one that was misread would leave every table out, and a document
/// with no tables has no permission layer.
fn database_entries(path: &Path) -> Result<Vec<Value>, Error> {
    match read_yaml(path)? {
        Value::Null => Ok(Vec::new()),
        Value::Array(entries) if entries.iter().all(Value::is_object) => Ok(entries),
        _ => Err(Error::Shape(format!(
            "{} is not a list of databases",
            path.display()
        ))),
    }
}

/// One name for a file, however it was arrived at.
fn canonical(path: &Path) -> Result<PathBuf, Error> {
    path.canonicalize().map_err(|source| Error::Io {
        path: path.display().to_string(),
        source,
    })
}

#[derive(Clone, Copy)]
enum Holds {
    Tables,
    Functions,
}

impl Holds {
    fn key(self) -> &'static str {
        match self {
            Self::Tables => "tables",
            Self::Functions => "functions",
        }
    }
}

/// What has been read out of a metadata directory so far.
#[derive(Default)]
struct Directory {
    tables: Vec<Value>,
    functions: Vec<Value>,
    /// Files already read, by an include or otherwise.
    seen: HashSet<PathBuf>,
    /// YAML files where tables or functions are kept, under an index. Those
    /// not in `seen` once everything has been read are stale.
    candidates: Vec<PathBuf>,
    warnings: Vec<Warning>,
    recognised: bool,
}

impl Directory {
    /// Visit the directories called `tables` (or `functions`) under this one.
    ///
    /// `indexed` says that an index further out has already decided what is
    /// read, so that whatever is found here is only a candidate.
    fn walk(&mut self, directory: &Path, holds: Holds, indexed: bool) -> Result<(), Error> {
        let failed = |source| Error::Io {
            path: directory.display().to_string(),
            source,
        };
        let mut entries = std::fs::read_dir(directory)
            .map_err(failed)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(failed)?;
        // The order the file system lists them in is nobody's decision.
        entries.sort_by_key(|entry| entry.file_name());

        let mut below = Vec::new();
        let mut files = Vec::new();
        for entry in entries {
            let path = entry.path();
            // Not followed where it is a link, so a link upwards is not a loop.
            if entry.file_type().map_err(failed)?.is_dir() {
                below.push(path);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "yaml" || extension == "yml")
                && path.is_file()
            {
                files.push(path);
            }
        }

        let mut indexed = indexed;
        if directory
            .file_name()
            .is_some_and(|name| name == holds.key())
        {
            self.recognised = true;
            if !indexed {
                if let Some(index) = index(directory, holds.key()) {
                    self.file(&index, holds)?;
                    indexed = true;
                }
            }
            if indexed {
                self.candidates.append(&mut files);
            } else if !files.is_empty() {
                self.warnings.push(Warning {
                    at: directory.display().to_string(),
                    message: format!(
                        "there is no {}.yaml to say which files are current, so every YAML file \
                         here is read; one left behind still grants what it says",
                        holds.key()
                    ),
                });
                for path in &files {
                    self.file(path, holds)?;
                }
            }
        }
        below
            .iter()
            .try_for_each(|path| self.walk(path, holds, indexed))
    }

    /// Every warning there is about the directory, once all of it has been
    /// read.
    fn unread(&mut self) -> Result<Vec<Warning>, Error> {
        let mut warnings = std::mem::take(&mut self.warnings);
        for path in std::mem::take(&mut self.candidates) {
            if !self.seen.contains(&canonical(&path)?) {
                warnings.push(Warning {
                    at: path.display().to_string(),
                    message: "no index includes this file, so it is ignored, and nothing it \
                              grants is in the document"
                        .to_string(),
                });
            }
        }
        Ok(warnings)
    }

    fn file(&mut self, path: &Path, holds: Holds) -> Result<(), Error> {
        if !self.seen.insert(canonical(path)?) {
            return Ok(());
        }
        self.take(&read_yaml(path)?, path, holds)
    }

    /// `tables.yaml` is a list, of includes or of tables; a per-table file is
    /// one mapping; `databases.yaml` names its list with an include.
    fn take(&mut self, document: &Value, origin: &Path, holds: Holds) -> Result<(), Error> {
        match document {
            Value::Array(entries) => entries
                .iter()
                .try_for_each(|entry| self.take(entry, origin, holds)),
            Value::String(text) => match text.strip_prefix(INCLUDE) {
                Some(included) => {
                    let beside = origin.parent().unwrap_or(Path::new(""));
                    self.file(&beside.join(included.trim()), holds)
                }
                None => Ok(()),
            },
            Value::Object(entry) => {
                match holds {
                    Holds::Tables if entry.contains_key("table") => {
                        self.tables.push(document.clone());
                    }
                    Holds::Functions if entry.contains_key("function") => {
                        self.functions.push(document.clone());
                    }
                    _ => {}
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

/// Commands that change what an earlier one said in a way that is not folded.
const NOT_APPLIED: &[&str] = &[
    "clear_metadata",
    "replace_metadata",
    "untrack_table",
    "untrack_function",
    "drop_relationship",
    "rename_relationship",
    "drop_computed_field",
    "set_table_custom_fields",
];

/// Fold files of metadata commands, applied in order, into the shape an export
/// would have had.
///
/// A schema is not always an exported document. Migrations, and anything
/// scripted against `/v1/query` or `/v1/metadata`, are a list of commands
/// instead: `create_array_relationship`, `add_computed_field`,
/// `create_select_permission`. The files may be YAML or JSON.
///
/// `default_schema` is needed here as well as in [`convert`](crate::convert())
/// because commands about `article` and `public.article` are about one table.
///
/// The warnings are commands that take something away or replace it, and were
/// not applied, so the document may grant more than Hasura did.
pub fn from_commands<P: AsRef<Path>>(paths: &[P], default_schema: &str) -> Result<Reading, Error> {
    let mut fold = Fold {
        default_schema,
        tables: Keyed::default(),
        functions: Keyed::default(),
        introspection_disabled: Vec::new(),
        inherited_roles: Vec::new(),
        collections: Vec::new(),
        allowlist: Vec::new(),
        warnings: Vec::new(),
    };
    for path in paths {
        // Every JSON document is a YAML one.
        fold.document(&read_yaml(path.as_ref())?);
    }

    let mut metadata = json!({
        "version": 3,
        "sources": [{
            "name": "default",
            "tables": fold.tables.entries,
            "functions": fold.functions.entries,
        }],
    });
    if !fold.introspection_disabled.is_empty() {
        metadata["graphql_schema_introspection"] =
            json!({"disabled_for_roles": fold.introspection_disabled});
    }
    if !fold.inherited_roles.is_empty() {
        metadata["inherited_roles"] = json!(fold.inherited_roles);
    }
    if !fold.collections.is_empty() {
        metadata["query_collections"] = json!(fold.collections);
    }
    if !fold.allowlist.is_empty() {
        metadata["allowlist"] = json!(fold.allowlist);
    }
    Ok(Reading {
        metadata,
        warnings: fold.warnings,
    })
}

/// Entries in the order they were first spoken of, one per table or function.
#[derive(Default)]
struct Keyed {
    entries: Vec<Map<String, Value>>,
    positions: HashMap<(String, String), usize>,
}

impl Keyed {
    /// The entry for `named`, made if this is the first command about it.
    fn entry(&mut self, kind: &str, named: (String, String)) -> &mut Map<String, Value> {
        let next = self.entries.len();
        let position = *self.positions.entry(named.clone()).or_insert(next);
        if position == next {
            let (schema, name) = named;
            let mut entry = Map::new();
            entry.insert(kind.to_string(), json!({"schema": schema, "name": name}));
            self.entries.push(entry);
        }
        &mut self.entries[position]
    }
}

/// Do something to the list under `key`, made first if there is none.
fn with_list(entry: &mut Map<String, Value>, key: &str, change: impl FnOnce(&mut Vec<Value>)) {
    let slot = entry.entry(key).or_insert_with(|| Value::Array(Vec::new()));
    if let Value::Array(items) = slot {
        change(items);
    }
}

struct Fold<'a> {
    default_schema: &'a str,
    tables: Keyed,
    functions: Keyed,
    introspection_disabled: Vec<Value>,
    inherited_roles: Vec<Value>,
    /// As an export has them: `{name, definition: {queries}}`.
    collections: Vec<Value>,
    /// As an export has it: `{collection, scope}`.
    allowlist: Vec<Value>,
    warnings: Vec<Warning>,
}

impl Fold<'_> {
    /// The commands about query collections and the allowlist. These are
    /// folded whole, the ones that take away included: a query that was
    /// dropped and stayed allowed would be one more than Hasura runs.
    fn collection(&mut self, kind: &str, given: &Value) -> bool {
        let is = |entry: &Value, key: &str, name: Option<&Value>| {
            name.is_some() && entry.get(key) == name
        };
        match kind {
            "create_query_collection" => {
                let name = given.get("name");
                self.collections.retain(|entry| !is(entry, "name", name));
                self.collections.push(given.clone());
            }
            "drop_query_collection" => {
                // Hasura refuses this while the collection is allowed, unless
                // it is told to cascade; either way it is allowed no longer.
                let name = given.get("collection");
                self.collections.retain(|entry| !is(entry, "name", name));
                self.allowlist
                    .retain(|entry| !is(entry, "collection", name));
            }
            "add_query_to_collection" | "drop_query_from_collection" => {
                let name = given.get("collection_name");
                let query = given.get("query_name");
                let Some(queries) = self
                    .collections
                    .iter_mut()
                    .find(|entry| is(entry, "name", name))
                    .and_then(|entry| entry.get_mut("definition"))
                    .and_then(|definition| definition.get_mut("queries"))
                    .and_then(Value::as_array_mut)
                else {
                    self.warnings.push(Warning {
                        at: kind.to_string(),
                        message: "the collection it names was not created by these commands, \
                                  so it changes nothing"
                            .to_string(),
                    });
                    return true;
                };
                queries.retain(|entry| !is(entry, "name", query));
                if kind == "add_query_to_collection" {
                    queries.push(json!({"name": query, "query": given.get("query")}));
                }
            }
            "add_collection_to_allowlist" | "update_scope_of_collection_in_allowlist" => {
                let name = given.get("collection");
                self.allowlist
                    .retain(|entry| !is(entry, "collection", name));
                self.allowlist.push(given.clone());
            }
            "drop_collection_from_allowlist" => {
                let name = given.get("collection");
                self.allowlist
                    .retain(|entry| !is(entry, "collection", name));
            }
            _ => return false,
        }
        true
    }

    fn document(&mut self, document: &Value) {
        match document {
            Value::Array(items) => items.iter().for_each(|item| self.document(item)),
            Value::Object(_) => self.command(document),
            _ => {}
        }
    }

    fn command(&mut self, command: &Value) {
        let kind = text(command, "type").unwrap_or_default();
        if matches!(
            kind,
            "bulk" | "bulk_atomic" | "bulk_keep_going" | "concurrent_bulk"
        ) {
            return self.document(command.get("args").unwrap_or(&Value::Null));
        }
        // The source-aware spellings mean the same thing here.
        let kind = kind.strip_prefix("pg_").unwrap_or(kind);
        let about_function = matches!(
            kind,
            "track_function" | "create_function_permission" | "drop_function_permission"
        );

        // A command that tracks something accepts the name as its whole
        // argument, bare (`args: employees`) or as `{schema, name}`.
        let given = command.get("args").unwrap_or(&Value::Null);
        let subject = if about_function { "function" } else { "table" };
        let names_itself = given.is_string()
            || ((about_function || kind == "track_table")
                && given.get(subject).is_none()
                && given.get("name").is_some());
        let named = qualified(
            if names_itself {
                Some(given)
            } else {
                given.get(subject)
            },
            self.default_schema,
        );

        if NOT_APPLIED.contains(&kind) {
            self.warnings.push(Warning {
                at: match &named {
                    Some((schema, name)) => format!("{schema}.{name} {kind}"),
                    None => kind.to_string(),
                },
                message: "this command is not applied, so what it takes away or replaces is \
                          still in the document"
                    .to_string(),
            });
        }

        // Names roles and nothing else.
        if kind == "set_graphql_schema_introspection_options" {
            self.introspection_disabled
                .extend_from_slice(list(given, "disabled_for_roles"));
            return;
        }
        if self.collection(kind, given) {
            return;
        }
        if matches!(kind, "add_inherited_role" | "drop_inherited_role") {
            // Adding one that is there replaces it.
            let role = given.get("role_name");
            self.inherited_roles
                .retain(|defined| defined.get("role_name") != role);
            if kind == "add_inherited_role" {
                self.inherited_roles.push(given.clone());
            }
            return;
        }
        let Some(named) = named else { return };
        if about_function {
            self.function(kind, named, given);
        } else {
            self.table(kind, named, given);
        }
    }

    fn function(&mut self, kind: &str, named: (String, String), args: &Value) {
        let entry = self.functions.entry("function", named);
        let role = args.get("role").filter(|role| role.is_string());
        match kind {
            "create_function_permission" => with_list(entry, "permissions", |granted| {
                granted.extend(role.map(|role| json!({ "role": role })));
            }),
            // The list stays when its last role goes. A function whose every
            // grant was revoked is one nobody may call, not one nothing was
            // said about.
            "drop_function_permission" => with_list(entry, "permissions", |granted| {
                granted.retain(|granted| granted.get("role") != role);
            }),
            _ => {
                // Merged rather than replaced: tracking a function again
                // without saying where it goes does not move it.
                if let Some(Value::Object(said)) = args.get("configuration") {
                    let configuration = entry
                        .entry("configuration")
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Value::Object(configuration) = configuration {
                        configuration.extend(said.clone());
                    }
                }
            }
        }
    }

    fn table(&mut self, kind: &str, named: (String, String), args: &Value) {
        let entry = self.tables.entry("table", named);
        let arg = |key: &str| args.get(key).cloned().unwrap_or(Value::Null);

        if let Some(verb) = permission_verb(kind, "create_") {
            // `create_select_permission` is `select_permissions` in an export.
            let permission = match arg("permission") {
                Value::Null => json!({}),
                permission => permission,
            };
            let granted = json!({"role": arg("role"), "permission": permission});
            with_list(entry, &format!("{verb}_permissions"), |all| {
                all.push(granted)
            });
        } else if let Some(verb) = permission_verb(kind, "drop_") {
            with_list(entry, &format!("{verb}_permissions"), |all| {
                all.retain(|granted| name(granted, "role") != name(args, "role"));
            });
        } else {
            match kind {
                "create_object_relationship" | "create_array_relationship" => {
                    let field = match kind {
                        "create_object_relationship" => "object_relationships",
                        _ => "array_relationships",
                    };
                    let relationship = json!({"name": arg("name"), "using": arg("using")});
                    with_list(entry, field, |all| all.push(relationship));
                }
                "add_computed_field" => {
                    let field = json!({
                        "name": arg("name"),
                        "definition": arg("definition"),
                        "comment": arg("comment"),
                    });
                    with_list(entry, "computed_fields", |all| all.push(field));
                }
                "set_table_is_enum" => {
                    let is_enum = args.get("is_enum").is_none_or(says_something);
                    entry.insert("is_enum".to_string(), is_enum.into());
                }
                "track_table" | "set_table_customization" | "add_existing_table_or_view" => {
                    // A later customization replaces an earlier one, which is
                    // what applying them in order means.
                    if let Some(configuration) = args.get("configuration").filter(|c| c.is_object())
                    {
                        entry.insert("configuration".to_string(), configuration.clone());
                    }
                    if let Some(is_enum) = args.get("is_enum") {
                        entry.insert("is_enum".to_string(), says_something(is_enum).into());
                    }
                }
                _ => {}
            }
        }
    }
}

/// `select`, out of `create_select_permission`.
fn permission_verb<'a>(kind: &'a str, prefix: &str) -> Option<&'a str> {
    kind.strip_prefix(prefix)?
        .strip_suffix("_permission")
        .filter(|verb| matches!(*verb, "select" | "insert" | "update" | "delete"))
}

/// The row Hasura keeps its metadata in, `hdb_catalog.hdb_metadata`.
///
/// `pool` is Hasura's metadata database, which need not be the one its tables
/// are in. A database with no such table is [`Error::NoCatalog`], and a table
/// with no row in it [`Error::NoMetadata`]: neither is metadata that happens
/// to be empty, which would convert to a document with no permission layer.
#[cfg(feature = "database")]
pub async fn from_database(pool: &sqlx::PgPool) -> Result<Value, Error> {
    // The column is `json`, and reads the same if somebody has made it `jsonb`.
    let row: Option<(Value,)> =
        sqlx::query_as("SELECT metadata FROM hdb_catalog.hdb_metadata WHERE id = 1")
            .fetch_optional(pool)
            .await
            .map_err(|error| {
                // 42P01, undefined_table, is also what PostgreSQL answers when
                // the schema is what is missing.
                let missing = error
                    .as_database_error()
                    .is_some_and(|e| e.code().as_deref() == Some("42P01"));
                if missing {
                    Error::NoCatalog(error)
                } else {
                    Error::Database(error)
                }
            })?;
    row.map(|(metadata,)| metadata).ok_or(Error::NoMetadata)
}
