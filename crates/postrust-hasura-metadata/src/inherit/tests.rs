use crate::{convert, Converted, Error};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};

/// Convert one table, `t`, with these roles inheriting.
fn try_roles(table: Value, inherited: Value) -> Result<Converted, Error> {
    let mut table = table;
    table["table"] = "t".into();
    let metadata = json!({
        "version": 3,
        "sources": [{"name": "default", "tables": [table]}],
        "inherited_roles": inherited,
    });
    let converted = convert(&metadata, "public")?;
    // Whatever comes out has to be something the server reads.
    postrust_graphql::names::NameOverrides::parse(&converted.document.to_string()).unwrap();
    Ok(converted)
}

/// What `heir`, whose parents are every role named, may do with `verb`, and
/// the warnings.
fn heir(verb: &str, permissions: &[(&str, Value)]) -> (Option<Value>, Vec<(String, String)>) {
    let parents: Vec<_> = permissions.iter().map(|(role, _)| *role).collect();
    family(
        verb,
        permissions,
        json!([{"role_name": "heir", "role_set": parents}]),
        "heir",
    )
}

fn family(
    verb: &str,
    permissions: &[(&str, Value)],
    inherited: Value,
    role: &str,
) -> (Option<Value>, Vec<(String, String)>) {
    let granted: Vec<_> = permissions
        .iter()
        .map(|(role, permission)| json!({"role": role, "permission": permission}))
        .collect();
    let converted =
        try_roles(json!({ format!("{verb}_permissions"): granted }), inherited).unwrap();
    let given = converted.document["public.t"]["permissions"]
        .get(role)
        .and_then(|verbs| verbs.get(verb))
        .cloned();
    let warnings = converted
        .warnings
        .into_iter()
        .map(|w| (w.at, w.message))
        .collect();
    (given, warnings)
}

#[track_caller]
fn warned(warnings: &[(String, String)], at: &str, message: &str) {
    assert_eq!(warnings.len(), 1, "{warnings:#?}");
    assert_eq!(warnings[0].0, at);
    assert!(warnings[0].1.contains(message), "{warnings:#?}");
    assert!(warnings[0].1.contains("stricter"), "{warnings:#?}");
}

const SELECT: &str = "public.t select_permissions[heir]";

#[test]
fn the_same_columns_are_kept_for_the_rows_of_either_parent() {
    let (given, warnings) = heir(
        "select",
        &[
            (
                "a",
                json!({"columns": ["x", "y"], "filter": {"x": "X-Hasura-A"}}),
            ),
            (
                "b",
                json!({"columns": ["y", "x"], "filter": {"y": {"_eq": 1}}}),
            ),
        ],
    );
    assert_eq!(
        given,
        Some(json!({
            "columns": ["x", "y"],
            "filter": {"_or": [{"x": "X-Hasura-A"}, {"y": {"_eq": 1}}]}
        }))
    );
    assert_eq!(warnings, []);
}

#[test]
fn a_column_only_some_rows_may_show_is_left_out_of_all() {
    let (given, warnings) = heir(
        "select",
        &[
            (
                "a",
                json!({"columns": ["x", "y"], "filter": {"x": 1}, "computed_fields": ["f"]}),
            ),
            ("b", json!({"columns": ["x", "z"], "filter": {"x": 2}})),
        ],
    );
    assert_eq!(
        given,
        Some(json!({"columns": ["x"], "filter": {"_or": [{"x": 1}, {"x": 2}]}}))
    );
    warned(&warnings, SELECT, "leaves y, z and computed fields f out");
}

#[test]
fn every_column_and_a_list_come_to_the_list() {
    let (given, warnings) = heir(
        "select",
        &[
            ("a", json!({"columns": "*", "filter": {"x": 1}})),
            ("b", json!({"columns": ["x"], "filter": {"x": 2}})),
        ],
    );
    assert_eq!(given.unwrap()["columns"], json!(["x"]));
    warned(&warnings, SELECT, "every column but x");
    let all = json!({"columns": "*", "filter": {"x": 1}});
    let other = json!({"columns": "*", "filter": {"x": 2}});
    let (given, warnings) = heir("select", &[("a", all), ("b", other)]);
    assert_eq!(given.unwrap()["columns"], "*");
    assert_eq!(warnings, []);
}

/// Two parents with one filter admit the same rows, so no row shows a column
/// of one and hides it for the other.
#[test]
fn different_columns_of_the_same_rows_are_all_kept() {
    let (given, warnings) = heir(
        "select",
        &[
            (
                "a",
                json!({"columns": ["x"], "filter": {"x": "X-Hasura-A"}, "computed_fields": ["f"]}),
            ),
            (
                "b",
                json!({"columns": ["y"], "filter": {"$and": [{"x": {"$eq": "x-hasura-a"}}]}}),
            ),
        ],
    );
    assert_eq!(
        given,
        Some(json!({
            "columns": ["x", "y"], "computed_fields": ["f"], "filter": {"x": "X-Hasura-A"}
        }))
    );
    assert_eq!(warnings, []);
}

#[test]
fn what_a_parent_of_every_row_sees_is_seen_in_every_row() {
    let (given, warnings) = heir(
        "select",
        &[
            ("a", json!({"columns": ["x", "secret"], "filter": {"x": 1}})),
            ("b", json!({"columns": ["x", "y"], "filter": {}})),
        ],
    );
    assert_eq!(given, Some(json!({"columns": ["x", "y"], "filter": {}})));
    warned(&warnings, SELECT, "leaves secret out");
}

/// An `{}` inside an `_or` is skipped by the server, and `{}` in place of the
/// whole would answer a request Hasura refuses for want of the variable.
#[test]
fn every_row_beside_a_session_variable_keeps_the_variable() {
    let columns = json!(["x"]);
    let (given, warnings) = heir(
        "select",
        &[
            (
                "a",
                json!({"columns": columns, "filter": {"x": {"_in": ["X-Hasura-A"]}}}),
            ),
            ("b", json!({"columns": columns, "filter": {"_and": []}})),
        ],
    );
    let filter = given.unwrap()["filter"].clone();
    assert_eq!(
        filter,
        json!({"_or": [{"_not": {"_or": []}}, {"x": {"_in": ["X-Hasura-A"]}}]})
    );
    assert_eq!(warnings, []);

    let names = postrust_graphql::names::NameOverrides::default();
    let refused = postrust_graphql::role::permission_where(
        &filter,
        &Default::default(),
        &names,
        "public",
        "t",
    );
    assert!(refused.is_err());
}

#[test]
fn nothing_shown_in_every_row_is_nothing_unless_rows_may_be_counted() {
    let a = json!({"columns": ["x"], "filter": {"x": 1}});
    let mut b = json!({"columns": ["y"], "filter": {"y": 1}});
    let (given, warnings) = heir("select", &[("a", a.clone()), ("b", b.clone())]);
    assert_eq!(given, None);
    warned(&warnings, SELECT, "nothing is left");

    b["allow_aggregations"] = true.into();
    let (given, warnings) = heir("select", &[("a", a), ("b", b)]);
    assert_eq!(
        given,
        Some(json!({
            "columns": [], "allow_aggregations": true, "filter": {"_or": [{"x": 1}, {"y": 1}]}
        }))
    );
    warned(&warnings, SELECT, "leaves x, y out");
}

/// Hasura's `Maybe (Max Int)`: the largest limit *given*, so a parent without
/// one does not lift it.
#[test]
fn the_largest_limit_given_applies() {
    let limited = |limit: Value| json!({"columns": "*", "filter": {}, "limit": limit});
    for (limits, expected) in [
        (vec![json!(2), json!(4)], Some(json!(4))),
        (vec![json!(2), json!(null)], Some(json!(2))),
        (vec![json!(null), json!(null)], None),
    ] {
        let (given, warnings) = heir(
            "select",
            &[
                ("a", limited(limits[0].clone())),
                ("b", limited(limits[1].clone())),
            ],
        );
        assert_eq!(given.unwrap().get("limit").cloned(), expected);
        assert_eq!(warnings, []);
    }
}

#[test]
fn aggregates_need_one_parent_and_root_fields_are_put_together() {
    let (given, warnings) = heir(
        "select",
        &[
            (
                "a",
                json!({"columns": "*", "filter": {}, "allow_aggregations": true,
                "query_root_fields": ["select_aggregate"], "subscription_root_fields": []}),
            ),
            (
                "b",
                json!({"columns": "*", "filter": {}, "allow_aggregations": false,
                "query_root_fields": ["select", "select_aggregate"]}),
            ),
        ],
    );
    // `b` says nothing about subscriptions, which is all of them.
    assert_eq!(
        given,
        Some(json!({
            "columns": "*", "filter": {}, "allow_aggregations": true,
            "query_root_fields": ["select", "select_aggregate"]
        }))
    );
    assert_eq!(warnings, []);
}

#[test]
fn a_select_that_cannot_be_read_leaves_nothing_to_inherit() {
    let good = json!({"columns": ["x"], "filter": {}});
    for bad in [
        json!({"columns": ["x"]}),
        json!({"columns": "x", "filter": {}}),
        json!({"columns": ["x"], "filter": {}, "limit": "ten"}),
    ] {
        let granted = json!({"select_permissions": [
            {"role": "a", "permission": good}, {"role": "b", "permission": bad}
        ]});
        // Not through `heir`: the parent's own permission does not parse.
        let converted = convert(
            &json!({
                "sources": [{"tables": [{
                    "table": "t", "select_permissions": granted["select_permissions"]
                }]}],
                "inherited_roles": [{"role_name": "heir", "role_set": ["a", "b"]}]
            }),
            "public",
        )
        .unwrap();
        assert_eq!(
            converted.document["public.t"]["permissions"].get("heir"),
            None
        );
        assert_eq!(converted.warnings.len(), 1);
        assert!(converted.warnings[0].message.contains("stricter"));
    }
}

#[test]
fn a_write_is_inherited_where_the_parents_agree() {
    let insert = json!({"check": {"x": "X-Hasura-A"}, "set": {"z": 1}, "backend_only": true});
    // Said differently, in ways that are the same once read.
    let same = json!({
        "check": {"x": "X-Hasura-A"}, "set": {"z": 1}, "backend_only": true,
        "columns": "*", "validate_input": null, "allow_upsert": true
    });
    let converted = try_roles(
        json!({"insert_permissions": [
            {"role": "a", "permission": insert}, {"role": "b", "permission": same}
        ]}),
        json!([{"role_name": "heir", "role_set": ["a", "b", "c"]},
               {"role_name": "c", "role_set": []}]),
    )
    .unwrap();
    assert_eq!(
        converted.document["public.t"]["permissions"]["heir"]["insert"],
        json!({
            "check": {"x": "X-Hasura-A"}, "set": {"z": 1}, "backend_only": true, "columns": "*"
        })
    );
    let about_heir = converted.warnings.iter().any(|w| w.at.contains("heir"));
    assert!(!about_heir, "{:?}", converted.warnings);

    let update = |columns: Value| json!({"columns": columns, "filter": {}, "check": null});
    let (given, warnings) = heir(
        "update",
        &[
            ("a", update(json!(["x", "y"]))),
            ("b", update(json!(["y", "x"]))),
        ],
    );
    assert_eq!(given, Some(update(json!(["x", "y"]))));
    assert_eq!(warnings, []);
}

/// Hasura gives the role nothing either, so there is nothing to report.
#[test]
fn a_write_the_parents_differ_over_is_nobodys() {
    for (verb, a, b) in [
        (
            "insert",
            json!({"check": {"x": 1}}),
            json!({"check": {"x": 2}}),
        ),
        (
            "insert",
            json!({"check": {}, "set": {"x": 1}}),
            json!({"check": {}}),
        ),
        (
            "insert",
            json!({"check": {}, "backend_only": true}),
            json!({"check": {}}),
        ),
        (
            "update",
            json!({"columns": ["x"], "filter": {}}),
            json!({"columns": ["y"], "filter": {}}),
        ),
        (
            "update",
            json!({"columns": "*", "filter": {}, "check": {}}),
            json!({"columns": "*", "filter": {}}),
        ),
        ("delete", json!({"filter": {}}), json!({"filter": {"x": 1}})),
        // Sent to different webhooks, or to one by only one of them.
        (
            "delete",
            json!({"filter": {}, "validate_input": {"type": "http", "definition": {"url": "http://a"}}}),
            json!({"filter": {}, "validate_input": {"type": "http", "definition": {"url": "http://b"}}}),
        ),
        (
            "insert",
            json!({"check": {}, "validate_input": {"type": "http", "definition": {"url": "http://a"}}}),
            json!({"check": {}}),
        ),
    ] {
        let (given, warnings) = heir(verb, &[("a", a), ("b", b)]);
        assert_eq!(given, None, "{verb}");
        assert_eq!(warnings, [], "{verb}");
    }
}

/// Which of them Hasura finds equal depends on the columns the table has, or
/// on an order it sometimes looks at.
#[test]
fn a_write_the_parents_may_agree_on_is_withheld_and_reported() {
    for (verb, a, b) in [
        (
            "insert",
            json!({"check": {}, "columns": ["x"]}),
            json!({"check": {}, "columns": "*"}),
        ),
        (
            "update",
            json!({"columns": ["x", "y"], "filter": {}, "set": {"y": 1}}),
            json!({"columns": ["x"], "filter": {}, "set": {"y": 1}}),
        ),
        (
            "delete",
            json!({"filter": {"x": "X-Hasura-A"}}),
            json!({"filter": {"x": {"_eq": "x-hasura-a"}}}),
        ),
        (
            "delete",
            json!({"filter": {"_or": [{"x": 1}, {"y": 1}]}}),
            json!({"filter": {"$or": [{"y": 1}, {"x": 1}]}}),
        ),
    ] {
        let (given, warnings) = heir(verb, &[("a", a), ("b", b)]);
        assert_eq!(given, None, "{verb}");
        warned(
            &warnings,
            &format!("public.t {verb}_permissions[heir]"),
            "not written alike",
        );
    }
}

/// The parent keeps the permission without the key, as it always has. Another
/// role does not get a permission looser than the one it would inherit.
#[test]
fn a_write_with_a_key_that_is_not_read_is_not_handed_on() {
    let (given, warnings) = heir(
        "delete",
        &[("a", json!({"filter": {}, "a_later_key": true}))],
    );
    assert_eq!(given, None);
    assert_eq!(warnings.len(), 2);
    assert_eq!(warnings[0].0, "public.t delete_permissions[a]");
    warned(
        &warnings[1..],
        "public.t delete_permissions[heir]",
        "says a_later_key",
    );
}

/// On an update and a delete as on an insert: the heir's is backend-only too,
/// and two parents that differ over it do not agree.
#[test]
fn a_backend_only_write_is_inherited_as_one() {
    for verb in ["update", "delete"] {
        let open = json!({"filter": {}});
        let closed = json!({"filter": {}, "backend_only": true});
        let (given, warnings) = heir(verb, &[("a", closed.clone())]);
        assert_eq!(given.unwrap()["backend_only"], true, "{verb}");
        assert_eq!(warnings, [], "{verb}");
        let (given, _) = heir(verb, &[("a", closed), ("b", open)]);
        assert_eq!(given, None, "{verb}");
    }
}

#[test]
fn a_permission_of_its_own_overrides_one_verb() {
    let (own, theirs) = (json!({"filter": {"x": 1}}), json!({"filter": {}}));
    let select = json!({"columns": ["x"], "filter": {}});
    let converted = try_roles(
        json!({
            "delete_permissions": [
                {"role": "a", "permission": theirs}, {"role": "heir", "permission": own}
            ],
            "select_permissions": [{"role": "a", "permission": select}]
        }),
        json!([{"role_name": "heir", "role_set": ["a"]},
               {"role_name": "grandchild", "role_set": ["heir"]}]),
    )
    .unwrap();
    let permissions = &converted.document["public.t"]["permissions"];
    let expected = json!({"delete": own, "select": select});
    assert_eq!(permissions["heir"], expected);
    assert_eq!(permissions["grandchild"], expected);
    assert_eq!(converted.warnings, []);
}

/// Inheriting instead could grant what the unreadable one was to refuse.
#[test]
fn a_permission_of_its_own_that_cannot_be_read_still_overrides() {
    let converted = try_roles(
        json!({"delete_permissions": [
            {"role": "a", "permission": {"filter": {}}}, {"role": "heir"}
        ]}),
        json!([{"role_name": "heir", "role_set": ["a"]}]),
    )
    .unwrap();
    assert_eq!(
        converted.document["public.t"]["permissions"].get("heir"),
        None
    );
    assert_eq!(converted.warnings.len(), 1);
}

/// Combining in two steps comes to the same as in one, whichever order they
/// are written in.
#[test]
fn a_parent_may_be_inherited_itself() {
    let (given, warnings) = family(
        "select",
        &[
            (
                "a",
                json!({"columns": ["x", "y"], "filter": {"x": 1}, "limit": 3}),
            ),
            ("b", json!({"columns": ["x"], "filter": {"x": 2}})),
            (
                "c",
                json!({"columns": ["x", "y"], "filter": {"x": 3}, "limit": 1}),
            ),
        ],
        json!([{"role_name": "top", "role_set": ["middle", "c"]},
               {"role_name": "middle", "role_set": ["a", "b"]}]),
        "top",
    );
    assert_eq!(
        given,
        Some(json!({
            "columns": ["x"], "limit": 3, "filter": {"_or": [{"x": 1}, {"x": 2}, {"x": 3}]}
        }))
    );
    let at: Vec<_> = warnings.iter().map(|(at, _)| at.as_str()).collect();
    assert_eq!(
        at,
        [
            "public.t select_permissions[middle]",
            "public.t select_permissions[top]"
        ]
    );
}

/// A conflict is no permission, as if the parent had never had one; a doubt
/// is not, because what Hasura gives the child depends on how it falls out.
#[test]
fn a_write_conflict_and_a_doubt_are_passed_on_differently() {
    let nested = json!([{"role_name": "middle", "role_set": ["a", "b"]},
                        {"role_name": "heir", "role_set": ["middle", "c"]}]);
    let c = json!({"filter": {"x": 3}});
    let conflict = [
        ("a", json!({"filter": {"x": 1}})),
        ("b", json!({"filter": {"x": 2}})),
        ("c", c.clone()),
    ];
    let (given, warnings) = family("delete", &conflict, nested.clone(), "heir");
    assert_eq!(given, Some(c.clone()));
    assert_eq!(warnings, []);

    let doubt = [
        ("a", json!({"filter": {"x": 1}})),
        ("b", json!({"filter": {"x": {"_eq": 1}}})),
        ("c", c),
    ];
    let (given, warnings) = family("delete", &doubt, nested, "heir");
    assert_eq!(given, None);
    assert_eq!(warnings.len(), 2, "{warnings:#?}");
}

#[test]
fn a_cycle_is_refused_and_named() {
    let cyclic = json!([{"role_name": "below", "role_set": ["a"]},
                        {"role_name": "a", "role_set": ["b"]},
                        {"role_name": "b", "role_set": ["c"]},
                        {"role_name": "c", "role_set": ["b"]}]);
    let error = try_roles(json!({}), cyclic).unwrap_err();
    assert!(matches!(&error, Error::InheritedRoleCycle(path) if path == "b -> c -> b"));
    let own_parent = json!([{"role_name": "a", "role_set": ["a"]}]);
    let error = try_roles(json!({}), own_parent).unwrap_err();
    assert!(matches!(&error, Error::InheritedRoleCycle(path) if path == "a -> a"));
}

/// Hasura gives it nothing from the parents that are there, either.
#[test]
fn a_parent_nobody_mentions_leaves_the_role_with_nothing_inherited() {
    let (given, warnings) = family(
        "delete",
        &[("a", json!({"filter": {}}))],
        json!([{"role_name": "heir", "role_set": ["a", "ghost"]}]),
        "heir",
    );
    assert_eq!(given, None);
    warned(&warnings, "inherited_roles[heir]", "ghost");
}

#[test]
fn a_parent_only_an_action_or_a_model_mentions_is_there() {
    let converted = convert(
        &json!({
            "sources": [{
                "tables": [{"table": "t", "delete_permissions": [
                    {"role": "a", "permission": {"filter": {}}}
                ]}],
                "logical_models": [{"name": "m", "select_permissions": [{"role": "model"}]}]
            }],
            "actions": [{"name": "act", "permissions": [{"role": "actor"}]}],
            "inherited_roles": [{"role_name": "heir", "role_set": ["a", "actor", "model"]}]
        }),
        "public",
    )
    .unwrap();
    let permissions = &converted.document["public.t"]["permissions"];
    assert_eq!(permissions["heir"], json!({"delete": {"filter": {}}}));
    assert_eq!(converted.warnings.len(), 1);
}

#[test]
fn nothing_is_inherited_from_or_by_the_administrator() {
    let all = json!({"filter": {}});
    let (given, warnings) = heir("delete", &[("admin", all.clone()), ("a", all.clone())]);
    assert_eq!(given, None);
    warned(&warnings, "inherited_roles[heir]", "admin");
    let inherited = json!([{"role_name": "admin", "role_set": ["a"]}]);
    let (given, warnings) = family("delete", &[("a", all)], inherited, "admin");
    assert_eq!(given, None);
    assert_eq!(warnings, []);
}

#[test]
fn a_function_one_parent_may_call_is_inherited() {
    let converted = convert(
        &json!({
            "sources": [{
                "tables": [{"table": "t", "select_permissions": [
                    {"role": "a", "permission": {"columns": "*", "filter": {}}},
                    {"role": "b", "permission": {"columns": "*", "filter": {}}}
                ]}],
                "functions": [
                    {"function": "f", "permissions": [{"role": "a"}]},
                    {"function": "g", "permissions": []}
                ]
            }],
            "inherited_roles": [{"role_name": "top", "role_set": ["heir"]},
                                {"role_name": "heir", "role_set": ["a", "b"]}]
        }),
        "public",
    )
    .unwrap();
    assert_eq!(
        converted.document["functions"],
        json!({"public.f": {"roles": ["a", "heir", "top"]}, "public.g": {"roles": []}})
    );
    assert_eq!(converted.warnings, []);
}

#[test]
fn definitions_that_cannot_be_read_are_refused() {
    for inherited in [
        json!({"role_name": "a", "role_set": []}),
        json!([{"role_set": ["a"]}]),
        json!([{"role_name": "a"}]),
        json!([{"role_name": "a", "role_set": [1]}]),
        json!([{"role_name": "a", "role_set": []}, {"role_name": "a", "role_set": []}]),
    ] {
        let read = try_roles(json!({}), inherited.clone());
        assert!(matches!(read, Err(Error::Shape(_))), "{inherited} was read");
    }
}
