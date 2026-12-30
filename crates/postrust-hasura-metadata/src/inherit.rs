//! Inherited roles, resolved into ordinary permissions.
//!
//! An inherited role is a name and a set of parents, and Hasura works out what
//! it may do from what they may. The document has no such thing, so it is
//! worked out here instead, and what comes out is a role like any other.
//!
//! # What Hasura does
//!
//! Read from graphql-engine 2.48.1. Paths are below `server/src-lib/Hasura`.
//!
//! - **A permission of the role's own wins**, one table and one verb at a time
//!   (`resolveSelectPermission` and `resolveCheckTablePermission` in
//!   `RQL/DDL/Schema/Cache/Permission.hs`). The rest is still inherited.
//! - **select** (`CombinedSelPermInfo` in `Table/Cache.hs`): the rows are
//!   those any parent admits. A column or computed field any parent grants is
//!   in the schema, and reads as null in a row that no parent granting it
//!   admits. `limit` is the largest one *given*: a parent without a limit does
//!   not lift another's. `allow_aggregations` needs one parent. The root
//!   fields are the union, and one parent without a list means all of them.
//! - **insert, update, delete** (`CheckPermission` in
//!   `RQL/Types/Roles/Internal.hs`): inherited only where every parent that
//!   has one has the same one. Where two differ the role has none, and Hasura
//!   lists it as inconsistent.
//! - **A function** (`mkBooleanPermissionMap`, same file as the first): one
//!   parent is enough.
//! - **A parent may be an inherited role**, and is resolved first. A cycle is
//!   refused (`orderRoles`).
//! - **A parent nothing else mentions** makes the whole role inconsistent, and
//!   it inherits nothing from the others either (`resolveInheritedRole` in
//!   `RQL/DDL/InheritedRoles.hs`). A permission on a function does not count as
//!   a mention.
//!
//! # What the document can say
//!
//! Everything but the nulls: it has one list of columns for all of a role's
//! rows. See [`combine_selects`] for what is written instead. The result may
//! be stricter than Hasura's, with a warning, and is never looser. There is no
//! warning where the two agree, which includes a write withheld because
//! Hasura withholds it.

use crate::convert::{keep, Warning, PERMISSION_KEYS};
use crate::value::{list, name, says_something};
use crate::Error;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};

/// Not a role permissions apply to. Hasura refuses a permission for it and
/// ignores one it would have inherited, so nothing is inherited through it.
const ADMIN: &str = "admin";

/// The inherited roles, parents before children.
#[derive(Debug, Default)]
pub(crate) struct Inheritance {
    roles: Vec<(String, Vec<String>)>,
}

impl Inheritance {
    /// Read `inherited_roles`. `tables` are those of every source: a role is
    /// one thing across all of them.
    pub(crate) fn read(
        metadata: &Value,
        tables: &[&Value],
        warnings: &mut Vec<Warning>,
    ) -> Result<Self, Error> {
        let mut defined = definitions(metadata)?;
        let mut known = mentioned(metadata, tables);
        known.extend(defined.iter().map(|(role, _)| role.clone()));
        known.remove(ADMIN);

        // Before looking for cycles, as Hasura does: a role with a parent that
        // is not there has no parents at all, and so is in no cycle.
        for (role, parents) in &mut defined {
            let missing: Vec<_> = parents
                .iter()
                .filter(|parent| !known.contains(*parent))
                .map(String::as_str)
                .collect();
            if !missing.is_empty() {
                warnings.push(Warning {
                    at: format!("inherited_roles[{role}]"),
                    message: format!(
                        "nothing in this metadata grants its parent {} anything. Hasura calls \
                         such a role inconsistent and has it inherit nothing, and nothing is \
                         inherited here; that is stricter than Hasura if the parent is only \
                         mentioned somewhere this does not read",
                        missing.join(", ")
                    ),
                });
                parents.clear();
            }
        }
        in_order(defined).map(|roles| Self { roles })
    }

    /// Roles that may call a function, given those it names.
    pub(crate) fn extend_callers(&self, callers: &mut Vec<Value>) {
        for (role, parents) in self.inheriting() {
            let has = |role: &String| role != ADMIN && callers.iter().any(|c| c == role);
            if !has(role) && parents.iter().any(has) {
                callers.push(role.as_str().into());
            }
        }
    }

    /// What the inherited roles may do with one table, as
    /// `(role, verb, permission)`, given the table's own entry.
    ///
    /// `key` is the table's, for the warnings.
    pub(crate) fn permissions(
        &self,
        entry: &Value,
        key: &str,
        warnings: &mut Vec<Warning>,
    ) -> Vec<(String, &'static str, Value)> {
        let mut inherited = Vec::new();
        for (verb, _) in PERMISSION_KEYS {
            let field = format!("{verb}_permissions");
            // The last one said, as for any role. One that could not be read
            // is here too: it is still the role's own, and inheriting in its
            // place could grant what it was written to refuse.
            let mut own: HashMap<&str, Vec<&Value>> = HashMap::new();
            for granted in list(entry, &field) {
                if let Some(role) = name(granted, "role").filter(|role| *role != ADMIN) {
                    let permission = granted.get("permission").unwrap_or(&Value::Null);
                    own.insert(role, vec![permission]);
                }
            }

            let mut withheld: HashMap<&str, String> = HashMap::new();
            for (role, parents) in self.inheriting() {
                if own.contains_key(role.as_str()) {
                    continue;
                }
                let from: Vec<&Value> = parents
                    .iter()
                    .filter_map(|parent| own.get(parent.as_str()))
                    .flatten()
                    .copied()
                    .collect();
                // A write a parent might have had: what this role would have
                // got depends on it, so what the others have does not settle
                // anything.
                let in_doubt = parents.iter().find_map(|p| withheld.get(p.as_str()));

                let result = match (in_doubt, *verb) {
                    (Some(reason), _) => Err(reason.clone()),
                    (None, _) if from.is_empty() => continue,
                    (None, "select") => combine_selects(&from),
                    (None, verb) => match agree(verb, &from) {
                        Ok(true) => Ok((keep(verb, readable(from[0])).0, None)),
                        // As in Hasura, so there is nothing to report, and a
                        // role inheriting from this one gets nothing from it.
                        Ok(false) => continue,
                        Err(reason) => Err(reason),
                    },
                };
                let mut warn = |message: String| {
                    warnings.push(Warning {
                        at: format!("{key} {field}[{role}]"),
                        message,
                    });
                };
                match result {
                    Ok((permission, stricter)) => {
                        if let Some(message) = stricter {
                            warn(message);
                        }
                        if !permission.is_empty() {
                            inherited.push((role.clone(), *verb, Value::Object(permission)));
                        }
                        // A child is combined from what the parents were
                        // written with, not from what is left of them here,
                        // which for a write is one permission and for a select
                        // is what combining twice comes to in Hasura.
                        own.insert(
                            role,
                            if *verb == "select" {
                                from
                            } else {
                                vec![from[0]]
                            },
                        );
                    }
                    Err(reason) => {
                        warn(format!(
                            "is not inherited, which is stricter than Hasura where it would be: {reason}"
                        ));
                        withheld.insert(role, reason);
                    }
                }
            }
        }
        inherited
    }

    fn inheriting(&self) -> impl Iterator<Item = &(String, Vec<String>)> {
        self.roles.iter().filter(|(role, _)| role != ADMIN)
    }
}

/// The definitions, checked. One that could not be read would be a role with
/// no access and nobody told, so anything unexpected is an error.
fn definitions(metadata: &Value) -> Result<Vec<(String, Vec<String>)>, Error> {
    let Some(given) = metadata
        .get("inherited_roles")
        .filter(|v| says_something(v))
    else {
        return Ok(Vec::new());
    };
    let shape = || {
        Error::Shape(
            "\"inherited_roles\" is not a list of objects with a \"role_name\" and a \
             \"role_set\" of names"
                .to_string(),
        )
    };
    let mut defined: Vec<(String, Vec<String>)> = Vec::new();
    for entry in given.as_array().ok_or_else(shape)? {
        let role = name(entry, "role_name").ok_or_else(shape)?;
        // Hasura refuses this too; which of the two was meant is a guess.
        if defined.iter().any(|(named, _)| named == role) {
            return Err(Error::Shape(format!(
                "the inherited role \"{role}\" is defined twice"
            )));
        }
        let mut parents: Vec<String> = Vec::new();
        for parent in entry
            .get("role_set")
            .and_then(Value::as_array)
            .ok_or_else(shape)?
        {
            let parent = parent.as_str().ok_or_else(shape)?;
            if !parents.iter().any(|named| named == parent) {
                parents.push(parent.to_string());
            }
        }
        defined.push((role.to_string(), parents));
    }
    Ok(defined)
}

/// Every role Hasura has heard of other than by inheritance: `allRoleNames` in
/// `RQL/DDL/Schema/Cache.hs`. It does not look at functions.
fn mentioned(metadata: &Value, tables: &[&Value]) -> HashSet<String> {
    let mut roles = HashSet::new();
    let mut take = |holder: &Value, field: &str| {
        roles.extend(
            list(holder, field)
                .iter()
                .filter_map(|granted| name(granted, "role"))
                .map(str::to_string),
        );
    };
    for table in tables {
        for (verb, _) in PERMISSION_KEYS {
            take(table, &format!("{verb}_permissions"));
        }
    }
    for source in list(metadata, "sources") {
        for model in list(source, "logical_models") {
            take(model, "select_permissions");
        }
        for query in list(source, "native_queries") {
            take(
                query.get("returns").unwrap_or(&Value::Null),
                "select_permissions",
            );
        }
    }
    for section in ["actions", "remote_schemas"] {
        for entry in list(metadata, section) {
            take(entry, "permissions");
        }
    }
    roles
}

/// Parents before children, or an error naming a cycle.
fn in_order(mut waiting: Vec<(String, Vec<String>)>) -> Result<Vec<(String, Vec<String>)>, Error> {
    let mut ordered = Vec::with_capacity(waiting.len());
    loop {
        let names: HashSet<String> = waiting.iter().map(|(role, _)| role.clone()).collect();
        let (stuck, ready): (Vec<_>, Vec<_>) = waiting
            .into_iter()
            .partition(|(_, parents)| parents.iter().any(|parent| names.contains(parent)));
        if stuck.is_empty() {
            ordered.extend(ready);
            return Ok(ordered);
        }
        if ready.is_empty() {
            return Err(Error::InheritedRoleCycle(cycle(&stuck)));
        }
        ordered.extend(ready);
        waiting = stuck;
    }
}

/// One cycle among roles every one of which has a parent among them.
fn cycle(stuck: &[(String, Vec<String>)]) -> String {
    let mut path: Vec<&str> = Vec::new();
    let mut at = stuck.first().map(|(role, _)| role.as_str());
    while let Some(role) = at {
        if let Some(start) = path.iter().position(|seen| *seen == role) {
            path.push(role);
            return path[start..].join(" -> ");
        }
        path.push(role);
        at = stuck
            .iter()
            .find(|(named, _)| named == role)
            .and_then(|(_, parents)| {
                parents
                    .iter()
                    .find(|parent| stuck.iter().any(|(named, _)| named == *parent))
            })
            .map(String::as_str);
    }
    path.join(" -> ")
}

/// A set of columns, `"*"` being one that cannot be listed from here.
#[derive(Clone, PartialEq)]
enum Columns {
    All,
    Named(BTreeSet<String>),
}

impl Columns {
    fn read(value: Option<&Value>) -> Option<Self> {
        match value? {
            Value::String(all) if all == "*" => Some(Self::All),
            value => names(value).map(|named| Self::Named(named.into_iter().collect())),
        }
    }

    fn or(self, other: Self) -> Self {
        match (self, other) {
            (Self::Named(mut a), Self::Named(b)) => {
                a.extend(b);
                Self::Named(a)
            }
            _ => Self::All,
        }
    }

    fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::All, other) | (other, Self::All) => other,
            (Self::Named(a), Self::Named(b)) => Self::Named(a.intersection(&b).cloned().collect()),
        }
    }

    /// What is in this and not in `kept`, for a person to read.
    fn beyond(&self, kept: &Self) -> Option<String> {
        match (self, kept) {
            (_, Self::All) => None,
            (Self::All, Self::Named(kept)) if kept.is_empty() => Some("every column".to_string()),
            (Self::All, Self::Named(kept)) => {
                Some(format!("every column but {}", joined(kept.iter())))
            }
            (Self::Named(all), Self::Named(kept)) => {
                let beyond: Vec<_> = all.difference(kept).collect();
                (!beyond.is_empty()).then(|| joined(beyond.into_iter()))
            }
        }
    }

    fn to_json(&self) -> Value {
        match self {
            Self::All => "*".into(),
            Self::Named(named) => json!(named),
        }
    }
}

fn joined<'a>(names: impl Iterator<Item = &'a String>) -> String {
    names.map(String::as_str).collect::<Vec<_>>().join(", ")
}

/// A list of names, or `None` where it is not one.
fn names(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|name| name.as_str().map(str::to_string))
        .collect()
}

/// A key's value, `null` being the same as not there.
fn given<'a>(permission: &'a Value, key: &str) -> Option<&'a Value> {
    permission.get(key).filter(|value| !value.is_null())
}

/// The permission as a map. Only used once [`obstacle`] has found it is one.
fn readable(permission: &Value) -> &Map<String, Value> {
    static EMPTY: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
    permission
        .as_object()
        .unwrap_or_else(|| EMPTY.get_or_init(Map::new))
}

/// Why a parent's permission cannot be handed on, if it cannot.
///
/// For the parent itself, a key this server does not read is dropped with a
/// warning that it may be allowed more. That is not repeated here: what is
/// worked out for another role is never looser than what it was worked out
/// from.
fn obstacle(verb: &str, permission: &Value) -> Option<String> {
    let rows = if verb == "insert" { "check" } else { "filter" };
    if !permission.get(rows).is_some_and(Value::is_object) {
        return Some(format!("a parent's permission has no \"{rows}\""));
    }
    let map = readable(permission);
    let mut unread = keep(verb, map).1;
    unread.retain(|key| map.get(*key).is_some_and(says_something));
    (!unread.is_empty()).then(|| {
        format!(
            "a parent's permission says {}, which this server does not read",
            unread.join(", ")
        )
    })
}

/// A select permission, taken apart.
struct Select<'a> {
    columns: Columns,
    computed: Columns,
    filter: &'a Value,
    limit: Option<u64>,
    aggregates: bool,
    /// The query root's list and the subscription root's; `None` is all.
    roots: [Option<Vec<String>>; 2],
}

const ROOTS: [&str; 2] = ["query_root_fields", "subscription_root_fields"];

impl<'a> Select<'a> {
    fn read(permission: &'a Value) -> Result<Self, String> {
        if let Some(reason) = obstacle("select", permission) {
            return Err(reason);
        }
        let read = || {
            let optional = |key| match given(permission, key) {
                None => Some(None),
                Some(value) => names(value).map(Some),
            };
            Some(Self {
                columns: Columns::read(permission.get("columns"))?,
                computed: Columns::Named(
                    optional("computed_fields")?
                        .unwrap_or_default()
                        .into_iter()
                        .collect(),
                ),
                filter: permission.get("filter")?,
                limit: match given(permission, "limit") {
                    None => None,
                    Some(limit) => Some(limit.as_u64()?),
                },
                aggregates: match given(permission, "allow_aggregations") {
                    None => false,
                    Some(allowed) => allowed.as_bool()?,
                },
                roots: [optional(ROOTS[0])?, optional(ROOTS[1])?],
            })
        };
        read().ok_or_else(|| "a parent's permission is not in a shape Hasura writes".to_string())
    }
}

/// One permission out of several, and how it is stricter than Hasura's, if it
/// is.
///
/// Take the parents `employee`, who sees `name` and `salary` in the row
/// `{"id": "X-Hasura-User-Id"}`, and `manager`, who sees `name` and `remarks`
/// in the rows `{"manager_id": "X-Hasura-User-Id"}`. Hasura gives a role with
/// both parents the rows of both and all three columns, with `salary` null in
/// a row that is only there by way of `manager`, and `remarks` null in one
/// only there by way of `employee`.
///
/// The document has one list of columns for every row, so the ways to write
/// that down are these:
///
/// - All three columns and both parents' rows. This shows the salary of
///   everybody managed, which neither parent can see and Hasura hides.
/// - All three columns and the rows both admit. Nothing leaks, and nearly
///   every row is gone.
/// - The columns both grant, `name`, and both parents' rows. Every row Hasura
///   returns is here, and every value in it is the one Hasura returns; what is
///   missing is `salary` and `remarks`.
///
/// The last is what is written, with a warning that names what is missing.
///
/// "Granted by every parent" is more than it takes. Hasura shows a column in
/// every row when the parents granting it admit, between them, every row there
/// is, so a column is also kept where
///
/// - every *distinct* filter has a parent granting the column, two parents
///   with one filter admitting the same rows; or
/// - a parent whose filter admits everything grants it.
///
/// Computed fields follow the columns' rule, in Hasura and here.
fn combine_selects(from: &[&Value]) -> Result<(Map<String, Value>, Option<String>), String> {
    let parents = from
        .iter()
        .map(|permission| Select::read(permission))
        .collect::<Result<Vec<_>, _>>()?;
    if let [only] = from {
        return Ok((keep("select", readable(only)).0, None));
    }

    // One entry per distinct filter, with everything granted under it.
    struct Rows<'a> {
        normal: Value,
        filter: &'a Value,
        columns: Columns,
        computed: Columns,
    }
    let mut rows: Vec<Rows> = Vec::new();
    for parent in &parents {
        let normal = normal(parent.filter);
        match rows.iter_mut().find(|same| same.normal == normal) {
            Some(same) => {
                same.columns = same.columns.clone().or(parent.columns.clone());
                same.computed = same.computed.clone().or(parent.computed.clone());
            }
            None => rows.push(Rows {
                normal,
                filter: parent.filter,
                columns: parent.columns.clone(),
                computed: parent.computed.clone(),
            }),
        }
    }
    let everything = rows.iter().position(|rows| rows.normal == json!([]));

    let shown = |of: fn(&Rows) -> Columns| match everything {
        Some(at) => of(&rows[at]),
        None => rows.iter().map(of).fold(Columns::All, Columns::and),
    };
    let granted = |of: fn(&Rows) -> Columns| {
        rows.iter()
            .map(of)
            .fold(Columns::Named(BTreeSet::new()), Columns::or)
    };
    let columns = shown(|rows| rows.columns.clone());
    let computed = shown(|rows| rows.computed.clone());
    let missing: Vec<String> = [
        granted(|rows| rows.columns.clone()).beyond(&columns),
        granted(|rows| rows.computed.clone())
            .beyond(&computed)
            .map(|fields| format!("computed fields {fields}")),
    ]
    .into_iter()
    .flatten()
    .collect();

    let filter = match everything {
        _ if rows.len() == 1 => rows[0].filter.clone(),
        // Hasura refuses a request without a session variable that any
        // parent's filter names, so the others are only dropped where they
        // name none. Where they stay, "every row" is written as `not (or [])`:
        // the server leaves an `{}` out of an `_or`, which would turn it
        // round into *only* the others' rows.
        Some(at) => {
            let others: Vec<_> = rows
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != at)
                .map(|(_, rows)| rows.filter.clone())
                .collect();
            if others.iter().any(names_a_session_variable) {
                let mut any = vec![json!({"_not": {"_or": []}})];
                any.extend(others);
                json!({ "_or": any })
            } else {
                json!({})
            }
        }
        None => json!({"_or": rows.iter().map(|rows| rows.filter).collect::<Vec<_>>()}),
    };

    let mut combined = Map::new();
    let aggregates = parents.iter().any(|parent| parent.aggregates);
    let none = Columns::Named(BTreeSet::new());
    if missing.is_empty() || columns != none || computed != none || aggregates {
        combined.insert("columns".to_string(), columns.to_json());
        combined.insert("filter".to_string(), filter);
        if let Some(limit) = parents.iter().filter_map(|parent| parent.limit).max() {
            combined.insert("limit".to_string(), limit.into());
        }
        if aggregates {
            combined.insert("allow_aggregations".to_string(), true.into());
        }
        if computed != none {
            combined.insert("computed_fields".to_string(), computed.to_json());
        }
        for (i, key) in ROOTS.into_iter().enumerate() {
            let lists: Option<Vec<_>> = parents.iter().map(|p| p.roots[i].as_ref()).collect();
            if let Some(lists) = lists {
                let union: BTreeSet<_> = lists.into_iter().flatten().collect();
                combined.insert(key.to_string(), json!(union));
            }
        }
    }

    let stricter = (!missing.is_empty()).then(|| {
        format!(
            "leaves {} out of every row, which is stricter than Hasura: not every parent grants \
             the same, and what Hasura shows in some rows and answers null for in the others \
             cannot be written down here{}",
            missing.join(" and "),
            if combined.is_empty() {
                "; nothing is left, so the role may not read the table"
            } else {
                ""
            }
        )
    });
    Ok((combined, stricter))
}

/// Whether Hasura would find these write permissions the same.
///
/// Its comparison is of the permissions as resolved against the database, with
/// `"*"` listed out, and in part ignores order. So there are three answers:
/// they are written alike and must be (`true`); they differ in a way no
/// reading of them removes (`false`); or it cannot be told from here, and
/// granting would be a guess (`Err`).
fn agree(verb: &str, from: &[&Value]) -> Result<bool, String> {
    let (first, rest) = from.split_first().ok_or("no parent has one")?;
    let differ = from
        .iter()
        .enumerate()
        .any(|(i, a)| from[..i].iter().any(|b| surely_differ(a, b)));
    if differ {
        return Ok(false);
    }
    if let Some(reason) = from
        .iter()
        .find_map(|permission| obstacle(verb, permission))
    {
        return Err(reason);
    }
    if rest.iter().all(|other| spelt(other) == spelt(first)) {
        return Ok(true);
    }
    Err(
        "the parents' permissions are not written alike but may mean the same, and Hasura only \
         inherits one they agree on; give the role a permission of its own, or write them the same"
            .to_string(),
    )
}

/// A write permission with only the spelling Hasura cannot tell apart removed:
/// a key left out or at its default, and the order of the columns.
fn spelt(permission: &Value) -> Map<String, Value> {
    let mut spelt = keep_said(readable(permission));
    let columns = Columns::read(spelt.get("columns"));
    if let Some(columns) = columns.filter(|columns| *columns != Columns::All) {
        spelt.insert("columns".to_string(), columns.to_json());
    } else if spelt.get("columns") == Some(&"*".into()) {
        // An insert that names no columns covers them all.
        spelt.remove("columns");
    }
    spelt
}

fn keep_said(permission: &Map<String, Value>) -> Map<String, Value> {
    permission
        .iter()
        .filter(|(key, value)| match key.as_str() {
            // `{}` is a check that anything passes, which is not no check.
            "filter" | "check" => !value.is_null(),
            // No columns is not every column.
            "columns" => !value.is_null(),
            // Hasura discards it.
            "allow_upsert" => false,
            _ => says_something(value),
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// Whether two write permissions differ however they are read.
fn surely_differ(a: &Value, b: &Value) -> bool {
    let presets = |permission: &Value| match given(permission, "set") {
        Some(set) => operand(set),
        None => json!({}),
    };
    // A column with a preset is not one a request may write, listed or not.
    let writable = |permission: &Value| match Columns::read(given(permission, "columns")) {
        Some(Columns::Named(mut named)) => {
            if let Some(set) = given(permission, "set").and_then(Value::as_object) {
                named.retain(|column| !set.contains_key(column));
            }
            Some(named)
        }
        _ => None,
    };
    let columns_differ = match (writable(a), writable(b)) {
        (Some(a), Some(b)) => a != b,
        // "*" may come to the same columns as any list.
        _ => false,
    };
    let said = |permission: &Value, key: &str| permission.get(key).is_some_and(says_something);
    columns_differ
        || presets(a) != presets(b)
        || ["filter", "check"]
            .iter()
            .any(|key| given(a, key).map(normal) != given(b, key).map(normal))
        || said(a, "backend_only") != said(b, "backend_only")
        // Two parents sending a write to two different webhooks do not agree
        // on what may be written, and neither do one that asks and one that
        // does not.
        || given(a, "validate_input") != given(b, "validate_input")
}

/// A boolean expression with the ways of writing one thing made one: the
/// result is a list of what must hold, sorted, so that two equal ones admit
/// the same rows. An empty list admits every row.
///
/// Two that mean the same may still come out different.
fn normal(expression: &Value) -> Value {
    let Some(map) = expression.as_object() else {
        return json!({ "unreadable": expression });
    };
    let members = |value: &Value| value.as_array().map(|all| all.iter().map(normal).collect());
    let mut parts: Vec<Value> = Vec::new();
    for (key, value) in map {
        // `$or` is the older spelling of `_or`, and so on for the rest.
        let key = match key.strip_prefix('$') {
            Some(rest) => format!("_{rest}"),
            None => key.clone(),
        };
        match (key.as_str(), members(value)) {
            ("_and", Some(all)) => {
                let all: Vec<Value> = all;
                for one in all {
                    match one {
                        Value::Array(conditions) => parts.extend(conditions),
                        other => parts.push(other),
                    }
                }
            }
            ("_or", Some(any)) => {
                let any = sorted(any);
                match any.as_slice() {
                    [Value::Array(only)] => parts.extend(only.iter().cloned()),
                    _ => parts.push(json!(["_or", any])),
                }
            }
            ("_not", _) => parts.push(json!(["_not", normal(value)])),
            ("_exists", _) => parts.push(json!([
                "_exists",
                value.get("_table"),
                value.get("_where").map(normal)
            ])),
            ("_ne", _) => parts.push(json!(["_neq", operand(value)])),
            (operator, _) if operator.starts_with('_') => {
                parts.push(json!([operator, operand(value)]));
            }
            // A column or a relationship. A bare value is `_eq` left unsaid.
            (field, _) if value.is_object() => parts.push(json!([field, normal(value)])),
            (field, _) => parts.push(json!([field, normal(&json!({ "_eq": value }))])),
        }
    }
    Value::Array(sorted(parts))
}

fn sorted(mut values: Vec<Value>) -> Vec<Value> {
    values.sort_by_cached_key(Value::to_string);
    values.dedup();
    values
}

/// A value to compare with or to set. The names of session variables are the
/// same in either case.
fn operand(value: &Value) -> Value {
    match value {
        Value::String(text) if is_session_variable(text) => text.to_ascii_lowercase().into(),
        Value::Array(items) => items.iter().map(operand).collect(),
        Value::Object(map) => map
            .iter()
            .map(|(key, value)| (key.clone(), operand(value)))
            .collect(),
        other => other.clone(),
    }
}

fn is_session_variable(text: &str) -> bool {
    text.get(..9)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("x-hasura-"))
}

fn names_a_session_variable(value: &Value) -> bool {
    match value {
        Value::String(text) => is_session_variable(text),
        Value::Array(items) => items.iter().any(names_a_session_variable),
        Value::Object(map) => map.values().any(names_a_session_variable),
        _ => false,
    }
}

#[cfg(test)]
mod tests;
