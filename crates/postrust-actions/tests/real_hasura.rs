//! What a running Hasura exported, read. How the document was made is in
//! `fixtures/real-hasura/README.md`.

use postrust_actions::{Action, Actions, CustomType, TableRelationship};
use pretty_assertions::assert_eq;
use serde_json::Value;

const EXPORT: &str = include_str!("fixtures/real-hasura/export.json");

#[test]
fn the_actions_of_a_real_export_are_read() {
    let metadata: Value = serde_json::from_str(EXPORT).unwrap();
    let read = Action::from_hasura_metadata(&metadata).unwrap();

    // `{:?}` is the one view of an action from outside. It hides URLs and
    // values, which are asked for below.
    let action = |name: &str| {
        let named = format!("name: {name:?}");
        let all: Vec<String> = read.actions.iter().map(|a| format!("{a:?}")).collect();
        all.into_iter().find(|a| a.contains(&named)).unwrap()
    };
    for (name, has) in [
        (
            "stats",
            &["kind: Query", "client_headers: false", "timeout: 30s"][..],
        ),
        (
            "place",
            &[
                "kind: Mutation",
                r#"ty: "[ItemInput!]!", description: Some("what")"#,
                r#"output: Some("Placed!")"#,
                r#"headers: [("x-static", <given>), ("x-env", <from ENV_TOKEN>)]"#,
                "client_headers: true",
                r#"ignored_headers: {"user-agent", "x-secret"}"#,
                "timeout: 12s",
                r#"comment: Some("Place it")"#,
            ],
        ),
        ("later", &["kind: Asynchronous", "client_headers: true"]),
        ("shaped", &["kind: Mutation", r#"method: Some("PUT")"#]),
        // `both` inherits from `user`.
        ("fails", &["kind: Query", r#"roles: {"both", "user"}"#]),
    ] {
        let action = action(name);
        for has in has {
            assert!(action.contains(has), "{name} lacks {has}: {action}");
        }
    }
    assert_eq!(read.actions.len(), 5);
    assert!(action("stats").contains(r#"roles: {"auditor", "both", "user"}"#));

    let mut types: Vec<&str> = read.types.iter().map(CustomType::name).collect();
    types.sort_unstable();
    assert_eq!(
        types,
        [
            "ItemInput",
            "Money",
            "Placed",
            "Speed",
            "Stats",
            "date",
            "timestamptz"
        ]
    );
    let placed = read.types.iter().find(|ty| ty.name() == "Placed").unwrap();
    let CustomType::Object(placed) = placed else {
        panic!("{placed:?}")
    };
    let placed = format!("{placed:?}");
    for relationship in [
        TableRelationship::object("customer", "public", "customers").on("customer_id", "id"),
        TableRelationship::array("orders", "public", "orders").on("customer_id", "customer_id"),
    ] {
        assert!(placed.contains(&format!("{relationship:?}")), "{placed}");
    }

    let ignored: Vec<(&str, &str)> = read
        .ignored
        .iter()
        .map(|ignored| (ignored.entry.as_str(), ignored.key.as_str()))
        .collect();
    assert_eq!(
        ignored,
        [
            ("action \"place\"", "definition.ignored_client_headers"),
            ("type \"date\"", "custom_types"),
            ("type \"timestamptz\"", "custom_types"),
        ]
    );

    std::env::set_var("STUB_URL", "http://localhost:1");
    std::env::set_var("ENV_TOKEN", "token");
    Actions::new(read.actions, read.types).unwrap();
}
