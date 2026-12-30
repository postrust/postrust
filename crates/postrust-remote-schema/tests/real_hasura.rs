//! What a running Hasura exported, read. How the document was made is in
//! `fixtures/real-hasura/README.md`.

use postrust_remote_schema::{RemoteSchema, RemoteSchemas};
use pretty_assertions::assert_eq;
use serde_json::Value;

const EXPORT: &str = include_str!("fixtures/real-hasura/export.json");

#[test]
fn the_remotes_of_a_real_export_are_read() {
    let metadata: Value = serde_json::from_str(EXPORT).unwrap();
    let read = RemoteSchema::from_hasura_metadata(&metadata).unwrap();

    // `{:?}` is the one view of a remote from outside. It hides URLs, values
    // and the roles' schemas; that those parse is what the end is for.
    let [ships, users] = read.remotes.as_slice() else {
        panic!("{:?}", read.remotes)
    };
    let (ships, users) = (format!("{ships:?}"), format!("{users:?}"));
    for (remote, has) in [
        (
            &ships,
            &[
                r#"name: "ships", url: <from SHIPS_URL>"#,
                r#"headers: [("x-static", <given>), ("x-env", <from ENV_TOKEN>), ("x-tpl", <given>)]"#,
                "timeout: 60s",
                r#"role_schemas: [("user", <given>)]"#,
                "public: false",
                "session_variables: true, client_headers: true",
                r#"table: "orders", name: "shipment""#,
                r#"("id", <column id>)"#,
                r#"type_name: "Shipment", name: "order", many: false"#,
                r#"on: [("order_id", "id")]"#,
                r#"type_name: "Shipment", name: "receiver", remote: "users""#,
                r#"("id", <column customer_id>)"#,
            ][..],
        ),
        (
            &users,
            &[
                r#"name: "users", url: <given>, headers: []"#,
                "timeout: 25s",
                r#"type_prefix: "U_", type_suffix: "_t", namespace: Some("people")"#,
                r#"role_schemas: [("user", <given>)]"#,
                "session_variables: true, client_headers: false",
                r#"table: "customers", name: "similar""#,
                // The older form of a relationship.
                r#"table: "orders", name: "buyer""#,
                r#"type_name: "User", name: "orders", many: true, aggregate: false"#,
                r#"type_name: "User", name: "orders_aggregate", many: true, aggregate: true"#,
                r#"on: [("num", "customer_id")]"#,
            ],
        ),
    ] {
        for has in has {
            assert!(remote.contains(has), "no {has} in {remote}");
        }
    }

    let ignored: Vec<(Option<&str>, &str)> = read
        .ignored
        .iter()
        .map(|ignored| (ignored.remote.as_deref(), ignored.key.as_str()))
        .collect();
    assert_eq!(
        ignored,
        [
            (
                Some("users"),
                "the relationship \"similar\" of table public.customers"
            ),
            (Some("ships"), "the inherited role \"both\""),
            (Some("users"), "the inherited role \"both\""),
        ]
    );

    std::env::set_var("STUB_URL", "http://localhost:1");
    std::env::set_var("SHIPS_URL", "http://localhost:1/graphql/ships");
    std::env::set_var("ENV_TOKEN", "token");
    RemoteSchemas::new(read.remotes).unwrap();
}
