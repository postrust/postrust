//! What each database role may do with each table, column by column.
//!
//! The rest of the cache is the union over every role the connection can
//! become: a column is there if *some* role may read it. That is enough where
//! PostgreSQL is asked and may refuse, and not enough where the answer has to
//! be known first -- which columns to write instead of `*`, whose expansion
//! needs SELECT on every column of the table, or which fields a schema built
//! for one role should have.
//!
//! What is kept is the ACLs as granted, plus which grantees each role holds
//! the privileges of, rather than a table of answers per role: a database with
//! a role per tenant has many roles and few distinct answers.

use crate::api_request::QualifiedIdentifier;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// The columns of one table a privilege covers.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ColumnGrant {
    /// The whole table, columns added later included.
    All,
    /// These columns and no others. Empty where the privilege is not held.
    Only(BTreeSet<String>),
}

impl Default for ColumnGrant {
    /// Nothing: a privilege nobody recorded is one nobody has.
    fn default() -> Self {
        Self::Only(BTreeSet::new())
    }
}

impl ColumnGrant {
    /// Whether the privilege covers `column`.
    pub fn allows(&self, column: &str) -> bool {
        match self {
            Self::All => true,
            Self::Only(columns) => columns.contains(column),
        }
    }

    /// Whether the privilege is held on nothing at all.
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Only(columns) if columns.is_empty())
    }

    /// Whether the privilege covers every column, which for SELECT is what a
    /// `*` or a reference to the whole row needs.
    pub fn is_all(&self) -> bool {
        matches!(self, Self::All)
    }

    fn add(&mut self, other: &Self) {
        match (&mut *self, other) {
            (Self::All, _) => {}
            (_, Self::All) => *self = Self::All,
            (Self::Only(mine), Self::Only(theirs)) => mine.extend(theirs.iter().cloned()),
        }
    }

    fn add_column(&mut self, column: &str) {
        if let Self::Only(columns) = self {
            columns.insert(column.to_string());
        }
    }
}

/// What may be done with one table: to one grantee as granted, or by one role
/// once everything it holds is put together.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TableGrant {
    /// The columns that may be read.
    #[serde(default)]
    pub select: ColumnGrant,
    /// The columns an INSERT may name.
    #[serde(default)]
    pub insert: ColumnGrant,
    /// The columns an UPDATE may set.
    #[serde(default)]
    pub update: ColumnGrant,
    /// Whether rows may be deleted. PostgreSQL has no column form of this.
    #[serde(default)]
    pub delete: bool,
}

impl TableGrant {
    /// Everything, on the whole table.
    pub fn all() -> Self {
        Self {
            select: ColumnGrant::All,
            insert: ColumnGrant::All,
            update: ColumnGrant::All,
            delete: true,
        }
    }

    /// Whether nothing at all may be done with the table.
    pub fn is_empty(&self) -> bool {
        self.select.is_empty() && self.insert.is_empty() && self.update.is_empty() && !self.delete
    }

    fn add(&mut self, other: &Self) {
        self.select.add(&other.select);
        self.insert.add(&other.insert);
        self.update.add(&other.update);
        self.delete |= other.delete;
    }
}

/// The ACLs of one table and its columns, by grantee.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct TableAcl {
    /// How many columns the table has, whoever may see them. A role granted
    /// each of them one at a time may read the whole row; counting the cached
    /// columns instead would miss one granted to nobody.
    column_count: usize,
    /// What `PUBLIC`, and so every role, was granted.
    #[serde(default)]
    public: TableGrant,
    /// What each named role was granted, the owner included.
    #[serde(default)]
    roles: BTreeMap<String, TableGrant>,
}

/// Whose privileges one role holds without switching to another.
///
/// Two roles with equal values may do the same things to every table, so this
/// is also what anything built per role can be shared by.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RolePrivileges {
    /// A superuser, whom no ACL stops.
    #[serde(default)]
    superuser: bool,
    /// Holds `pg_read_all_data`.
    #[serde(default)]
    reads_all: bool,
    /// Holds `pg_write_all_data`.
    #[serde(default)]
    writes_all: bool,
    /// The grantees, itself among them, whose grants are its own. Only those
    /// some table names.
    #[serde(default)]
    holds: BTreeSet<String>,
}

/// The privileges of every role the connection can become, on every exposed
/// table.
///
/// The default is a cache that knows nothing, and so grants nothing: that is
/// also what a snapshot serialized before this existed reads as, until it is
/// loaded again.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Privileges {
    #[serde(with = "super::pairs", default)]
    tables: HashMap<QualifiedIdentifier, TableAcl>,
    #[serde(default)]
    roles: BTreeMap<String, RolePrivileges>,
}

impl Privileges {
    /// Whether `role` was there when the cache was loaded.
    pub fn knows_role(&self, role: &str) -> bool {
        self.roles.contains_key(role)
    }

    /// The tables something is granted on.
    pub fn tables(&self) -> impl Iterator<Item = &QualifiedIdentifier> {
        self.tables.keys()
    }

    /// Whose privileges `role` holds.
    ///
    /// A role the cache does not know -- created since it was loaded, or one
    /// the connection cannot become -- holds only what `PUBLIC` does.
    pub fn of_role(&self, role: &str) -> RolePrivileges {
        self.roles.get(role).cloned().unwrap_or_default()
    }

    /// What every role holds between them, superusers and PostgreSQL's own
    /// `pg_` roles aside: what is not granted here is granted to nobody a
    /// request would ordinarily run as.
    pub fn of_anyone(&self) -> RolePrivileges {
        let mut anyone = RolePrivileges::default();
        for (role, held) in &self.roles {
            if held.superuser || role.starts_with("pg_") {
                continue;
            }
            anyone.reads_all |= held.reads_all;
            anyone.writes_all |= held.writes_all;
            anyone.holds.extend(held.holds.iter().cloned());
        }
        anyone
    }

    /// What a role holding `held` may do with `table`.
    pub fn on_table(&self, held: &RolePrivileges, table: &QualifiedIdentifier) -> TableGrant {
        if held.superuser {
            return TableGrant::all();
        }
        let mut grant = TableGrant::default();
        if let Some(acl) = self.tables.get(table) {
            grant.add(&acl.public);
            for grantee in &held.holds {
                if let Some(theirs) = acl.roles.get(grantee) {
                    grant.add(theirs);
                }
            }
            for columns in [&mut grant.select, &mut grant.insert, &mut grant.update] {
                if matches!(columns, ColumnGrant::Only(named)
                    if !named.is_empty() && named.len() >= acl.column_count)
                {
                    *columns = ColumnGrant::All;
                }
            }
        }
        if held.reads_all {
            grant.select = ColumnGrant::All;
        }
        if held.writes_all {
            grant.insert = ColumnGrant::All;
            grant.update = ColumnGrant::All;
            grant.delete = true;
        }
        grant
    }

    /// Record one row of an ACL: `privileges` on `table`, or on one `column`
    /// of it, given to `grantee` or, where that is `None`, to `PUBLIC`.
    pub(super) fn record(
        &mut self,
        table: QualifiedIdentifier,
        column_count: usize,
        grantee: Option<String>,
        column: Option<&str>,
        privileges: &[String],
    ) {
        let acl = self.tables.entry(table).or_default();
        acl.column_count = column_count;
        let grant = match grantee {
            Some(role) => acl.roles.entry(role).or_default(),
            None => &mut acl.public,
        };
        for privilege in privileges {
            let columns = match privilege.as_str() {
                "SELECT" => &mut grant.select,
                "INSERT" => &mut grant.insert,
                "UPDATE" => &mut grant.update,
                "DELETE" => {
                    grant.delete |= column.is_none();
                    continue;
                }
                _ => continue,
            };
            match column {
                Some(column) => columns.add_column(column),
                None => *columns = ColumnGrant::All,
            }
        }
    }

    /// Every named role some table grants something to.
    pub(super) fn grantees(&self) -> Vec<String> {
        self.tables
            .values()
            .flat_map(|acl| acl.roles.keys())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .cloned()
            .collect()
    }

    /// Record what one role holds.
    pub(super) fn record_role(
        &mut self,
        role: String,
        superuser: bool,
        reads_all: bool,
        writes_all: bool,
        holds: Vec<String>,
    ) {
        self.roles.insert(
            role,
            RolePrivileges {
                superuser,
                reads_all,
                writes_all,
                holds: holds.into_iter().collect(),
            },
        );
    }
}

/// `Arc<Privileges>`, written as what it points to. serde implements this
/// itself only behind its `rc` feature.
pub(super) mod shared {
    use super::Privileges;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::sync::Arc;

    pub fn serialize<S: Serializer>(value: &Arc<Privileges>, to: S) -> Result<S::Ok, S::Error> {
        value.as_ref().serialize(to)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Arc<Privileges>, D::Error> {
        Privileges::deserialize(from).map(Arc::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notes() -> QualifiedIdentifier {
        QualifiedIdentifier::new("public", "notes")
    }

    fn only(columns: &[&str]) -> ColumnGrant {
        ColumnGrant::Only(columns.iter().map(|c| c.to_string()).collect())
    }

    /// `notes(id, title, secret)`, granted by column to three grantees.
    fn privileges() -> Privileges {
        let mut p = Privileges::default();
        let mut grant = |grantee: Option<&str>, column: Option<&str>, what: &[&str]| {
            let what: Vec<String> = what.iter().map(|w| w.to_string()).collect();
            p.record(notes(), 3, grantee.map(str::to_string), column, &what);
        };
        grant(None, Some("id"), &["SELECT"]);
        grant(Some("reader"), Some("title"), &["SELECT", "INSERT"]);
        grant(Some("keeper"), Some("secret"), &["SELECT"]);
        grant(
            Some("owner"),
            None,
            &["SELECT", "INSERT", "UPDATE", "DELETE"],
        );
        for (role, holds) in [
            ("reader", &["reader"][..]),
            ("both", &["reader", "keeper"][..]),
            ("owner", &["owner"][..]),
            ("nobody", &[][..]),
        ] {
            let holds = holds.iter().map(|h| h.to_string()).collect();
            p.record_role(role.into(), false, false, false, holds);
        }
        p.record_role("root".into(), true, false, false, Vec::new());
        p.record_role("dump".into(), false, true, false, Vec::new());
        p.record_role("load".into(), false, false, true, Vec::new());
        p
    }

    fn grant(role: &str) -> TableGrant {
        let p = privileges();
        p.on_table(&p.of_role(role), &notes())
    }

    #[test]
    fn a_role_has_its_own_grants_those_it_inherits_and_publics() {
        let reader = grant("reader");
        assert_eq!(reader.select, only(&["id", "title"]));
        assert_eq!(reader.insert, only(&["title"]));
        assert!(reader.update.is_empty() && !reader.delete);
        assert_eq!(grant("nobody").select, only(&["id"]));
        assert_eq!(grant("owner"), TableGrant::all());
    }

    #[test]
    fn every_column_granted_one_at_a_time_is_the_whole_row() {
        assert!(grant("both").select.is_all());
        assert_eq!(grant("both").insert, only(&["title"]));
    }

    #[test]
    fn a_superuser_and_the_predefined_roles_are_in_no_acl() {
        assert_eq!(grant("root"), TableGrant::all());
        let dump = grant("dump");
        assert!(dump.select.is_all() && dump.insert.is_empty() && !dump.delete);
        let load = grant("load");
        assert!(load.insert.is_all() && load.update.is_all() && load.delete);
        assert_eq!(load.select, only(&["id"]));
    }

    #[test]
    fn what_anyone_holds_leaves_out_superusers() {
        let mut p = privileges();
        p.record_role("pg_write_all_data".into(), false, false, true, Vec::new());
        p.roles.remove("owner");
        p.roles.remove("dump");
        p.roles.remove("load");
        p.roles.remove("both");
        let anyone = p.on_table(&p.of_anyone(), &notes());
        assert_eq!(anyone.select, only(&["id", "title"]));
        assert!(!anyone.delete);
    }

    #[test]
    fn an_unknown_role_has_only_what_public_has() {
        assert_eq!(grant("stranger").select, only(&["id"]));
        assert!(grant("stranger").insert.is_empty());
    }

    #[test]
    fn an_unknown_table_or_an_empty_cache_grants_nothing() {
        let p = privileges();
        let other = QualifiedIdentifier::new("public", "other");
        assert!(p.on_table(&p.of_role("owner"), &other).is_empty());
        let none = Privileges::default();
        assert!(none.on_table(&none.of_role("owner"), &notes()).is_empty());
    }

    #[test]
    fn a_column_acl_never_grants_delete() {
        let mut p = Privileges::default();
        p.record(notes(), 1, None, Some("id"), &["DELETE".to_string()]);
        assert!(p.on_table(&p.of_role("x"), &notes()).is_empty());
    }

    #[test]
    fn it_survives_serialization() {
        let p = privileges();
        let json = serde_json::to_string(&p).unwrap();
        assert_eq!(serde_json::from_str::<Privileges>(&json).unwrap(), p);
        assert_eq!(
            serde_json::from_str::<Privileges>("{}").unwrap(),
            Privileges::default()
        );
    }
}
