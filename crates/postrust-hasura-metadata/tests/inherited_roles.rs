//! Inherited roles, against Hasura's own test cases and in each source.
//!
//! The script this crate agrees with elsewhere does not convert these, so
//! there is nothing here to compare with it. `fixtures/inherited/corpus/` is
//! the metadata Hasura's tests set up, and each test says which cases the
//! expectation comes from. Those cases run queries, so what is checked here is
//! the permission that answers them, or that what is missing is reported.

use postrust_graphql::names::NameOverrides;
use postrust_hasura_metadata::{convert, load, source, Converted, Source};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn fixture(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/inherited")
        .join(path)
}

fn corpus(name: &str) -> Converted {
    let path = fixture(&format!("corpus/{name}.yaml"));
    let reading = source::from_commands(&[path], "public").unwrap();
    assert_eq!(reading.warnings, []);
    let converted = convert(&reading.metadata, "public").unwrap();
    NameOverrides::parse(&converted.document.to_string()).unwrap();
    converted
}

/// What a role may do with a table, `null` for nothing.
fn may(converted: &Converted, table: &str, role: &str) -> Value {
    let document = &converted.document;
    let tables = document.get("tables").unwrap_or(document);
    tables[format!("public.{table}")]["permissions"]
        .get(role)
        .cloned()
        .unwrap_or_default()
}

fn places(converted: &Converted) -> Vec<&str> {
    converted.warnings.iter().map(|w| w.at.as_str()).collect()
}

/// `graphql_query/permissions/inherited_roles`.
#[test]
fn select_permissions_are_combined() {
    let converted = corpus("select");

    // basic_inherited_roles.yaml: two rows counted though only `manager` may
    // aggregate, and `id`, `salary`, `team_id`, `manager_remarks` and
    // `yearly_salary` null in some of them.
    assert_eq!(
        may(&converted, "employee", "manager_employee"),
        json!({"select": {
            "columns": ["name", "title"],
            "allow_aggregations": true,
            "filter": {"_or": [
                {"manager_id": {"_eq": "X-Hasura-Manager-Id"}},
                {"id": {"_eq": "X-Hasura-User-Id"}}
            ]}
        }})
    );
    // basic_inherited_roles.yaml: limits of 2 and 4, and four rows returned.
    // override_inherited_permission.yaml: `authors` by its own permission.
    assert_eq!(
        may(&converted, "articles", "non_paying_user"),
        json!({"select": {
            "columns": ["content", "title"],
            "filter": {"is_published": {"_eq": true}},
            "limit": 4
        }})
    );
    assert_eq!(
        may(&converted, "authors", "non_paying_user"),
        json!({"select": {"columns": ["name", "followers"], "filter": {}}})
    );
    // inherited_role_parent_is_another_inherited_role.yaml: `author_id`, which
    // only `guest` grants, is null in no row, the parents' rows being the same.
    assert_eq!(
        may(&converted, "articles", "non_paying_user_and_guest"),
        json!({"select": {
            "columns": ["author_id", "content", "title"],
            "filter": {"is_published": {"_eq": true}},
            "limit": 4,
            "allow_aggregations": true
        }})
    );
    // inherited_role_with_some_roles_having_no_permissions.yaml: `guest` has
    // nothing on `authors`, and does not count.
    assert_eq!(
        may(&converted, "authors", "author_editor_guest_inherited_role"),
        json!({"select": {
            "columns": ["followers", "name"],
            "allow_aggregations": true,
            "filter": {"_or": [{"_not": {"_or": []}}, {"id": "X-Hasura-Author-Id"}]}
        }})
    );
    assert_eq!(
        places(&converted),
        [
            "public.employee select_permissions[manager_employee]",
            "public.manager select_permissions[manager_employee]",
            "public.authors select_permissions[author_editor_guest_inherited_role]",
        ]
    );
    let message = &converted.warnings[0].message;
    for missing in ["id, manager_remarks, salary, team_id", "yearly_salary"] {
        assert!(message.contains(missing), "{message}");
    }
}

/// `graphql_query/permissions/roles_inheritance`: both roles read `id` and
/// `name` of every row, and `restricted_field` is null in two of the three.
#[test]
fn a_column_null_in_some_rows_stays_withheld_when_inherited_again() {
    let converted = corpus("nested");
    let expected = json!({"select": {
        "columns": ["id", "name"],
        "filter": {"_or": [{"_not": {"_or": []}}, {"id": "X-Hasura-User-Id"}]}
    }});
    assert_eq!(may(&converted, "users", "base_role"), expected);
    assert_eq!(may(&converted, "users", "nested_role"), expected);
    assert_eq!(
        places(&converted),
        [
            "public.users select_permissions[base_role]",
            "public.users select_permissions[nested_role]",
        ]
    );
}

/// `graphql_mutation/roles_inheritance`.
#[test]
fn a_write_is_inherited_unless_parents_differ() {
    let converted = corpus("writes");
    let author = may(&converted, "authors", "author");

    let inherited = may(&converted, "authors", "author_editor");
    // inheritance_from_single_parent.yaml
    assert_eq!(inherited["insert"], author["insert"]);
    // resolve_inconsistent_permission.yaml
    assert_eq!(inherited.get("update"), None);

    // inherited_mutation_permission_for_nested_roles.yaml
    let nested = may(&converted, "articles", "author_editor_publisher");
    assert_eq!(
        nested["delete"],
        json!({"filter": {"is_published": {"_eq": true}}})
    );
    // override_inherited_permission.yaml overrides this one.
    assert_eq!(
        nested["update"],
        may(&converted, "articles", "editor")["update"]
    );
    assert_eq!(converted.warnings, []);
}

/// `graphql_mutation/insert/permissions/inherited_roles`. The case beside it,
/// `mutation_not_exposed_to_inherited_roles.yaml`, expects the opposite and is
/// from before writes were inherited: no test in Hasura runs it.
#[test]
fn an_insert_two_parents_have_alike_is_inherited() {
    let converted = corpus("same_insert");
    assert_eq!(
        may(&converted, "authors", "inherited_user"),
        may(&converted, "authors", "user")
    );
    assert_eq!(converted.warnings, []);
}

/// `graphql_mutation/functions/permissions/roles_inheritance`, both cases.
#[test]
fn a_function_is_inherited_from_any_parent() {
    let converted = corpus("functions");
    assert_eq!(
        converted.document["functions"]["public.add_to_score"]["roles"],
        json!(["role1", "role2", "inherited_role1"])
    );
}

#[test]
fn a_metadata_directory_has_them_in_a_file() {
    let source = Source::from_path(fixture("directory"));
    let converted = load(&source, "public").unwrap();
    assert_eq!(converted.warnings, []);
    assert_eq!(
        may(&converted, "article", "manager"),
        json!({"select": {
            "columns": ["id", "title"],
            "filter": {"_or": [
                {"editor_id": {"_eq": "X-Hasura-User-Id"}},
                {"author_id": {"_eq": "X-Hasura-User-Id"}}
            ]}
        }})
    );
}
