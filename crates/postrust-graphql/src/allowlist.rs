//! The allowlist: the only operations a role other than an administrator may
//! run, when the server is told to enforce one. Hasura's
//! `HASURA_GRAPHQL_ENABLE_ALLOWLIST`.
//!
//! An operation is allowed when the document it arrives in is one of the
//! listed documents. Two documents are the same when they differ only in
//! what a client's tooling changes without changing what is asked: spacing,
//! commas and comments, the order of definitions, and `__typename`, which
//! clients add to every selection. Everything else is compared -- names of
//! operations and variables, aliases, argument literals, directives -- so a
//! listed query cannot be widened by a caller. Variables' values are not part
//! of a document, and are the caller's to choose.

use async_graphql::parser::types::{
    Directive, DocumentOperations, ExecutableDocument, OperationDefinition, Selection, SelectionSet,
};
use async_graphql::Positioned;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

/// One document the list allows, as the metadata writes it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct AllowedQuery {
    /// What the entry is called, for whoever reads the list. Not compared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The document.
    pub query: String,
    /// The roles it is allowed to. Absent, every role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roles: Option<Vec<String>>,
}

/// The documents a list allows, ready to be asked about.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Allowlist {
    /// By canonical text. `None` is every role.
    allowed: HashMap<String, Option<HashSet<String>>>,
}

impl Allowlist {
    /// Read a list. An entry that is not a GraphQL document is an error
    /// rather than an entry nothing matches: it is a query somebody meant to
    /// allow.
    pub fn new(queries: &[AllowedQuery]) -> Result<Self, String> {
        let mut allowed: HashMap<String, Option<HashSet<String>>> = HashMap::new();
        for (at, entry) in queries.iter().enumerate() {
            let label = entry.name.clone().unwrap_or_else(|| format!("#{at}"));
            let text = canonical(&entry.query)
                .map_err(|e| format!("allowlist entry \"{label}\" is not a query: {e}"))?;
            let roles = entry
                .roles
                .as_ref()
                .map(|roles| roles.iter().cloned().collect::<HashSet<_>>());
            match (allowed.get_mut(&text), roles) {
                // Listed twice: allowed to whoever either entry allows.
                (Some(Some(known)), Some(more)) => known.extend(more),
                (Some(known), None) => *known = None,
                (Some(None), Some(_)) => {}
                (None, roles) => {
                    allowed.insert(text, roles);
                }
            }
        }
        Ok(Self { allowed })
    }

    /// Whether `role` may send `query`. A document that cannot be parsed is
    /// not on any list.
    pub fn allows(&self, role: Option<&str>, query: &str) -> bool {
        let Ok(text) = canonical(query) else {
            return false;
        };
        match self.allowed.get(&text) {
            Some(None) => true,
            Some(Some(roles)) => role.is_some_and(|role| roles.contains(role)),
            None => false,
        }
    }

    /// How many distinct documents are listed.
    pub fn len(&self) -> usize {
        self.allowed.len()
    }

    /// Whether nothing is listed.
    pub fn is_empty(&self) -> bool {
        self.allowed.is_empty()
    }
}

/// A document written one way, whatever way it was written.
pub fn canonical(query: &str) -> Result<String, String> {
    let document: ExecutableDocument =
        async_graphql::parser::parse_query(query).map_err(|e| e.to_string())?;
    let mut out = String::new();

    // Both are maps, and a map has no order to keep.
    let mut operations: Vec<(Option<&str>, &OperationDefinition)> = match &document.operations {
        DocumentOperations::Single(operation) => vec![(None, &operation.node)],
        DocumentOperations::Multiple(operations) => operations
            .iter()
            .map(|(name, operation)| (Some(name.as_str()), &operation.node))
            .collect(),
    };
    operations.sort_by_key(|(name, _)| *name);
    for (name, operation) in operations {
        let _ = write!(out, "{}", operation.ty);
        if let Some(name) = name {
            let _ = write!(out, " {name}");
        }
        if !operation.variable_definitions.is_empty() {
            out.push('(');
            for definition in &operation.variable_definitions {
                let definition = &definition.node;
                let _ = write!(
                    out,
                    "${}:{}",
                    definition.name.node, definition.var_type.node
                );
                if let Some(default) = &definition.default_value {
                    let _ = write!(out, "={}", default.node);
                }
                directives(&mut out, &definition.directives);
                out.push(',');
            }
            out.push(')');
        }
        directives(&mut out, &operation.directives);
        selection_set(&mut out, &operation.selection_set.node);
        out.push('\n');
    }

    let mut fragments: Vec<_> = document.fragments.iter().collect();
    fragments.sort_by_key(|(name, _)| name.as_str());
    for (name, fragment) in fragments {
        let fragment = &fragment.node;
        let _ = write!(
            out,
            "fragment {name} on {}",
            fragment.type_condition.node.on.node
        );
        directives(&mut out, &fragment.directives);
        selection_set(&mut out, &fragment.selection_set.node);
        out.push('\n');
    }
    Ok(out)
}

fn directives(out: &mut String, all: &[Positioned<Directive>]) {
    for directive in all {
        let directive = &directive.node;
        let _ = write!(out, "@{}", directive.name.node);
        arguments(out, &directive.arguments);
    }
}

fn arguments<N: std::fmt::Display, V: std::fmt::Display>(
    out: &mut String,
    all: &[(Positioned<N>, Positioned<V>)],
) {
    if all.is_empty() {
        return;
    }
    out.push('(');
    for (name, value) in all {
        let _ = write!(out, "{}:{},", name.node, value.node);
    }
    out.push(')');
}

fn selection_set(out: &mut String, set: &SelectionSet) {
    if set.items.is_empty() {
        return;
    }
    out.push('{');
    for item in &set.items {
        match &item.node {
            Selection::Field(field) => {
                let field = &field.node;
                // What a client adds to every selection, and what a list
                // written by hand leaves out. It reads nothing a role could
                // not already see in the shape of its own query.
                if field.name.node == "__typename" && field.arguments.is_empty() {
                    continue;
                }
                if let Some(alias) = &field.alias {
                    let _ = write!(out, "{}:", alias.node);
                }
                let _ = write!(out, "{}", field.name.node);
                arguments(out, &field.arguments);
                directives(out, &field.directives);
                selection_set(out, &field.selection_set.node);
            }
            Selection::FragmentSpread(spread) => {
                let _ = write!(out, "...{}", spread.node.fragment_name.node);
                directives(out, &spread.node.directives);
            }
            Selection::InlineFragment(inline) => {
                let inline = &inline.node;
                out.push_str("...");
                if let Some(condition) = &inline.type_condition {
                    let _ = write!(out, " on {}", condition.node.on.node);
                }
                directives(out, &inline.directives);
                selection_set(out, &inline.selection_set.node);
            }
        }
        out.push(',');
    }
    out.push('}');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(query: &str, roles: Option<&[&str]>) -> AllowedQuery {
        AllowedQuery {
            name: None,
            query: query.to_string(),
            roles: roles.map(|roles| roles.iter().map(|role| role.to_string()).collect()),
        }
    }

    #[test]
    fn what_tooling_changes_does_not_change_the_document() {
        let listed = "query Posts($n: Int = 5) { posts(limit: $n, where: {id: {_gt: 1}}) \
                      { id title } }";
        let list = Allowlist::new(&[entry(listed, None)]).unwrap();
        for same in [
            listed,
            "query Posts($n:Int=5){posts(limit:$n,where:{id:{_gt:1}}){id,title}}",
            "# sent by a client\nquery Posts ( $n : Int = 5 ) {\n posts ( limit : $n , \
             where : { id : { _gt : 1 } } ) {\n id\n title\n __typename\n }\n __typename }",
        ] {
            assert!(list.allows(Some("user"), same), "{same}");
            assert!(list.allows(None, same), "{same}");
        }
    }

    #[test]
    fn what_changes_the_question_changes_the_document() {
        let listed = "query Posts($n: Int = 5) { posts(limit: $n, where: {id: {_gt: 1}}) \
                      { id title } }";
        let list = Allowlist::new(&[entry(listed, None)]).unwrap();
        for other in [
            "query Posts($n: Int = 5) { posts(limit: $n, where: {id: {_gt: 0}}) { id title } }",
            "query Posts($n: Int = 5) { posts(limit: $n) { id title } }",
            "query Posts($n: Int = 50) { posts(limit: $n, where: {id: {_gt: 1}}) { id title } }",
            "query Posts($n: Int = 5) { posts(limit: $n, where: {id: {_gt: 1}}) \
             { id title body } }",
            "query Posts($n: Int = 5) { posts(limit: $n, where: {id: {_gt: 1}}) \
             { id title } users { id } }",
            "query Other($n: Int = 5) { posts(limit: $n, where: {id: {_gt: 1}}) { id title } }",
            "query Posts($n: Int = 5) { posts(limit: $n, where: {id: {_gt: 1}}) \
             { id title } } query More { users { id } }",
            "query Posts($n: Int = 5) { posts(limit: $n, where: {id: {_gt: 1}}) \
             { id title @skip(if: false) } }",
            "query Posts($n: Int = 5) { posts(limit: $n, where: {id: {_gt: 1}}) \
             { id title: body } }",
            "mutation Posts { delete_posts(where: {}) { affected_rows } }",
            "query Posts($n: Int = 5) { posts(limit: $n, where: {id: {_gt: 1}}) { id title }",
            "",
        ] {
            assert!(!list.allows(Some("user"), other), "{other}");
        }
    }

    #[test]
    fn fragments_are_part_of_the_document_in_any_order() {
        let listed = "query { posts { ...a ...b } } fragment a on posts { id } \
                      fragment b on posts { title }";
        let list = Allowlist::new(&[entry(listed, None)]).unwrap();
        assert!(list.allows(
            None,
            "fragment b on posts { title } fragment a on posts { id } \
             query { posts { ...a ...b } }"
        ));
        assert!(!list.allows(
            None,
            "query { posts { ...a ...b } } fragment a on posts { id body } \
             fragment b on posts { title }"
        ));
        assert!(!list.allows(
            None,
            "query { posts { ...b ...a } } fragment a on posts { id } \
             fragment b on posts { title }"
        ));
    }

    #[test]
    fn an_entry_is_for_the_roles_it_names() {
        let list = Allowlist::new(&[
            entry("{ a }", Some(&["user"])),
            entry("{ a }", Some(&["editor"])),
            entry("{ b }", Some(&["user"])),
            entry("{ b }", None),
            entry("{ c }", Some(&[])),
        ])
        .unwrap();
        assert_eq!(list.len(), 3);
        assert!(list.allows(Some("user"), "{ a }"));
        assert!(list.allows(Some("editor"), "{ a }"));
        assert!(!list.allows(Some("guest"), "{ a }"));
        assert!(!list.allows(None, "{ a }"));
        assert!(list.allows(Some("guest"), "{ b }"));
        assert!(!list.allows(Some("user"), "{ c }"));
    }

    #[test]
    fn an_entry_that_is_not_a_query_is_refused() {
        let refused = Allowlist::new(&[AllowedQuery {
            name: Some("broken".to_string()),
            query: "{ a".to_string(),
            roles: None,
        }])
        .unwrap_err();
        assert!(refused.contains("broken"), "{refused}");
    }
}
