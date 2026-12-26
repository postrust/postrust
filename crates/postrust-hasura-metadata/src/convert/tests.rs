use super::*;
use pretty_assertions::assert_eq;

/// Convert one table, given everything about it but its name.
fn table(rest: Value) -> (Value, Vec<Warning>) {
    let mut entry = json!({"table": "article"});
    entry
        .as_object_mut()
        .unwrap()
        .extend(rest.as_object().unwrap().clone());
    let converted = tables(json!([entry]));
    (
        converted.document["public.article"].clone(),
        converted.warnings,
    )
}

fn tables(tables: Value) -> Converted {
    convert(
        &json!({"version": 3, "sources": [{"name": "default", "tables": tables}]}),
        "public",
    )
    .unwrap()
}

fn functions(functions: Value) -> Converted {
    convert(
        &json!({"version": 3, "sources": [{"name": "default", "functions": functions}]}),
        "public",
    )
    .unwrap()
}

fn warned(warnings: &[Warning], at: &str, message: &str) {
    assert!(
        warnings
            .iter()
            .any(|w| w.at == at && w.message.contains(message)),
        "no warning at {at:?} saying {message:?} in {warnings:#?}"
    );
}

#[test]
fn a_table_with_nothing_said_has_no_relationships_and_no_permissions() {
    let (given, warnings) = table(json!({}));
    assert_eq!(
        given,
        json!({"declared_relationships": [], "permissions": {}})
    );
    warned(&warnings, "tables", "only an administrator");
}

#[test]
fn a_table_without_a_schema_is_in_the_default_one() {
    let metadata = json!({"sources": [{"tables": [{"table": "a"}, {"table": {"name": "b"}}]}]});
    let converted = convert(&metadata, "app").unwrap();
    let keys: Vec<_> = converted.document.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["app.a", "app.b"]);
}

#[test]
fn only_a_name_that_differs_is_written() {
    let (given, _) = table(json!({"configuration": {"custom_name": "article"}}));
    assert_eq!(given.get("name"), None);
    let (given, _) = table(json!({"configuration": {"custom_name": "Posts"}}));
    assert_eq!(given["name"], "Posts");
}

#[test]
fn only_roots_the_base_name_does_not_give_are_written() {
    let (given, warnings) = table(json!({"configuration": {
        "custom_name": "Posts",
        "custom_root_fields": {
            "select": "Posts",
            "select_by_pk": {"name": "Post"},
            "insert_one": "insert_Posts_one",
            "delete": {"name": null},
            "select_stream": "Stream"
        }
    }}));
    assert_eq!(given["roots"], json!({"select_by_pk": "Post"}));
    warned(
        &warnings,
        "public.article custom_root_fields.select_stream",
        "Stream",
    );
}

#[test]
fn column_config_wins_over_custom_column_names() {
    let (given, _) = table(json!({"configuration": {
        "custom_column_names": {"id": "old", "title": "title", "body": "text"},
        "column_config": {"id": {"custom_name": "new"}, "body": {"custom_name": ""}}
    }}));
    assert_eq!(given["columns"], json!({"id": "new"}));
}

#[test]
fn an_empty_comment_is_kept() {
    let (given, _) = table(json!({
        "configuration": {
            "comment": "",
            "column_config": {"id": {"comment": ""}, "title": {"comment": null}},
            "custom_root_fields": {"select": {"comment": "All"}, "select_stream": {"comment": "x"}}
        },
        "computed_fields": [{"name": "f", "definition": {"function": "f"}, "comment": "F"}]
    }));
    assert_eq!(
        given["comments"],
        json!({
            "table": "",
            "columns": {"id": ""},
            "roots": {"select": "All"},
            "computed_fields": {"f": "F"}
        })
    );
    // Its name is the function's, so there is nothing to say about that.
    assert_eq!(given.get("computed_fields"), None);
}

#[test]
fn a_relationship_is_keyed_by_the_column_that_carries_it() {
    let (given, _) = table(json!({
        "object_relationships": [
            {"name": "a", "using": {"foreign_key_constraint_on": "a_id"}},
            {"name": "b", "using": {"foreign_key_constraint_on": ["y", "x"]}}
        ],
        "array_relationships": [
            {"name": "c", "using": {"foreign_key_constraint_on": {
                "table": {"schema": "app", "name": "c"}, "column": "article_id"}}},
            {"name": "d", "using": {"foreign_key_constraint_on": {
                "table": "d", "columns": ["y", "x"]}}}
        ]
    }));
    assert_eq!(
        given["declared_relationships"],
        json!([
            {"name": "a", "using": "a_id", "to_one": true},
            {"name": "b", "using": "x,y", "to_one": true},
            {"name": "c", "using": "c.article_id", "to_one": false},
            {"name": "d", "using": "d.x,y", "to_one": false}
        ])
    );
}

#[test]
fn a_mapped_relationship_carries_its_columns() {
    let (given, _) = table(json!({"object_relationships": [{"name": "a", "using": {
        "manual_configuration": {"remote_table": "a", "column_mapping": {"a_id": "id"}}
    }}]}));
    assert_eq!(
        given["declared_relationships"],
        json!([{
            "name": "a", "table": "public.a", "columns": {"a_id": "id"},
            "to_one": true, "after_parent": false
        }])
    );
}

#[test]
fn a_write_permission_without_columns_covers_them_all() {
    let (given, _) = table(json!({
        "insert_permissions": [{"role": "user", "permission": {"check": {}}}],
        "delete_permissions": [{"role": "user", "permission": {"filter": {}}}]
    }));
    assert_eq!(
        given["permissions"],
        json!({"user": {"insert": {"check": {}, "columns": "*"}, "delete": {"filter": {}}}})
    );
}

#[test]
fn a_permission_key_the_server_does_not_read_is_reported() {
    let (given, warnings) = table(
        json!({"insert_permissions": [{"role": "user", "permission": {
            "columns": [], "check": {}, "a_key_from_a_later_hasura": true, "allow_upsert": false
        }}]}),
    );
    assert_eq!(
        given["permissions"]["user"]["insert"],
        json!({"columns": [], "check": {}})
    );
    warned(
        &warnings,
        "public.article insert_permissions[user]",
        "says a_key_from_a_later_hasura, which",
    );
}

#[test]
fn the_root_fields_a_role_is_left_with_are_carried() {
    let permission = json!({
        "columns": [], "filter": {},
        "query_root_fields": [], "subscription_root_fields": ["select_by_pk", "select_stream"]
    });
    let (given, warnings) =
        table(json!({"select_permissions": [{"role": "user", "permission": permission}]}));
    assert_eq!(given["permissions"]["user"]["select"], permission);
    assert_eq!(warnings, []);
}

/// Hasura discards it, so there is nothing a caller is to be warned about.
#[test]
fn allow_upsert_is_left_out_without_a_warning() {
    let (given, warnings) = table(
        json!({"insert_permissions": [{"role": "user", "permission": {
            "check": {}, "columns": "*", "allow_upsert": false
        }}]}),
    );
    assert_eq!(
        given["permissions"]["user"]["insert"],
        json!({"check": {}, "columns": "*"})
    );
    assert_eq!(warnings, []);
}

#[test]
fn a_permission_that_cannot_be_read_is_reported() {
    let (given, warnings) = table(json!({"select_permissions": [
        {"permission": {"columns": "*", "filter": {}}},
        {"role": "user"}
    ]}));
    assert_eq!(given["permissions"], json!({}));
    warned(
        &warnings,
        "public.article select_permissions",
        "names no role",
    );
    warned(
        &warnings,
        "public.article select_permissions[user]",
        "left out",
    );
}

#[test]
fn the_same_table_in_two_sources_is_reported() {
    let metadata = json!({"sources": [
        {"tables": [{"table": "a", "is_enum": true}]},
        {"tables": [{"table": "a"}]}
    ]});
    let converted = convert(&metadata, "public").unwrap();
    assert_eq!(converted.document["public.a"].get("enum"), None);
    warned(&converted.warnings, "public.a", "only the last is kept");
}

#[test]
fn a_function_is_placed_and_granted() {
    let converted = functions(json!([
        {"function": "q", "configuration": {"exposed_as": "query"}},
        {"function": "m", "permissions": [{"role": "a"}, {"role": "b"}, {"role": "a"}]},
        {"function": "revoked", "permissions": []},
        {"function": "plain", "configuration": {}}
    ]));
    assert_eq!(
        converted.document,
        json!({"tables": {}, "functions": {
            "public.q": {"exposed_as": "query"},
            "public.m": {"roles": ["a", "b"]},
            "public.revoked": {"roles": []},
            "public.plain": {}
        }})
    );
}

#[test]
fn a_function_option_that_is_not_read_is_reported() {
    let converted = functions(json!([
        {"function": "f", "configuration": {"custom_name": "g", "exposed_as": null}}
    ]));
    let about_f: Vec<_> = converted
        .warnings
        .iter()
        .filter(|w| w.at.starts_with("public.f"))
        .map(|w| w.at.as_str())
        .collect();
    assert_eq!(about_f, ["public.f configuration.custom_name"]);
}

/// A computed field on `public.t` whose function is `function`, beside these
/// tracked functions.
fn with_computed_field(definition: Value, functions: Value) -> Converted {
    convert(
        &json!({
            "version": 3,
            "sources": [{
                "tables": [{
                    "table": "t",
                    "computed_fields": [{"name": "c", "definition": definition}],
                    "select_permissions": [
                        {"role": "u", "permission": {"columns": "*", "filter": {}}}
                    ],
                }],
                "functions": functions,
            }]
        }),
        "public",
    )
    .unwrap()
}

/// One the document did not name would be asked of the client, which is
/// letting a client say who it is.
#[test]
fn a_session_argument_is_named_unless_the_server_knows_it() {
    let named = |argument: &str| {
        let converted = with_computed_field(
            json!({
                "function": {"schema": "app", "name": "c"}, "session_argument": argument
            }),
            json!([{"function": "f", "configuration": {"session_argument": argument}}]),
        );
        assert_eq!(converted.warnings, []);
        converted.document["functions"].clone()
    };
    assert_eq!(named("hasura_session"), json!({"public.f": {}}));
    // Nothing but the argument is said of the computed field's.
    assert_eq!(
        named("claims"),
        json!({
            "public.f": {"session_argument": "claims"},
            "app.c": {"session_argument": "claims"}
        })
    );
}

#[test]
fn a_computed_fields_session_argument_joins_what_is_said_of_its_function() {
    let definition = json!({"function": "f", "session_argument": "claims"});
    let converted = with_computed_field(
        definition.clone(),
        json!([{"function": "f", "permissions": [{"role": "u"}],
            "configuration": {"exposed_as": "query", "session_argument": "hasura_session"}}]),
    );
    assert_eq!(converted.warnings, []);
    assert_eq!(
        converted.document["functions"],
        json!({"public.f": {
            "exposed_as": "query", "roles": ["u"], "session_argument": "claims"
        }})
    );

    let converted = with_computed_field(
        definition,
        json!([{"function": "f", "configuration": {"session_argument": "caller"}}]),
    );
    assert_eq!(
        converted.document["functions"],
        json!({"public.f": {"session_argument": "caller"}})
    );
    assert_eq!(converted.warnings.len(), 1);
    warned(
        &converted.warnings,
        "public.t computed_fields[c]",
        "\"caller\" is kept, and \"claims\" is asked of the client",
    );
}

#[test]
fn backend_only_is_carried_on_every_write() {
    let (given, warnings) = table(json!({
        "insert_permissions": [{"role": "a", "permission": {
            "check": {}, "columns": "*", "backend_only": true}}],
        "update_permissions": [{"role": "a", "permission": {
            "filter": {}, "columns": "*", "backend_only": true}}],
        "delete_permissions": [{"role": "a", "permission": {
            "filter": {}, "backend_only": true}}],
    }));
    assert_eq!(warnings, []);
    for verb in ["insert", "update", "delete"] {
        assert_eq!(given["permissions"]["a"][verb]["backend_only"], true);
    }
}

#[test]
fn introspection_options_are_sorted_and_said_once() {
    let converted = convert(
        &json!({
            "version": 3,
            "sources": [],
            "graphql_schema_introspection": {"disabled_for_roles": ["b", "a", "b"]}
        }),
        "public",
    )
    .unwrap();
    assert_eq!(
        converted.document,
        json!({"tables": {}, "introspection_disabled_for": ["a", "b"]})
    );
}

#[test]
fn what_the_document_has_no_place_for_is_reported() {
    let metadata = json!({
        "version": 3,
        "sources": [{
            "name": "main",
            "customization": {"naming_convention": "graphql-default"},
            "tables": [{
                "table": "a",
                "event_triggers": [{"name": "t"}],
                "remote_relationships": [{"name": "r"}]
            }]
        }],
        "actions": [{"name": "login"}],
        "remote_schemas": [],
    });
    let warnings = convert(&metadata, "public").unwrap().warnings;
    let at: Vec<_> = warnings.iter().map(|w| w.at.as_str()).collect();
    assert_eq!(
        at,
        [
            "actions",
            "sources[main]",
            "public.a event_triggers",
            "public.a remote_relationships",
            "tables",
        ]
    );
}

#[test]
fn metadata_tracking_nothing_is_an_empty_document_and_says_so() {
    let converted = convert(&json!({"version": 3, "sources": []}), "public").unwrap();
    assert_eq!(converted.document, json!({}));
    warned(&converted.warnings, "tables", "no table is tracked");
}

#[test]
fn what_is_not_metadata_is_refused() {
    for document in [
        json!(null),
        json!([]),
        json!({"metadata": null}),
        json!({"error": "invalid x-hasura-admin-secret", "code": "access-denied"}),
        json!({"version": 4, "sources": []}),
        json!({"version": 3, "sources": {}}),
        json!({"version": 3, "sources": [{"tables": ["article"]}]}),
        json!({"version": 2, "tables": [{"table": "a", "select_permissions": {"role": "user"}}]}),
    ] {
        assert!(
            matches!(convert(&document, "public"), Err(Error::Shape(_))),
            "{document} was read"
        );
    }
}

#[test]
fn the_allowlist_is_the_queries_of_the_collections_it_names() {
    let converted = convert(
        &json!({"version": 3, "sources": [{"name": "default", "tables": [{"table": "article"}]}],
            "query_collections": [
                {"name": "app", "definition": {"queries": [
                    {"name": "articles", "query": "{ article { id } }"},
                    {"name": "titles", "query": "{ article { title } }"}]}},
                {"name": "staff", "definition": {"queries": [
                    {"name": "all", "query": "{ article { id title } }"}]}},
                {"name": "unlisted", "definition": {"queries": [
                    {"name": "never", "query": "{ article { secret } }"}]}}],
            "allowlist": [
                {"collection": "app", "scope": {"global": true}},
                {"collection": "staff", "scope": {"global": false, "roles": ["editor"]}},
                {"collection": "gone"}]}),
        "public",
    )
    .unwrap();
    assert_eq!(
        converted.document["allowlist"],
        json!([
            {"name": "app/articles", "query": "{ article { id } }"},
            {"name": "app/titles", "query": "{ article { title } }"},
            {"name": "staff/all", "query": "{ article { id title } }", "roles": ["editor"]}])
    );
    warned(&converted.warnings, "allowlist[gone]", "allows nothing");
    // And what is written is what the server reads.
    assert!(converted.document.get("tables").is_some());
}
