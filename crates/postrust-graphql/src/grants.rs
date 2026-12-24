//! What the database lets the caller's own role do, for the schema it is
//! answered from.
//!
//! A permission document says which columns a role may name; the grants of the
//! database role a request runs as say which it may actually touch, and
//! PostgreSQL enforces those whatever is written here. What this adds is that
//! the schema agrees with them. `GRANT SELECT (id, title)` makes a `SELECT *`
//! fail outright, so a query has to be written with the columns the role has;
//! and a field for a column it does not have could only ever answer `permission
//! denied`.
//!
//! The grants travel on [`NameOverrides`], because every builder of a type and
//! every builder of SQL is already handed one: the names a schema was built
//! with and the columns its queries list are then the same object, and cannot
//! disagree about whose schema it is. Where there are none the schema is
//! nobody's in particular -- an administrator's -- and reads whole rows.

use crate::names::{ColumnSet, NameOverrides};
use crate::role::Verb;
use async_graphql::dynamic::Schema;
use postrust_core::api_request::QualifiedIdentifier;
use postrust_core::schema_cache::{
    Cardinality, ColumnGrant, Relationship, RolePrivileges, SchemaCache, Table, TableGrant,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

/// Every grant one database role has, by schema and table.
///
/// Compared by what it grants rather than by whose it is, so that two roles
/// that may do the same things are answered from one schema.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub(crate) struct DatabaseGrants(BTreeMap<String, BTreeMap<String, TableGrant>>);

/// What a table no grant mentions allows.
static NOTHING: LazyLock<TableGrant> = LazyLock::new(TableGrant::default);

impl DatabaseGrants {
    /// The grants of a role holding `held`.
    pub(crate) fn of(cache: &SchemaCache, held: &RolePrivileges) -> Self {
        let mut grants: BTreeMap<String, BTreeMap<String, TableGrant>> = BTreeMap::new();
        for table in cache.privileges.tables() {
            let grant = cache.privileges.on_table(held, table);
            if !grant.is_empty() {
                grants
                    .entry(table.schema.clone())
                    .or_default()
                    .insert(table.name.clone(), grant);
            }
        }
        Self(grants)
    }

    fn table(&self, schema: &str, table: &str) -> &TableGrant {
        self.0
            .get(schema)
            .and_then(|tables| tables.get(table))
            .unwrap_or(&NOTHING)
    }

    /// Whether the role is short of anything the cache says somebody may do.
    ///
    /// Where it is not, the schema built from the cache as it stands is this
    /// role's as well, and there is no second one to build.
    pub(crate) fn narrows(&self, cache: &SchemaCache) -> bool {
        cache.tables.values().any(|table| {
            let grant = self.table(&table.schema, &table.name);
            !grant.select.is_all()
                || table.insertable && !grant.insert.is_all()
                || table.updatable && !grant.update.is_all()
                || table.deletable && !grant.delete
        })
    }
}

impl NameOverrides {
    /// What the database grants on a table, or `None` where this schema is not
    /// one role's.
    fn database_grant(&self, schema: &str, table: &str) -> Option<&TableGrant> {
        self.database.as_ref().map(|all| all.table(schema, table))
    }

    /// Whether this schema is narrowed to a database role's grants at all.
    pub(crate) fn is_granted(&self) -> bool {
        self.database.is_some()
    }

    /// Whether the database lets a column be read, or named by a write.
    /// Deleting names no column, and asks about the table alone.
    pub(crate) fn database_allows(
        &self,
        schema: &str,
        table: &str,
        verb: Verb,
        column: &str,
    ) -> bool {
        self.database_grant(schema, table)
            .is_none_or(|grant| match verb {
                Verb::Select => grant.select.allows(column),
                Verb::Insert => grant.insert.allows(column),
                Verb::Update => grant.update.allows(column),
                Verb::Delete => grant.delete,
            })
    }

    /// The columns a query over this table has to list, or `None` where it may
    /// read the row whole.
    ///
    /// `*`, and any reference to the row itself, needs SELECT on every column
    /// the table has: PostgreSQL refuses the statement rather than leaving the
    /// others out.
    pub(crate) fn listed_columns(&self, schema: &str, table: &str) -> Option<&BTreeSet<String>> {
        match &self.database_grant(schema, table)?.select {
            ColumnGrant::All => None,
            ColumnGrant::Only(columns) => Some(columns),
        }
    }

    /// The select list that reads a table's rows as far as they may be read:
    /// `*`, qualified by `alias` where there is one, or the columns by name.
    pub(crate) fn row_columns(&self, schema: &str, table: &str, alias: Option<&str>) -> String {
        let qualified = |column: &str| match alias {
            Some(alias) => format!("{}.{}", postrust_sql::escape_ident(alias), column),
            None => column.to_string(),
        };
        match self.listed_columns(schema, table) {
            None => qualified("*"),
            // Nothing to read is still a row to count: `SELECT FROM t` is
            // PostgreSQL's own spelling, and one column of nothing reads the
            // same wherever a list is needed.
            Some(columns) if columns.is_empty() => "NULL AS pgrst_nothing".to_string(),
            Some(columns) => columns
                .iter()
                .map(|column| qualified(&postrust_sql::escape_ident(column)))
                .collect::<Vec<_>>()
                .join(", "),
        }
    }

    /// Whether the database lets a relationship be followed: the columns it
    /// joins on are read, on each side and in the table between them.
    pub(crate) fn database_joins(&self, relationship: &Relationship) -> bool {
        if !self.is_granted() {
            return true;
        }
        // One side of each pair of a join, as columns of `table`.
        type Side = fn(&(String, String)) -> &String;
        let (first, second): (Side, Side) = (|pair| &pair.0, |pair| &pair.1);
        let reads = |table: &QualifiedIdentifier, pairs: &[(String, String)], side: Side| {
            pairs.iter().all(|pair| {
                self.database_allows(&table.schema, &table.name, Verb::Select, side(pair))
            })
        };
        match relationship {
            Relationship::ForeignKey {
                table,
                foreign_table,
                cardinality,
                ..
            } => match cardinality {
                Cardinality::M2M(junction) => {
                    let (source, target) = (&junction.source_columns, &junction.target_columns);
                    reads(table, source, first)
                        && reads(&junction.table, source, second)
                        && reads(&junction.table, target, first)
                        && reads(foreign_table, target, second)
                }
                Cardinality::O2M { columns, .. }
                | Cardinality::M2O { columns, .. }
                | Cardinality::O2O { columns, .. } => {
                    reads(table, columns, first) && reads(foreign_table, columns, second)
                }
            },
            // The function is handed the row, whole.
            Relationship::Computed { table, .. } => {
                self.listed_columns(&table.schema, &table.name).is_none()
            }
        }
    }
}

/// Reduce a schema cache to what a database role may touch.
///
/// The same reduction [`crate::role::cache_for_role`] makes for a permission
/// document, from the grants the names carry, and made before it: what is left
/// is what the document's own permissions are then read against.
pub(crate) fn cache_for_database(cache: &SchemaCache, names: &NameOverrides) -> SchemaCache {
    let mut view = cache.clone();
    if !names.is_granted() {
        return view;
    }
    view.tables.retain(|_, table| {
        let (schema, name) = (table.schema.clone(), table.name.clone());
        let Some(grant) = names.database_grant(&schema, &name) else {
            return true;
        };
        // The flags say more than the grant: a view may be granted INSERT and
        // take none.
        table.insertable &= !grant.insert.is_empty();
        table.updatable &= !grant.update.is_empty();
        table.deletable &= grant.delete;
        let (insertable, updatable) = (table.insertable, table.updatable);
        table.columns.retain(|column, _| {
            grant.select.allows(column)
                || insertable && grant.insert.allows(column)
                || updatable && grant.update.allows(column)
        });
        // Its function is handed the row, whole.
        if !grant.select.is_all() {
            table.computed_columns.clear();
        }
        // Finding the row a key conflicts with reads the key.
        table
            .unique_constraints
            .retain(|(_, columns)| columns.iter().all(|column| grant.select.allows(column)));
        !grant.select.is_empty() || table.insertable || table.updatable || table.deletable
    });
    view.relationships
        .retain(|(source, _), _| view.tables.contains_key(source));
    crate::schema::without_functions_of_hidden_tables(cache, &mut view);
    view
}

/// Whether a role reads one column of a table: by the document, where the
/// schema is one of its roles', and by the database, where it is narrowed to a
/// role of that.
pub(crate) fn reads_column(
    names: &NameOverrides,
    role: Option<&str>,
    table: &Table,
    column: &str,
) -> bool {
    names.database_allows(&table.schema, &table.name, Verb::Select, column)
        && role.is_none_or(|role| {
            names
                .permissions(&table.schema, &table.name, role)
                .and_then(|granted| granted.select.as_ref())
                .is_some_and(|select| select.columns.allows(column))
        })
}

/// Whether a role reads anything of a table, asked the same way. Of a table
/// already reduced, so any computed field left is one it has.
pub(crate) fn reads_anything(names: &NameOverrides, role: Option<&str>, table: &Table) -> bool {
    let permitted = role.is_none_or(|role| {
        names
            .permissions(&table.schema, &table.name, role)
            .is_some_and(|granted| granted.select.is_some())
    });
    permitted
        && (role.is_none() && !names.is_granted()
            || !table.computed_columns.is_empty()
            || table
                .columns
                .keys()
                .any(|column| reads_column(names, role, table, column)))
}

/// The schemas built for database roles, as they are asked for.
///
/// Belongs to one [`GraphQLState`](crate::handler::GraphQLState), and so to one
/// load of the schema cache: a reload makes another, and starts over.
#[derive(Default)]
pub(crate) struct GrantedSchemas(Mutex<Granted>);

/// A schema being built or built, or `None` where it could not be.
type Built = Arc<OnceLock<Option<Schema>>>;

#[derive(Default)]
struct Granted {
    /// What each database role seen so far is granted, or `None` where it is
    /// short of nothing and needs no schema of its own.
    roles: HashMap<String, Option<Arc<DatabaseGrants>>>,
    /// Each distinct set of grants, once. Roles granted the same hold the same
    /// one, so that a schema is found by its address and no request compares
    /// the grants of every table.
    distinct: HashSet<Arc<DatabaseGrants>>,
    /// By the document's role, whether it includes what only a backend may
    /// name, and the address of the grants.
    schemas: HashMap<(Option<String>, bool, usize), Built>,
}

impl GrantedSchemas {
    fn lock(&self) -> std::sync::MutexGuard<'_, Granted> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// What a database role is granted, or `None` where the cache as it stands
    /// is already right for it.
    pub(crate) fn grants(&self, cache: &SchemaCache, role: &str) -> Option<Arc<DatabaseGrants>> {
        // Every role the cache has not heard of is one role, which may do what
        // PUBLIC may: a name is the caller's to choose, and not one to keep an
        // entry for. No PostgreSQL role has an empty name.
        let known = cache.privileges.knows_role(role);
        let entry = if known { role } else { "" };
        let mut granted = self.lock();
        if let Some(found) = granted.roles.get(entry) {
            return found.clone();
        }
        if !known {
            tracing::warn!(
                "GraphQL: the database role \"{role}\" was not one this connection could become \
                 when the schema cache was loaded, so it is served what PUBLIC is granted; \
                 reload the schema cache if it is new"
            );
        }
        let grants = Arc::new(DatabaseGrants::of(cache, &cache.privileges.of_role(role)));
        let kept = grants.narrows(cache).then(|| {
            let kept = granted.distinct.get(&grants).cloned();
            kept.unwrap_or_else(|| {
                granted.distinct.insert(Arc::clone(&grants));
                grants
            })
        });
        granted.roles.insert(entry.to_string(), kept.clone());
        kept
    }

    /// The schema for these grants, made by `build` the first time. Requests
    /// that arrive meanwhile wait for it; those of other roles do not.
    pub(crate) fn schema(
        &self,
        role: Option<&str>,
        backend: bool,
        grants: Arc<DatabaseGrants>,
        build: impl FnOnce(Arc<DatabaseGrants>) -> Option<Schema>,
    ) -> Option<Schema> {
        let key = (
            role.map(str::to_string),
            backend,
            Arc::as_ptr(&grants) as usize,
        );
        let cell = Arc::clone(self.lock().schemas.entry(key).or_default());
        cell.get_or_init(|| build(grants)).clone()
    }
}

/// The columns a document names for a role, by table and verb, that `allows`
/// says no to. A permission on `"*"` names none: it means the columns there
/// are, and is as narrow as they turn out to be.
fn withheld(
    cache: &SchemaCache,
    names: &NameOverrides,
    role: &str,
    allows: Allows<'_>,
) -> Vec<String> {
    let mut tables: Vec<&Table> = cache.tables.values().collect();
    tables.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
    let mut found = Vec::new();
    for table in tables {
        let Some(granted) = names.permissions(&table.schema, &table.name, role) else {
            continue;
        };
        let columns = [
            (
                Verb::Select,
                "select",
                granted.select.as_ref().map(|select| &select.columns),
            ),
            (Verb::Insert, "insert", granted.write_columns(Verb::Insert)),
            (Verb::Update, "update", granted.write_columns(Verb::Update)),
        ];
        for (verb, called, columns) in columns {
            let Some(ColumnSet::Named(columns)) = columns else {
                continue;
            };
            let missing: Vec<&str> = columns
                .iter()
                .map(String::as_str)
                .filter(|column| !allows(table, verb, column))
                .collect();
            if !missing.is_empty() {
                found.push(format!(
                    "{called} on {}.{} ({})",
                    table.schema,
                    table.name,
                    missing.join(", ")
                ));
            }
        }
    }
    found
}

/// The columns a document's own conditions and presets use for a role, by
/// table, that `allows` says no to.
fn needed(
    cache: &SchemaCache,
    names: &NameOverrides,
    role: &str,
    allows: Allows<'_>,
) -> Vec<String> {
    let mut tables: Vec<&Table> = cache.tables.values().collect();
    tables.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
    let mut found = Vec::new();
    for table in tables {
        let Some(granted) = names.permissions(&table.schema, &table.name, role) else {
            continue;
        };
        // What the document itself reads and writes on the role's behalf. A
        // row filter or a check is a condition in the statement, and
        // PostgreSQL wants SELECT on a column to compare it, whatever the
        // statement is; a preset is a column written. Without the grant every
        // request the permission covers is refused by the database, and
        // nothing can be left out of the schema to prevent it.
        let none = serde_json::Value::Null;
        let select = granted.select.as_ref();
        let insert = granted.insert.as_ref();
        let update = granted.update.as_ref();
        let delete = granted.delete.as_ref();
        let conditions = [
            ("the select filter", select.map_or(&none, |p| &p.filter)),
            ("the insert check", insert.map_or(&none, |p| &p.check)),
            ("the update filter", update.map_or(&none, |p| &p.filter)),
            ("the update check", update.map_or(&none, |p| &p.check)),
            ("the delete filter", delete.map_or(&none, |p| &p.filter)),
        ];
        for (called, condition) in conditions {
            let mut read = BTreeSet::new();
            compared(table, condition, &mut read);
            read.retain(|column| !allows(table, Verb::Select, column));
            if !read.is_empty() {
                found.push(format!(
                    "{called} on {}.{} to read ({})",
                    table.schema,
                    table.name,
                    read.into_iter().collect::<Vec<_>>().join(", ")
                ));
            }
        }
        let presets = [
            (Verb::Insert, "the insert preset", insert.map(|p| &p.set)),
            (Verb::Update, "the update preset", update.map(|p| &p.set)),
        ];
        for (verb, called, set) in presets {
            let written: BTreeSet<&str> = set
                .into_iter()
                .flat_map(|set| set.keys())
                .map(String::as_str)
                .filter(|column| table.get_column(column).is_some())
                .filter(|column| !allows(table, verb, column))
                .collect();
            if !written.is_empty() {
                found.push(format!(
                    "{called} on {}.{} to write ({})",
                    table.schema,
                    table.name,
                    written.into_iter().collect::<Vec<_>>().join(", ")
                ));
            }
        }
    }
    found
}

/// The columns of `table` a boolean expression compares.
///
/// Its own columns only: what is written under a relationship is about
/// another table, whose grants are another question, and what is written
/// under a column is an operator and its operand.
fn compared<'c>(table: &Table, condition: &'c serde_json::Value, found: &mut BTreeSet<&'c str>) {
    match condition {
        serde_json::Value::Array(all) => all
            .iter()
            .for_each(|condition| compared(table, condition, found)),
        serde_json::Value::Object(map) => {
            for (key, inner) in map {
                match key.as_str() {
                    "_and" | "$and" | "_or" | "$or" | "_not" | "$not" => {
                        compared(table, inner, found)
                    }
                    column if table.get_column(column).is_some() => {
                        found.insert(column);
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// Say which columns a document gives a role that the database role its
/// requests run as was not granted. They are left out of its schema.
pub(crate) fn warn_of_shortfall(
    cache: &SchemaCache,
    names: &NameOverrides,
    role: &str,
    database_role: &str,
) {
    for missing in withheld(cache, names, role, &|table, verb, column| {
        names.database_allows(&table.schema, &table.name, verb, column)
    }) {
        tracing::warn!(
            "GraphQL: the permissions of role \"{role}\" allow {missing}, which the database \
             role \"{database_role}\" is not granted; left out of what it is served"
        );
    }
    for missing in needed(cache, names, role, &|table, verb, column| {
        names.database_allows(&table.schema, &table.name, verb, column)
    }) {
        tracing::warn!(
            "GraphQL: the permissions of role \"{role}\" need {missing}, which the database \
             role \"{database_role}\" is not granted; the database will refuse what they cover"
        );
    }
}

/// The columns the document gives its roles that no database role was granted,
/// on tables where some role was granted something: a grant forgotten, rather
/// than a database whose requests run as a superuser and that needs none.
fn ungrantable(cache: &SchemaCache, names: &NameOverrides) -> Vec<(String, String)> {
    ungranted(cache, names, withheld)
}

/// The same, of what the document's own conditions and presets use.
fn unusable(cache: &SchemaCache, names: &NameOverrides) -> Vec<(String, String)> {
    ungranted(cache, names, needed)
}

/// Whether the database lets a column of a table be used for a verb.
type Allows<'a> = &'a dyn Fn(&Table, Verb, &str) -> bool;

/// [`withheld`] or [`needed`].
type Finder = fn(&SchemaCache, &NameOverrides, &str, Allows<'_>) -> Vec<String>;

/// What `find` turns up for each role when asked of every role's grants at
/// once.
fn ungranted(cache: &SchemaCache, names: &NameOverrides, find: Finder) -> Vec<(String, String)> {
    let anyone = cache.privileges.of_anyone();
    let grants: HashMap<QualifiedIdentifier, TableGrant> = cache
        .tables
        .keys()
        .map(|table| (table.clone(), cache.privileges.on_table(&anyone, table)))
        .collect();
    let mut found = Vec::new();
    for role in names.roles() {
        if role == postrust_auth::hasura::ADMIN_ROLE {
            continue;
        }
        let missing = find(cache, names, role, &|table, verb, column| {
            grants
                .get(&table.qualified_identifier())
                .is_none_or(|grant| {
                    grant.is_empty()
                        || match verb {
                            Verb::Select => grant.select.allows(column),
                            Verb::Insert => grant.insert.allows(column),
                            Verb::Update => grant.update.allows(column),
                            Verb::Delete => grant.delete,
                        }
                })
        });
        found.extend(missing.into_iter().map(|m| (role.to_string(), m)));
    }
    found
}

/// Warn at start-up of what [`ungrantable`] finds. Which database role a
/// request runs as is known only when it arrives, so what one role is short of
/// that another has is said then, by [`warn_of_shortfall`].
pub(crate) fn warn_of_ungrantable(cache: &SchemaCache, names: &NameOverrides) {
    for (role, missing) in ungrantable(cache, names) {
        tracing::warn!(
            "GraphQL: the permissions of role \"{role}\" allow {missing}, which no database role \
             but a superuser is granted; GRANT it to the role its requests run as, or it is left \
             out of what they are served"
        );
    }
    for (role, missing) in unusable(cache, names) {
        tracing::warn!(
            "GraphQL: the permissions of role \"{role}\" need {missing}, which no database role \
             but a superuser is granted; GRANT it to the role its requests run as, or the \
             database will refuse what they cover"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `note(id, title, secret)`, all of it `owner`'s, of which `a` and `b`
    /// read two columns, `c` one, and `root` everything.
    fn cache() -> SchemaCache {
        let column = |name: &str| {
            json!([name, {"name": name, "description": null, "nullable": true,
                "data_type": "text", "nominal_type": "text", "max_len": null, "default": null,
                "enum_values": [], "is_pk": name == "id", "position": 1,
                "always_generated": false, "domain_type": null}])
        };
        let columns: serde_json::Map<String, serde_json::Value> = ["id", "title", "secret"]
            .iter()
            .map(|name| (name.to_string(), column(name)[1].clone()))
            .collect();
        let note = json!({"schema": "public", "name": "note"});
        let only = |columns: &[&str]| json!({"select": {"Only": columns}});
        let holds = |role: &str| json!({"holds": [role]});
        serde_json::from_value(json!({
            "tables": [[note, {"schema": "public", "name": "note", "description": null,
                "is_view": false, "is_partitioned": false, "insertable": true, "updatable": true,
                "deletable": true, "pk_cols": ["id"], "unique_constraints": [],
                "columns": columns, "computed_columns": {}}]],
            "relationships": [], "routines": [], "timezones": [], "pg_version": 160000,
            "media_handlers": [], "representations": [],
            "privileges": {
                "tables": [[note, {"column_count": 3, "roles": {
                    "a": only(&["id", "title"]), "b": only(&["id", "title"]),
                    "c": only(&["id"])}}]],
                "roles": {"a": holds("a"), "b": holds("b"), "c": holds("c"),
                          "root": {"superuser": true}}}
        }))
        .expect("a cache")
    }

    #[test]
    fn roles_granted_the_same_share_a_schema_and_a_superuser_needs_none() {
        let cache = cache();
        let schemas = GrantedSchemas::default();
        let (a, b) = (schemas.grants(&cache, "a"), schemas.grants(&cache, "b"));
        let (a, b) = (a.expect("a is narrowed"), b.expect("b is narrowed"));
        assert!(Arc::ptr_eq(&a, &b));
        let c = schemas.grants(&cache, "c").expect("c is narrowed");
        assert!(!Arc::ptr_eq(&a, &c));
        assert!(schemas.grants(&cache, "root").is_none());
    }

    #[test]
    fn names_nobody_knows_are_kept_as_one() {
        let cache = cache();
        let schemas = GrantedSchemas::default();
        for name in ["x", "y", "z"] {
            let grants = schemas.grants(&cache, name).expect("narrowed");
            assert_eq!(*grants, DatabaseGrants::default());
        }
        assert_eq!(schemas.lock().roles.len(), 1);
    }

    #[test]
    fn a_column_no_role_was_granted_is_named_at_start_up() {
        let names = |columns: &str| {
            NameOverrides::parse(&format!(
                r#"{{"public.note": {{"permissions": {{"user": {{
                    "select": {{"columns": {columns}, "filter": {{}}}}}}}}}}}}"#
            ))
            .expect("a document")
        };
        assert_eq!(
            ungrantable(&cache(), &names(r#"["id", "title", "secret"]"#)),
            [(
                "user".to_string(),
                "select on public.note (secret)".to_string()
            )]
        );
        assert!(ungrantable(&cache(), &names(r#"["id"]"#)).is_empty());
        // Every column there is, however few they turn out to be.
        assert!(ungrantable(&cache(), &names(r#""*""#)).is_empty());
    }

    /// A filter or a check compares columns and a preset writes one, on the
    /// role's behalf: the database refuses those too where it granted nothing,
    /// and no field can be left out to prevent it.
    #[test]
    fn a_column_the_document_itself_uses_is_named_too() {
        let names = NameOverrides::parse(
            r#"{"public.note": {"permissions": {"user": {
                "select": {"columns": ["id"], "filter": {"_or": [
                    {"secret": {"_eq": "X-Hasura-User-Id"}},
                    {"_not": {"title": {"_is_null": true}}},
                    {"elsewhere": {"secret": {"_eq": 1}}}]}},
                "insert": {"columns": [], "check": {"id": {"_gt": 0}},
                    "set": {"secret": "X-Hasura-User-Id"}},
                "delete": {"filter": {"secret": {"_eq": "x"}}}}}}}"#,
        )
        .expect("a document");
        // `title` is granted to somebody and `id` to everybody who has
        // anything; `secret` to nobody, to read or to write.
        assert_eq!(
            unusable(&cache(), &names)
                .into_iter()
                .map(|(_, missing)| missing)
                .collect::<Vec<_>>(),
            [
                "the select filter on public.note to read (secret)",
                "the delete filter on public.note to read (secret)",
                "the insert preset on public.note to write (secret)",
            ]
        );
    }

    #[test]
    fn the_whole_row_is_read_only_where_all_of_it_may_be() {
        let cache = cache();
        let mut names = NameOverrides::default();
        assert_eq!(names.row_columns("public", "note", Some("t")), "\"t\".*");
        let grants = DatabaseGrants::of(&cache, &cache.privileges.of_role("a"));
        names.database = Some(Arc::new(grants));
        assert_eq!(
            names.row_columns("public", "note", Some("t")),
            "\"t\".\"id\", \"t\".\"title\""
        );
        let view = cache_for_database(&cache, &names);
        let note = view.tables.values().next().expect("note is there");
        assert_eq!(note.columns.keys().collect::<Vec<_>>(), ["id", "title"]);
        assert!(!note.insertable && !note.updatable && !note.deletable);
    }
}
