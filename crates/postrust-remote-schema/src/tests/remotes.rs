//! Relationships from a remote's types to a remote: two of them, `a` and `b`,
//! that serve the same schema and are asked different things.
//! `tests/server.rs` has the way through a table.

use super::*;
use crate::{RemoteToRemoteRelationship, RemoteTypeRelationship};
use pretty_assertions::assert_eq;

/// To `user(id: <by>)` of the remote `to`, as `name` on a user.
fn to_user(name: &str, to: &str, by: &str) -> RemoteToRemoteRelationship {
    RemoteToRemoteRelationship::new("User", name, to, "user").field("id", by)
}

/// `b`, under names of its own.
fn b(remote: &stub::Remote) -> RemoteSchema {
    RemoteSchema::new("b", &remote.url)
        .type_prefix("B_")
        .namespace("b")
}

async fn two() -> (stub::Remote, stub::Remote) {
    (stub::start().await, stub::start().await)
}

/// Every query `remote` was sent.
fn queries(remote: &stub::Remote) -> Vec<String> {
    let received = remote.received();
    received.iter().map(|r| r.query().to_string()).collect()
}

// ------------------------------------------------------------ what is asked

#[tokio::test]
async fn the_objects_of_one_remote_have_a_field_of_another() {
    let (here, there) = two().await;
    let gateway = Gateway::with([
        RemoteSchema::new("a", &here.url)
            .type_prefix("A_")
            .remote_relationship(to_user("peer", "b", "id")),
        b(&there),
    ])
    .await;
    here.received();
    there.received();

    // What it is joined on is not asked for by the client, and not shown.
    let answer = gateway
        .ask_as(
            ADMIN,
            r#"query ($of: ID, $mine: ID!) {
                 user(id: $mine) { friends { name peer { ...Peer } } } }
               fragment Peer on B_User { __typename n: name friend(id: $of) { id } }"#,
            json!({"of": "5", "mine": "1"}),
        )
        .await;
    let friend = |id: u32| {
        json!({"name": format!("user {id}"), "peer": {
            "__typename": "B_User", "n": format!("user {id}"), "friend": {"id": "5"}}})
    };
    assert_eq!(
        answer,
        json!({"data": {"user": {"friends": [friend(7), friend(8)]}}})
    );

    // Neither is told of what is asked of the other.
    let sent = here.received();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].body["variables"], json!({"mine": "1"}));
    let query = sent[0].query();
    assert!(query.contains("postrust__join_id: id"), "{query}");
    for part in ["peer", "Peer", "fragment", "$of"] {
        assert!(!query.contains(part), "{part}: {query}");
    }
    let sent = there.received();
    assert_eq!(sent.len(), 1, "one request for all of the objects");
    assert_eq!(
        sent[0].body["variables"],
        json!({"of": "5", "postrust__0_0": "7", "postrust__1_0": "8"})
    );
    let query = sent[0].query();
    // By the names it knows itself.
    assert!(query.contains("fragment Peer on User"), "{query}");
    assert!(!query.contains("$mine"), "{query}");
}

#[tokio::test]
async fn a_field_that_is_selected_is_not_asked_for_again_and_a_batch_is_split() {
    let (here, there) = two().await;
    let gateway = Gateway::with([
        RemoteSchema::new("a", &here.url).remote_relationship(to_user("peer", "b", "id")),
        b(&there).batch_size(1),
    ])
    .await;
    there.received();
    here.received();
    let answer = gateway
        .ask(r#"{ user(id: "1") { friends { id peer { id } } } }"#)
        .await;
    let friend = |id: &str| json!({"id": id, "peer": {"id": id}});
    assert_eq!(
        answer,
        json!({"data": {"user": {"friends": [friend("7"), friend("8")]}}})
    );
    let sent = queries(&here);
    assert!(!sent[0].contains("postrust__join"), "{sent:?}");
    assert_eq!(there.received().len(), 2);
}

/// The same remote, and a type that leads to itself: as far as the query goes.
#[tokio::test]
async fn a_remote_may_be_joined_to_itself_and_round_in_a_circle() {
    let (here, there) = two().await;
    let gateway = Gateway::with([
        RemoteSchema::new("a", &here.url)
            .remote_relationship(to_user("ranked", "a", "rank"))
            .remote_relationship(to_user("peer", "b", "id")),
        b(&there).remote_relationship(to_user("back", "a", "id")),
    ])
    .await;
    here.received();
    there.received();
    let answer = gateway
        .ask(r#"{ user(id: "1") { ranked { id ranked { name ranked { name } } } } }"#)
        .await;
    assert_eq!(
        answer,
        json!({"data": {"user": {"ranked": {"id": "7", "ranked": {
            "name": "user 7", "ranked": {"name": "user 7"}}}}}})
    );
    assert_eq!(here.received().len(), 4);

    let answer = gateway
        .ask(r#"{ user(id: "1") { peer { back { __typename peer { __typename id } } } } }"#)
        .await;
    assert_eq!(
        answer,
        json!({"data": {"user": {"peer": {"back": {
            "__typename": "User", "peer": {"__typename": "B_User", "id": "1"}}}}}})
    );
    assert_eq!((here.received().len(), there.received().len()), (2, 2));
}

#[tokio::test]
async fn an_object_without_a_key_is_answered_null_and_nobody_is_asked() {
    let (here, there) = two().await;
    let gateway = Gateway::with([
        RemoteSchema::new("a", &here.url).remote_relationship(to_user("chief", "b", "boss")),
        b(&there),
    ])
    .await;
    there.received();
    let answer = gateway
        .ask(r#"{ user(id: "1") { name chief { name } } none: user(id: "0") { chief { id } } }"#)
        .await;
    assert_eq!(
        answer,
        json!({"data": {"user": {"name": "user 1", "chief": null}, "none": null}})
    );
    assert!(there.received().is_empty());
}

/// It is on the type wherever that is, and works out of a mutation, where the
/// other remote is still asked a query.
#[tokio::test]
async fn it_is_behind_fragments_and_in_what_a_mutation_gives_back() {
    let (here, there) = two().await;
    let gateway = Gateway::with([
        RemoteSchema::new("a", &here.url).remote_relationship(to_user("peer", "b", "id")),
        b(&there),
    ])
    .await;
    there.received();
    let answer = gateway
        .ask(
            r#"{ things { ... on User { ...F } ... on Pet { sound } } node(id: "1") { ...F } }
               fragment F on User { ... { peer { id } } }"#,
        )
        .await;
    let peer = json!({"peer": {"id": "1"}});
    assert_eq!(
        answer,
        json!({"data": {"things": [peer, {"sound": "woof"}], "node": peer}})
    );
    there.received();
    let answer = gateway
        .ask(r#"mutation { rename(id: "3", name: "n") { name peer { name } } }"#)
        .await;
    assert_eq!(
        answer,
        json!({"data": {"rename": {"name": "n", "peer": {"name": "user 3"}}}})
    );
    assert_eq!(here.renamed.load(Ordering::SeqCst), 1);
    assert!(queries(&there)[0].starts_with("query"));
}

#[tokio::test]
async fn arguments_are_templates_values_and_the_clients_own() {
    let (here, there) = two().await;
    let on = |name: &str, field: &str| RemoteToRemoteRelationship::new("User", name, "b", field);
    let gateway = Gateway::with([
        RemoteSchema::new("a", &here.url)
            .remote_relationship(
                on("said", "echo")
                    .template("point", &json!({"x": "$rank", "color": "$favorite"}))
                    .value("color", "GREEN"),
            )
            // One of what the root field gives back.
            .remote_relationship(on("deep", "again").then("user").field("id", "id"))
            .remote_relationship(on("misfit", "echo").field("number", "name"))
            // Joined on nothing at all.
            .remote_relationship(on("fixed", "user").value("id", "5")),
        b(&there),
    ])
    .await;
    let user = |fields: &str| format!(r#"{{ user(id: "1") {{ {fields} }} }}"#);
    let answer = gateway
        .ask(&user(r#"said(text: "t") deep { name } favorite"#))
        .await;
    assert_eq!(
        answer["data"]["user"],
        json!({"said": {"point": {"x": 7, "color": "RED"}, "color": "GREEN", "text": "t"},
               "deep": {"name": "user 1"}, "favorite": "RED"}),
        "{answer}"
    );
    here.received();
    let answer = gateway.ask(&user("fixed { id }")).await;
    assert_eq!(answer, json!({"data": {"user": {"fixed": {"id": "5"}}}}));
    assert!(queries(&here)[0].contains("{__typename }"));

    there.received();
    for fields in ["said(color: RED)", "deep(id: 1) { id }", "misfit"] {
        let answer = gateway.ask(&user(fields)).await;
        assert!(
            answer["errors"].is_array() || answer["refused"].is_string(),
            "{fields}: {answer}"
        );
        // A value is not repeated.
        assert!(!answer.to_string().contains("user 1"), "{answer}");
    }
    assert!(there.received().is_empty());
}

#[tokio::test]
async fn an_error_of_the_other_remotes_is_passed_on() {
    let (here, there) = two().await;
    let gateway = Gateway::with([
        RemoteSchema::new("a", &here.url).remote_relationship(to_user("peer", "b", "id")),
        b(&there),
    ])
    .await;
    let answer = gateway
        .ask(r#"{ user(id: "1") { friend(id: "666") { peer { id } } } }"#)
        .await;
    let said = message(&answer);
    assert!(
        said.contains("\"b\"") && said.contains("no such user"),
        "{answer}"
    );
    assert_eq!(
        answer["errors"][0]["extensions"]["path"],
        "$.selectionSet.user.selectionSet.friend.selectionSet.peer"
    );
}

/// What the object's remote gave is checked before it is sent on.
#[tokio::test]
async fn an_answer_that_lacks_the_key_is_the_first_remotes_fault() {
    let there = stub::start().await;
    let schema = introspected(json!([
        object("Q", json!([field("item", named("OBJECT", "Item"))])),
        object("Item", json!([field("id", named("SCALAR", "ID"))])),
    ]));
    let url = stub::scripted(vec![
        (200, vec![], json!({ "data": schema }).to_string()),
        (200, vec![], json!({"data": {"item": {}}}).to_string()),
    ])
    .await;
    let gateway = Gateway::with([
        RemoteSchema::new("a", url).remote_relationship(
            RemoteToRemoteRelationship::new("Item", "user", "b", "user").field("id", "id"),
        ),
        b(&there),
    ])
    .await;
    there.received();
    let answer = gateway.ask("{ item { user { id } } }").await;
    let said = message(&answer);
    assert!(
        said.contains("remote schema \"a\"") && said.contains("\"id\" is missing"),
        "{answer}"
    );
    assert!(there.received().is_empty());
}

// ------------------------------------------------------------- who is told

/// Each remote is sent what a query of the caller's own to it would be.
#[tokio::test]
async fn neither_remote_is_sent_what_is_for_the_other() {
    let (here, there) = two().await;
    let gateway = Gateway::with([
        RemoteSchema::new("a", &here.url)
            .header("authorization", "Bearer FOR-A")
            .header("x-key-a", "FOR-A")
            .forward_client_headers()
            .roles(["reader"])
            .remote_relationship(to_user("peer", "b", "id")),
        b(&there)
            .header("x-key-b", "FOR-B")
            .send_session_variables()
            .roles(["reader"]),
    ])
    .await;
    here.received();
    there.received();
    for query in [
        r#"{ user(id: "1") { peer { id } } }"#,
        // Asked itself, to compare.
        r#"{ b { user(id: "1") { id } } }"#,
    ] {
        let answer = gateway
            .ask_from(
                Some("reader"),
                &[("user_id", "42")],
                &[("cookie", "session=1")],
                query,
                json!({}),
            )
            .await;
        assert!(answer["errors"].is_null(), "{answer}");
        for sent in here.received() {
            assert_eq!(sent.headers["cookie"], "session=1");
            assert_eq!(sent.headers["authorization"], "Bearer FOR-A");
            assert!(!sent.headers.contains_key("x-hasura-user-id"));
            assert!(!format!("{:?}", sent.headers).contains("FOR-B"));
        }
        let sent = there.received();
        assert_eq!(sent.len(), 1);
        let headers = &sent[0].headers;
        assert_eq!(headers["x-key-b"], "FOR-B");
        assert_eq!(headers["x-hasura-user-id"], "42");
        assert_eq!(headers["x-hasura-role"], "reader");
        for name in ["authorization", "x-key-a", "cookie"] {
            assert!(!headers.contains_key(name), "{name}: {query}");
        }
    }
}

// -------------------------------------------------------------- who has it

#[tokio::test]
async fn a_role_has_it_with_its_part_of_both_remotes() {
    const ROOT: &str = "schema { query: Upstream } type Upstream";
    let on = |name: &str, field: &str| RemoteToRemoteRelationship::new("User", name, "b", field);
    let user = |fields: &str| format!("{ROOT} {{ user(id: ID!): User }} type User {{ {fields} }}");
    // What `reader` has of the one and of the other, and what comes of it.
    // Neither is the whole.
    let whole_a = || user("id: ID! name: String");
    let whole_b = || {
        format!(
            "{ROOT} {{ user(id: ID!): User echo(text: String color: Color): Json }}
             type User {{ name: String }} scalar Json enum Color {{ RED }}"
        )
    };
    let preset = r#"type Upstream { user(id: ID! @preset(value: "9")): User
                                    echo(text: String color: Color @preset(value: RED)): Json }
                    type User { name: String } scalar Json enum Color { RED }
                    schema { query: Upstream }"#;
    for (of_a, of_b, expected) in [
        (Some(whole_a()), Some(whole_b()), vec!["peer", "said"]),
        // `said` joins on the name.
        (Some(user("id: ID!")), Some(whole_b()), vec!["peer"]),
        (Some(user("name: String")), Some(whole_b()), vec!["said"]),
        (Some(whole_a()), Some(user("name: String")), vec!["peer"]),
        (
            Some(whole_a()),
            Some(format!(
                "{ROOT} {{ echo(color: Color): Json }} scalar Json enum Color {{ RED }}"
            )),
            vec![],
        ),
        (Some(whole_a()), Some(preset.to_string()), vec!["said"]),
        // Nothing of the other remote.
        (Some(whole_a()), None, vec![]),
    ] {
        let (here, there) = two().await;
        let mut a = RemoteSchema::new("a", &here.url)
            .remote_relationship(on("peer", "user").field("id", "id"))
            .remote_relationship(on("said", "echo").field("text", "name"));
        let mut b = b(&there);
        if let Some(sdl) = &of_a {
            a = a.role_schema("reader", sdl);
        }
        if let Some(sdl) = &of_b {
            b = b.role_schema("reader", sdl);
        }
        let gateway = Gateway::with([a, b]).await;
        there.received();
        for (role, expected) in [("admin", vec!["peer", "said"]), ("reader", expected)] {
            for (name, fields) in [("peer", "peer { name }"), ("said", "said")] {
                let query = format!(r#"{{ user(id: "1") {{ {fields} }} }}"#);
                let answer = gateway.ask_as(Some(role), &query, json!({})).await;
                assert_eq!(
                    answer["data"]["user"][name].is_object(),
                    expected.contains(&name),
                    "{role}: {name}: {of_a:?}: {of_b:?}: {answer}"
                );
                // Refused before anybody is asked.
                assert_eq!(
                    there.received().len(),
                    usize::from(expected.contains(&name))
                );
            }
        }
    }
}

/// A preset on an argument the relationship leaves to the client goes with it.
#[tokio::test]
async fn a_roles_presets_at_the_other_remote_are_sent() {
    let (here, there) = two().await;
    let gateway = Gateway::with([
        RemoteSchema::new("a", &here.url)
            .roles(["reader"])
            .remote_relationship(
                RemoteToRemoteRelationship::new("User", "said", "b", "echo").field("text", "name"),
            ),
        b(&there).role_schema(
            "reader",
            r#"schema { query: Upstream } scalar Json
               type Upstream { echo(text: String any: Json @preset(value: "x-hasura-user-id")): Json }"#,
        ),
    ])
    .await;
    let query = r#"{ user(id: "1") { said } }"#;
    let answer = gateway
        .ask_with(Some("reader"), &[("user_id", "42")], query, json!({}))
        .await;
    assert_eq!(
        answer,
        json!({"data": {"user": {"said": {"text": "user 1", "any": "42"}}}})
    );
}

/// With one schema for everybody it is the resolver that has to refuse.
#[tokio::test]
async fn a_stranger_to_the_other_remote_is_refused_before_it_is_asked() {
    let (here, there) = two().await;
    let plugin = RemoteSchemas::new([
        RemoteSchema::new("a", &here.url)
            .public()
            .remote_relationship(to_user("peer", "b", "id")),
        b(&there).roles(["reader"]),
    ])
    .unwrap();
    plugin.load().await.unwrap();
    let gateway = Gateway::build(&plugin, "{}").unwrap();
    there.received();
    let query = r#"{ user(id: "1") { peer { id } } }"#;
    for role in [None, Some("other")] {
        let answer = gateway.ask_as(role, query, json!({})).await;
        assert!(
            message(&answer).contains("\"b\" is not open to this role"),
            "{answer}"
        );
    }
    assert!(there.received().is_empty());
    let answer = gateway.ask_as(Some("reader"), query, json!({})).await;
    assert_eq!(answer["data"]["user"]["peer"]["id"], "1");
}

// ------------------------------------------------------------- declaration

#[test]
fn one_that_cannot_be_one_is_refused_before_anything_is_asked() {
    let rel = |ty: &str, name: &str, to: &str| {
        RemoteToRemoteRelationship::new(ty, name, to, "user").field("id", "id")
    };
    let with = |relationships: Vec<RemoteToRemoteRelationship>| {
        relationships.into_iter().fold(
            RemoteSchema::new("a", "https://example.com"),
            RemoteSchema::remote_relationship,
        )
    };
    let table = RemoteTypeRelationship::object("User", "peer", "public", "users").on("id", "id");
    for (config, said) in [
        (
            with(vec![rel("User", "peer", "c")]),
            "no remote schema \"c\"",
        ),
        (with(vec![rel("User", "peer", "")]), "no remote schema \"\""),
        (with(vec![rel("a type", "peer", "a")]), "its type"),
        (with(vec![rel("User", "__peer", "a")]), "its name"),
        (
            with(vec![rel("User", "peer", "a").field("x", "a b")]),
            "\"a b\"",
        ),
        (
            with(vec![rel("User", "peer", "a").field("x", "__typename")]),
            "__typename",
        ),
        (
            with(vec![rel("User", "peer", "a").value("id", "SECRET")]),
            "given twice",
        ),
        (
            with(vec![rel("User", "peer", "a"), rel("User", "peer", "b")]),
            "another of that name",
        ),
        // One to a table counts.
        (
            with(vec![rel("User", "peer", "a")]).type_relationship(table),
            "another of that name",
        ),
    ] {
        let other = RemoteSchema::new("b", "https://example.com");
        let refused = RemoteSchemas::new([config, other]).err().unwrap();
        assert!(
            matches!(&refused, ConfigError::Relationship { remote, .. } if remote == "a"),
            "{refused}"
        );
        let refused = refused.to_string();
        assert!(refused.contains(said), "{said}: {refused}");
        assert!(!refused.contains("SECRET"), "{refused}");
    }
    // To one that comes later, or to itself.
    let good = with(vec![rel("User", "peer", "b"), rel("Pet", "peer", "a")]);
    let other = RemoteSchema::new("b", "https://example.com");
    RemoteSchemas::new([good, other]).unwrap();
}

#[tokio::test]
async fn one_that_does_not_fit_either_remote_stops_the_start_and_is_named() {
    let (here, there) = two().await;
    let on =
        |ty: &str, name: &str, field: &str| RemoteToRemoteRelationship::new(ty, name, "b", field);
    for (relationship, said) in [
        // On the type.
        (
            on("Nobody", "rel", "user").field("id", "id"),
            "no type Nobody",
        ),
        (on("Node", "rel", "user").field("id", "id"), "not an object"),
        (
            on("Upstream", "rel", "user").field("id", "big"),
            "a root type",
        ),
        (
            on("User", "rel", "user").field("id", "nothing"),
            "no field User.nothing",
        ),
        (
            on("User", "rel", "user").field("id", "friend"),
            "not one scalar",
        ),
        (
            on("User", "name", "user").field("id", "id"),
            "has a field \"name\" already",
        ),
        // At the other remote, which is named.
        (
            on("User", "rel", "nothing").field("id", "id"),
            "in remote schema \"b\", there is no field Upstream.nothing",
        ),
        (
            on("User", "rel", "user").field("nothing", "id"),
            "no argument \"nothing\"",
        ),
        (
            on("User", "rel", "echo").field("point", "id"),
            "is an input object",
        ),
        (
            on("User", "rel", "echo").value("color", "SECRET"),
            "not a value of type Color",
        ),
        (
            on("User", "rel", "things").then("id"),
            "not one object, to go on from",
        ),
    ] {
        let a = || RemoteSchema::new("a", &here.url).remote_relationship(relationship.clone());
        let plugin = RemoteSchemas::new([a(), b(&there)]).unwrap();
        let refused = plugin.load().await.err().unwrap();
        assert!(
            matches!(&refused, RemoteSchemaError::Relationship { remote, .. } if remote == "a"),
            "{refused}"
        );
        let refused = refused.to_string();
        assert!(
            refused.contains(said) && refused.contains(&relationship.label()),
            "{said}: {refused}"
        );
        assert!(!refused.contains("SECRET"), "{refused}");

        // Without it, where the one it is given to may be away.
        let gateway = Gateway::with([a().start_without_it(), b(&there)]).await;
        let answer = gateway.ask(r#"{ user(id: "1") { rel { id } } }"#).await;
        assert!(answer["refused"].is_string(), "{answer}");
        let answer = gateway.ask(r#"{ user(id: "1") { name } }"#).await;
        assert_eq!(answer, json!({"data": {"user": {"name": "user 1"}}}));
    }
}

/// The field comes with the remote it leads to.
#[tokio::test]
async fn it_is_not_there_while_the_other_remote_is_away() {
    let here = stub::start().await;
    let answer = json!({ "data": a_list_of_items() }).to_string();
    let url = stub::scripted(vec![(503, vec![], String::new()), (200, vec![], answer)]).await;
    let on = |name: &str, field: &str| RemoteToRemoteRelationship::new("User", name, "late", field);
    let plugin = RemoteSchemas::new([
        RemoteSchema::new("a", &here.url)
            .remote_relationship(on("owned", "items"))
            // Does not fit, which cannot be known before.
            .remote_relationship(on("lost", "nothing")),
        RemoteSchema::new("late", url).start_without_it(),
    ])
    .unwrap();
    plugin.load().await.unwrap();
    let mut gateway = Gateway::build(&plugin, PERMISSIONS).unwrap();
    let has = |gateway: &Gateway, name: &str| gateway.state.schema.sdl().contains(name);
    assert!(!has(&gateway, "owned"));

    let wait = Duration::from_millis(10);
    RemoteSchemas::retry(plugin.remotes(), (wait, wait)).await;
    gateway.state.rebuild().unwrap();
    assert!(has(&gateway, "owned"));
    assert!(!has(&gateway, "lost"));
}

#[tokio::test]
async fn one_read_from_hasura_metadata_is_served() {
    let (here, there) = two().await;
    let metadata = json!({"version": 3, "sources": [], "remote_schemas": [
        {"name": "a", "definition": {"url": here.url}, "remote_relationships": [
            {"type_name": "User", "relationships": [{"name": "peer", "definition": {
                "to_remote_schema": {"remote_schema": "b", "lhs_fields": ["rank"],
                    "remote_field": {"again": {"arguments": {}, "field":
                        {"user": {"arguments": {"id": "$rank"}}}}}}}}]}]},
        {"name": "b", "definition": {"url": there.url, "customization": {
            "root_fields_namespace": "b", "type_names": {"prefix": "B_"}}}}
    ]});
    let read = RemoteSchema::from_hasura_metadata(&metadata).unwrap();
    assert_eq!(read.ignored, []);
    let gateway = Gateway::with(read.remotes).await;
    assert_eq!(
        gateway
            .ask(r#"{ user(id: "1") { peer { __typename id } } }"#)
            .await,
        json!({"data": {"user": {"peer": {"__typename": "B_User", "id": "7"}}}})
    );
}
