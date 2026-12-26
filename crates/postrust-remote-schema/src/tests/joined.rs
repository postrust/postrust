//! Relationships from a remote's types to a table, as far as they go without
//! a database: what the remote is sent, what comes back of it, and who has
//! the field. `tests/server.rs` has the rows.

use super::*;
use crate::document::{self, Operation};
use crate::RemoteTypeRelationship;
use postrust_server::graphql::async_graphql::parser::parse_query;
use postrust_server::graphql::async_graphql::parser::types::Selection;
use pretty_assertions::assert_eq;

/// `row` and `rows` on a user, by two fields nothing has a value in, and one
/// that everything has.
fn stubbed(url: &str) -> RemoteSchema {
    let on = |relationship: RemoteTypeRelationship| relationship.on("boss", "id");
    RemoteSchema::new("stub", url)
        .type_relationship(on(RemoteTypeRelationship::object(
            "User", "row", "public", "users",
        )))
        .type_relationship(
            on(RemoteTypeRelationship::array(
                "User", "rows", "public", "users",
            ))
            .on("id", "id"),
        )
}

/// What `model` has the remote sent for the first field of `query`.
fn sent(model: &Model, query: &str) -> Result<String, String> {
    let document = parse_query(query).unwrap();
    let (_, operation) = document.operations.iter().next().unwrap();
    let Selection::Field(field) = &operation.node.selection_set.node.items[0].node else {
        panic!("{query}")
    };
    let given = Operation {
        ty: operation.node.ty,
        fragments: &document.fragments,
        definitions: &operation.node.variable_definitions,
        variables: &Variables::default(),
        session: Value::Null,
    };
    let query = document::outgoing(model, &given, &field.node, false)?.query;
    // Whatever it takes to write it, it has to be GraphQL.
    parse_query(&query).unwrap();
    Ok(spaced(&query))
}

/// `query` with one space between any two of its parts, to compare.
fn spaced(query: &str) -> String {
    let apart = ["{", "}", "(", ")"]
        .iter()
        .fold(query.to_string(), |query, mark| {
            query.replace(mark, &format!(" {mark} "))
        });
    apart.split_whitespace().collect::<Vec<_>>().join(" ")
}

async fn model(config: RemoteSchema, role: Option<&str>) -> Arc<Model> {
    let plugin = RemoteSchemas::new([config]).unwrap();
    plugin.load().await.unwrap();
    plugin.served_to(role).1
}

// ------------------------------------------------------------ what is sent

#[tokio::test]
async fn the_fields_joined_on_are_asked_for_in_place_of_the_relationship() {
    const BOSS: &str = "postrust__join_boss: boss";
    const ID: &str = "postrust__join_id: id";
    let remote = stub::start().await;
    let model = model(stubbed(&remote.url), None).await;
    for (selected, expected) in [
        // Alone, and beside something else.
        ("row { id }", BOSS.to_string()),
        ("name row { id }", format!("name {BOSS}")),
        // One that the client has asked for is not asked for again, whichever
        // comes first; under a name that is not its own it is.
        ("rows { id } id", format!("id {BOSS}")),
        ("id: id rows { id }", format!("id: id {BOSS}")),
        ("a: id rows { id }", format!("a: id {BOSS} {ID}")),
        ("boss: name row { id }", format!("boss: name {BOSS}")),
        // Each once, for any number of relationships.
        (
            "row { id } b: row { id } rows { id }",
            format!("{BOSS} {ID}"),
        ),
        // Nested, on the objects that have it.
        (
            "friend { friends { row { id } } }",
            format!("friend {{friends {{{BOSS}}}}}"),
        ),
        // Through an inline fragment, with a type and without, and beside one.
        (
            "... on User { row { id } } ... { row { id } }",
            format!("... on User {{{BOSS}}} ... {{{BOSS}}}"),
        ),
        ("... { boss } row { id }", format!("... {{boss}} {BOSS}")),
    ] {
        let query = sent(&model, &format!("{{ user(id: 1) {{ {selected} }} }}")).unwrap();
        assert_eq!(
            query,
            spaced(&format!("query {{user(id: 1) {{{expected}}}}}")),
            "{selected}"
        );
    }
}

#[tokio::test]
async fn they_are_asked_for_in_a_fragment_and_behind_an_interface_and_a_union() {
    let remote = stub::start().await;
    let model = model(stubbed(&remote.url), None).await;
    let query = sent(
        &model,
        "{ user(id: 1) { name ...F } } fragment F on User { ...G } fragment G on User { row { id } }",
    )
    .unwrap();
    assert!(
        query.contains("fragment G on User { postrust__join_boss: boss }"),
        "{query}"
    );
    assert_eq!(query.matches("boss").count(), 2, "{query}");
    for query in [
        "{ things { ... on User { row { id } } ... on Pet { id } } }",
        "{ node(id: 1) { id ... on User { row { id } } } }",
    ] {
        let query = sent(&model, query).unwrap();
        assert!(
            query.contains("... on User { postrust__join_boss: boss }"),
            "{query}"
        );
    }
}

/// Nothing under it is the remote's to know: not the table's fields, not what
/// the client says about the rows it wants.
#[tokio::test]
async fn nothing_of_the_relationship_itself_is_sent() {
    let remote = stub::start().await;
    let model = model(stubbed(&remote.url), None).await;
    let query = sent(
        &model,
        "query ($secret: Int) { user(id: 1) {
             rows(where: {id: {_eq: $secret}}, limit: 3) { ...Row } } }
         fragment Row on users { id }",
    )
    .unwrap();
    for part in ["secret", "rows", "where", "limit", "Row", "fragment"] {
        assert!(!query.contains(part), "{part}: {query}");
    }
}

#[tokio::test]
async fn a_client_cannot_have_something_else_under_the_name_of_a_join() {
    let remote = stub::start().await;
    let model = model(stubbed(&remote.url), None).await;
    for alias in [
        "postrust__join_boss: name",
        "postrust__join_boss: __typename",
        "postrust__join_: name",
        "postrust__join_friend: friend(id: 1) { id }",
    ] {
        for query in [
            format!("{{ user(id: 1) {{ row {{ id }} {alias} }} }}"),
            format!("{{ user(id: 1) {{ row {{ id }} ...F }} }} fragment F on User {{ {alias} }}"),
        ] {
            let refused = sent(&model, &query).unwrap_err();
            assert!(refused.contains("kept for this server"), "{refused}");
        }
    }
    // What a server like this one sends, in front of this one.
    let query = "{ user(id: 1) { postrust__join_boss: boss row { id } } }";
    sent(&model, query).unwrap();
}

// ---------------------------------------------------------- what comes back

#[tokio::test]
async fn an_object_without_a_key_is_joined_to_nothing_and_the_key_is_not_shown() {
    let remote = stub::start().await;
    let config = stubbed(&remote.url).type_prefix("S_").namespace("up");
    let gateway = Gateway::with([config]).await;
    let answer = gateway
        .ask(
            r#"{ up { user(id: "1") { name row { id } ...F }
                      things { __typename ... on S_User { rows { id } } } } }
               fragment F on S_User { friends { all: rows { id } } }"#,
        )
        .await;
    let nothing = json!({"all": []});
    assert_eq!(
        answer,
        json!({"data": {"up": {
            "user": {"name": "user 1", "row": null, "friends": [nothing, nothing]},
            "things": [{"__typename": "S_User", "rows": []}, {"__typename": "S_Pet"}]
        }}})
    );
    let received = remote.received();
    assert_eq!(received.len(), 1);
    let query = received[0].query();
    assert!(query.contains("postrust__join_boss: boss"), "{query}");
}

/// What a mutation gives back has it as well.
#[tokio::test]
async fn it_is_on_the_type_wherever_the_type_is() {
    let remote = stub::start().await;
    let gateway = Gateway::with([stubbed(&remote.url)]).await;
    let answer = gateway
        .ask(r#"mutation { rename(id: "1", name: "n") { name row { id } } }"#)
        .await;
    assert_eq!(
        answer,
        json!({"data": {"rename": {"name": "n", "row": null}}})
    );
    assert_eq!(remote.renamed.load(Ordering::SeqCst), 1);
}

// ------------------------------------------------------------- who has it

/// The fields that `role` finds on the remote's user.
async fn fields(gateway: &Gateway, role: &str) -> Vec<String> {
    let query = r#"{ __type(name: "User") { fields { name } } }"#;
    let answer = gateway.ask_as(Some(role), query, json!({})).await;
    let fields = answer["data"]["__type"]["fields"].as_array();
    fields
        .unwrap_or_else(|| panic!("{role}: {answer}"))
        .iter()
        .filter_map(|field| field["name"].as_str().map(str::to_string))
        .collect()
}

#[tokio::test]
async fn a_role_has_it_with_the_type_the_table_and_every_field_joined_on() {
    const USER: &str = "schema { query: Upstream } type Upstream { user(id: ID!): User }";
    let permissions = json!({"tables": {"public.users": {"permissions": {
        "reader": {"select": {"columns": "*", "filter": {}}},
        "whole": {"select": {"columns": "*", "filter": {}}},
        "part": {"select": {"columns": "*", "filter": {}}},
        // Of the table, not the column joined on.
        "blind": {"select": {"columns": [], "filter": {}}}}},
        "public.another": {"permissions": {
            "tableless": {"select": {"columns": "*", "filter": {}}}}}}});
    let remote = stub::start().await;
    let config = stubbed(&remote.url)
        .roles(["reader", "blind", "tableless"])
        .role_schema(
            "whole",
            format!("{USER} type User {{ id: ID! boss: ID name: String }}"),
        )
        // Lacks the `id` that `rows` joins on as well.
        .role_schema(
            "part",
            format!("{USER} type User {{ name: String boss: ID }}"),
        );
    let plugin = RemoteSchemas::new([config]).unwrap();
    plugin.load().await.unwrap();
    let gateway = Gateway::build(&plugin, &permissions.to_string()).unwrap();
    for (role, expected) in [
        ("admin", vec!["row", "rows"]),
        ("reader", vec!["row", "rows"]),
        ("whole", vec!["row", "rows"]),
        ("part", vec!["row"]),
        ("blind", vec![]),
        ("tableless", vec![]),
    ] {
        let fields = fields(&gateway, role).await;
        assert!(fields.contains(&"boss".to_string()), "{role}: {fields:?}");
        let there: Vec<&str> = ["row", "rows"]
            .into_iter()
            .filter(|name| fields.contains(&name.to_string()))
            .collect();
        assert_eq!(there, expected, "{role}");
    }
}

#[tokio::test]
async fn a_part_without_the_type_or_with_a_preset_on_the_field_has_none() {
    let remote = stub::start().await;
    let by_friend = RemoteTypeRelationship::object("User", "row", "public", "users");
    let without = "schema { query: Upstream } type Upstream { numbers: [Int] }";
    let part = model(
        RemoteSchema::new("stub", &remote.url)
            .type_relationship(by_friend.on("id", "id"))
            .role_schema("customer", without),
        Some("customer"),
    )
    .await;
    assert!(part.joins().is_empty());

    let data = |args: Value| {
        json!({"__schema": {"queryType": {"name": "Query"}, "types": [
            {"kind": "OBJECT", "name": "Query", "fields": [
                {"name": "a", "args": [], "type": {"kind": "OBJECT", "name": "A"}}]},
            {"kind": "OBJECT", "name": "A", "fields": [
                {"name": "key", "args": args, "type": {"kind": "SCALAR", "name": "ID"}}]}]}})
    };
    let string = json!({"kind": "SCALAR", "name": "String"});
    let read = |args| {
        let config = RemoteSchema::new("a", "https://example.com");
        Model::read(data(args), &config).unwrap()
    };
    let bind = |model: &Model| {
        RemoteTypeRelationship::object("A", "row", "public", "rows")
            .on("key", "id")
            .bind(model)
            .map(|_| ())
    };
    // An argument that may be left out is.
    let whole = read(json!([{"name": "of", "type": string}]));
    bind(&whole).unwrap();
    let preset = crate::subset::part(
        &whole,
        "customer",
        r#"type Query { a: A } type A { key(of: String @preset(value: "x")): ID }"#,
        false,
    )
    .unwrap();
    assert!(bind(&preset).unwrap_err().contains("@preset"));
    let needed = read(json!([{"name": "of", "type": {"kind": "NON_NULL", "ofType": string}}]));
    assert!(bind(&needed).unwrap_err().contains("needs the argument"));
}

// ------------------------------------------------------------- declaration

#[tokio::test]
async fn one_that_does_not_fit_the_remote_stops_the_start_and_is_named() {
    let remote = stub::start().await;
    let on = |ty: &str, name: &str, field: &str| {
        RemoteTypeRelationship::object(ty, name, "public", "users").on(field, "id")
    };
    for (relationship, said) in [
        (on("Nobody", "rel", "id"), "no type Nobody"),
        // By the remote's name, not the one it has here.
        (on("S_User", "rel", "id"), "no type S_User"),
        (on("Node", "rel", "id"), "not an object type"),
        (on("Thing", "rel", "id"), "not an object type"),
        (on("Color", "rel", "id"), "not an object type"),
        (on("Upstream", "rel", "numbers"), "a root type"),
        (on("UpstreamMutation", "rel", "rename"), "a root type"),
        (on("User", "rel", "nothing"), "no field User.nothing"),
        (on("User", "rel", "friend"), "not one scalar"),
        (on("User", "rel", "friends"), "not one scalar"),
        (on("User", "name", "id"), "has a field \"name\" already"),
    ] {
        let config = || {
            RemoteSchema::new("stub", &remote.url)
                .type_prefix("S_")
                .type_relationship(relationship.clone())
        };
        let refused = RemoteSchemas::new([config()]).unwrap().load().await;
        let refused = refused.err().unwrap();
        assert!(
            matches!(refused, RemoteSchemaError::Relationship { .. }),
            "{refused}"
        );
        let refused = refused.to_string();
        assert!(
            refused.contains(said)
                && refused.contains("\"stub\"")
                && refused.contains(&relationship.label()),
            "{said}: {refused}"
        );
        // Without it, and for a role whose part lacks what it clashes with
        // too.
        let config = config().start_without_it().role_schema(
            "reader",
            "schema { query: Upstream } type Upstream { user(id: ID!): User }
             type User { id: ID! }",
        );
        let plugin = RemoteSchemas::new([config]).unwrap();
        plugin.load().await.unwrap();
        assert!(plugin.remotes().missing().is_empty());
        for role in [None, Some("reader")] {
            assert!(plugin.served_to(role).1.joins().is_empty(), "{said}");
        }
        Gateway::build(&plugin, PERMISSIONS).unwrap();
    }
}

#[tokio::test]
async fn one_that_does_not_fit_the_table_names_the_relationship() {
    let remote = stub::start().await;
    for (table, column) in [("nothing", "id"), ("users", "nothing")] {
        let config = RemoteSchema::new("stub", &remote.url).type_relationship(
            RemoteTypeRelationship::array("User", "rel", "public", table).on("id", column),
        );
        let plugin = RemoteSchemas::new([config]).unwrap();
        plugin.load().await.unwrap();
        let refused = Gateway::build(&plugin, PERMISSIONS).err().unwrap();
        for part in ["User.rel", "\"stub\"", "nothing"] {
            assert!(refused.contains(part), "{part}: {refused}");
        }
    }
}

#[test]
fn one_that_cannot_be_one_is_refused_before_anything_is_asked() {
    let rel = |ty: &str, name: &str, table: &str| {
        RemoteTypeRelationship::object(ty, name, "public", table)
    };
    let remote = |relationships: Vec<RemoteTypeRelationship>| {
        relationships.into_iter().fold(
            RemoteSchema::new("a", "https://example.com"),
            RemoteSchema::type_relationship,
        )
    };
    let good = || rel("User", "row", "rows").on("id", "id");
    for relationships in [
        vec![rel("User", "row", "rows")],
        vec![rel("User", "", "rows").on("id", "id")],
        vec![rel("User", "__row", "rows").on("id", "id")],
        vec![rel("not a type", "row", "rows").on("id", "id")],
        vec![rel("User", "row", "").on("id", "id")],
        vec![good().on("a b", "id")],
        vec![good().on("__typename", "id")],
        vec![good().on("org", "")],
        vec![good(), good()],
    ] {
        let refused = RemoteSchemas::new([remote(relationships)]).err().unwrap();
        assert!(
            matches!(&refused, ConfigError::Relationship { remote, .. } if remote == "a"),
            "{refused}"
        );
    }
    let another = rel("Pet", "row", "rows").on("id", "id");
    RemoteSchemas::new([remote(vec![good(), another])]).unwrap();
}
