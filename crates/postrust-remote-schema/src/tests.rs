//! The whole path without a database: a remote on a port of its own, a schema
//! built as the server builds it, and operations prepared, executed and
//! answered as the server does. `tests/server.rs` has what needs the server
//! itself.

mod joined;
mod relationships;
mod remotes;
#[path = "../tests/stub/mod.rs"]
mod stub;

use crate::config::{ConfigError, RemoteSchema};
use crate::introspection::Model;
use crate::plugin::{RemoteSchemaError, RemoteSchemas};
use postrust_core::SchemaCache;
use postrust_server::graphql::async_graphql::{Request, Variables};
use postrust_server::graphql::context::GraphQLContext;
use postrust_server::graphql::handler::GraphQLState;
use postrust_server::graphql::hasura;
use postrust_server::graphql::names::NameOverrides;
use postrust_server::graphql::schema::SchemaConfig;
use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

const ADMIN: Option<&str> = Some("admin");

/// `reader` may read `users`; `other` may too, and is given no remote.
const PERMISSIONS: &str = r#"{"tables": {"public.users": {"permissions": {
    "reader": {"select": {"columns": "*", "filter": {}}},
    "other": {"select": {"columns": "*", "filter": {}}}}}}}"#;

struct Gateway {
    state: GraphQLState,
}

/// One table, `users`, as the server reflects it.
fn cache() -> SchemaCache {
    serde_json::from_value(json!({
        "tables": [[{"schema": "public", "name": "users"}, {
            "schema": "public", "name": "users", "description": null, "is_view": false,
            "insertable": true, "updatable": true, "deletable": true, "pk_cols": ["id"],
            "columns": {"id": {
                "name": "id", "description": null, "nullable": false, "data_type": "integer",
                "nominal_type": "int4", "max_len": null, "default": null, "enum_values": [],
                "is_pk": true, "position": 1
            }}
        }]],
        "relationships": [], "routines": [], "timezones": [], "pg_version": 160000,
        "media_handlers": [], "representations": []
    }))
    .unwrap()
}

impl Gateway {
    fn build(plugin: &RemoteSchemas, permissions: &str) -> Result<Self, String> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://nobody@127.0.0.1:1/nowhere")
            .unwrap();
        let mut config = SchemaConfig::default();
        config.names = NameOverrides::parse(permissions).unwrap();
        config.extensions.push(plugin.extension());
        let state = GraphQLState::new(pool, cache().into(), config).map_err(|e| e.to_string())?;
        Ok(Gateway { state })
    }

    /// With these remotes, on a server with a permission document.
    async fn with(remotes: impl IntoIterator<Item = RemoteSchema>) -> Self {
        let plugin = RemoteSchemas::new(remotes).unwrap();
        plugin.load().await.unwrap();
        Self::build(&plugin, PERMISSIONS).unwrap()
    }

    async fn ask_as(&self, role: Option<&str>, query: &str, variables: Value) -> Value {
        self.ask_with(role, &[], query, variables).await
    }

    /// `session` by the names the server keeps: `user_id`.
    async fn ask_with(
        &self,
        role: Option<&str>,
        session: &[(&str, &str)],
        query: &str,
        variables: Value,
    ) -> Value {
        self.ask_from(role, session, &[], query, variables).await
    }

    /// `client` are the headers of the client's request.
    async fn ask_from(
        &self,
        role: Option<&str>,
        session: &[(&str, &str)],
        client: &[(&str, &str)],
        query: &str,
        variables: Value,
    ) -> Value {
        let owned = |(name, value): &(&str, &str)| (name.to_string(), value.to_string());
        let schema = self.state.schema_for(role, false).expect("a schema");
        let request = Request::new(query).variables(
            // As the server reads them: out of the text of a request.
            serde_json::from_str::<Variables>(&variables.to_string()).unwrap(),
        );
        let request = match hasura::prepare(Some(schema), request, None) {
            Ok(request) => request,
            Err((_, errors)) => return json!({"refused": errors[0].message}),
        };
        let auth = serde_json::from_value::<Value>(json!({})).map(|_| postrust_auth::AuthResult {
            role: "authenticator".to_string(),
            claims: Default::default(),
        });
        let context = GraphQLContext::new(
            self.state.pool.clone(),
            postrust_core::schema_cache::SchemaCacheRef::from_static(cache()),
            auth.unwrap(),
        )
        .with_identity(role.map(str::to_string), false)
        .with_session(session.iter().map(owned).collect())
        .with_client_headers(Arc::new(client.iter().map(owned).collect()));
        hasura::envelope(schema.execute(request.data(context)).await)
    }

    async fn ask(&self, query: &str) -> Value {
        self.ask_as(ADMIN, query, json!({})).await
    }
}

fn message(answer: &Value) -> &str {
    answer["errors"][0]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("no error in {answer}"))
}

// ---------------------------------------------------------------- forwarding

#[tokio::test]
async fn arguments_aliases_and_nested_objects_are_forwarded() {
    let remote = stub::start().await;
    let gateway = Gateway::with([RemoteSchema::new("stub", &remote.url)]).await;
    let answer = gateway
        .ask(
            r#"{ me: user(id: "1") { n: name favorite
                   friend(id: "2") { id friend { id } }
                   friends { id name } } }"#,
        )
        .await;
    assert_eq!(
        answer,
        json!({"data": {"me": {
            "n": "user 1", "favorite": "RED",
            "friend": {"id": "2", "friend": {"id": "9"}},
            "friends": [{"id": "7", "name": "user 7"}, {"id": "8", "name": "user 8"}]
        }}})
    );
    assert_eq!(remote.received().len(), 1, "one request for one root field");
}

/// Beside another root field, each is asked for on its own, with only what is
/// its.
#[tokio::test]
async fn only_what_is_under_the_field_is_sent() {
    let remote = stub::start().await;
    let gateway = Gateway::with([RemoteSchema::new("stub", &remote.url)]).await;
    let answer = gateway
        .ask_as(
            ADMIN,
            "query Both($a: ID!, $b: String) {
               __typename one: user(id: $a) { ...F } two: echo(text: $b) }
             fragment F on User { id }",
            json!({"a": "4", "b": "secret of the other"}),
        )
        .await;
    assert_eq!(answer["data"]["one"], json!({"id": "4"}), "{answer}");
    assert_eq!(
        answer["data"]["two"],
        json!({"text": "secret of the other"})
    );
    let received = remote.received();
    let one = received
        .iter()
        .find(|request| request.query().contains("user"))
        .unwrap();
    assert_eq!(one.body["variables"], json!({"a": "4"}));
    assert!(!one.query().contains("echo"), "{}", one.query());
    let two = received
        .iter()
        .find(|request| request.query().contains("echo"))
        .unwrap();
    assert!(!two.query().contains("fragment"), "{}", two.query());
}

#[tokio::test]
async fn input_objects_enums_lists_and_strings_arrive_as_written() {
    let remote = stub::start().await;
    let gateway = Gateway::with([RemoteSchema::new("stub", &remote.url)]).await;
    let answer = gateway
        .ask(
            r#"{ echo(color: GREEN, number: 1.50,
                      point: {x: 1, y: -2.5, color: RED, next: {x: 2, label: null}},
                      points: [{x: 3}, {x: 4}],
                      text: "a \"quote\", \\ } { a\nline, \u0007 and é") }"#,
        )
        .await;
    // `label: null` is refused by the remote, for its type is non-null.
    assert!(answer["errors"].is_array() || answer["refused"].is_string());

    let answer = gateway
        .ask(
            r#"{ echo(color: GREEN, number: 1.50,
                      point: {x: 1, y: -2.5, color: RED, next: {x: 2, label: "l"}},
                      points: [{x: 3}, {x: 4}],
                      text: "a \"quote\", \\ } { a\nline, \u0007 and é") }"#,
        )
        .await;
    let echo = &answer["data"]["echo"];
    assert_eq!(echo["color"], "GREEN", "{answer}");
    assert_eq!(
        echo["point"],
        json!({"x": 1, "y": -2.5, "color": "RED", "next": {"x": 2, "label": "l"}})
    );
    assert_eq!(echo["points"], json!([{"x": 3}, {"x": 4}]));
    assert_eq!(echo["text"], "a \"quote\", \\ } { a\nline, \u{7} and é");
}

#[tokio::test]
async fn variables_go_along_with_their_types_values_and_defaults() {
    let remote = stub::start().await;
    let gateway = Gateway::with([RemoteSchema::new("stub", &remote.url).type_prefix("S_")]).await;
    // Out of text: the macro would make it 1.5.
    let digits: Value = serde_json::from_str("1.50").unwrap();
    let answer = gateway
        .ask_as(
            ADMIN,
            r#"query ($p: S_PointInput, $c: S_Color = GREEN, $n: Float, $absent: String,
                      $x: Int!, $ps: [S_PointInput!], $j: S_Json) {
                 echo(point: $p, color: $c, number: $n, any: $j, text: $absent, points: $ps)
                 b: echo(point: {x: $x, color: $c}) }"#,
            json!({"p": {"x": 1, "color": "RED"}, "n": 12, "x": 5, "ps": [{"x": 6}],
                   "j": {"a": [digits]}}),
        )
        .await;
    assert_eq!(
        answer["data"]["echo"]["point"],
        json!({"x": 1, "color": "RED"}),
        "{answer}"
    );
    assert_eq!(answer["data"]["echo"]["color"], "GREEN");
    assert_eq!(
        answer["data"]["b"],
        json!({"point": {"x": 5, "color": "GREEN"}})
    );

    let received = remote.received();
    let first = received
        .iter()
        .find(|request| request.query().contains("$ps"))
        .unwrap();
    for part in ["$p: PointInput", "$c: Color = GREEN", "$ps: [PointInput!]"] {
        assert!(first.query().contains(part), "{part}: {}", first.query());
    }
    // A fraction is a number again with the digits it had, and what was not
    // given is not there.
    assert_eq!(
        first.body["variables"],
        json!({"p": {"x": 1, "color": "RED"}, "n": 12, "ps": [{"x": 6}],
               "j": {"a": [digits]}})
    );
}

#[tokio::test]
async fn fragments_interfaces_and_unions_are_forwarded() {
    let remote = stub::start().await;
    let gateway = Gateway::with([RemoteSchema::new("stub", &remote.url).type_suffix("_s")]).await;
    let answer = gateway
        .ask(
            r#"query { things { __typename ... on User_s { ...Named } ... on Pet_s { sound }
                                ... on Node_s { id } }
                       node(id: "p1") { id ...Animal t: __typename }
                       user(id: "3") { ... { id } ...Named } }
               fragment Named on User_s { name friend { ...Leaf } }
               fragment Leaf on User_s { __typename id }
               fragment Animal on Pet_s { sound }"#,
        )
        .await;
    let friend = json!({"__typename": "User_s", "id": "9"});
    assert_eq!(
        answer,
        json!({"data": {
            "things": [
                {"__typename": "User_s", "name": "user 1", "friend": friend, "id": "1"},
                {"__typename": "Pet_s", "sound": "woof", "id": "p1"}
            ],
            "node": {"id": "p1", "sound": "woof", "t": "Pet_s"},
            "user": {"id": "3", "name": "user 3", "friend": friend}
        }})
    );
}

/// async-graphql would leave the fields out of the answer without a word.
#[tokio::test]
async fn a_fragment_on_a_union_is_refused_rather_than_left_out() {
    let remote = stub::start().await;
    let gateway = Gateway::with([RemoteSchema::new("stub", &remote.url)]).await;
    let answer = gateway
        .ask("{ things { ...T } } fragment T on Thing { ... on Pet { sound } }")
        .await;
    assert!(message(&answer).contains("union Thing"), "{answer}");
    assert!(remote.received().is_empty());
}

#[tokio::test]
async fn include_and_skip_are_applied_before_anything_is_sent() {
    let remote = stub::start().await;
    let gateway = Gateway::with([RemoteSchema::new("stub", &remote.url)]).await;
    let answer = gateway
        .ask_as(
            ADMIN,
            r#"query ($no: Boolean!) {
                 user(id: "1") { id name @include(if: $no) friend { id @include(if: $no) }
                                 ...F @skip(if: true) }
                 numbers @include(if: $no) }
               fragment F on User { favorite }"#,
            json!({"no": false}),
        )
        .await;
    assert_eq!(answer, json!({"data": {"user": {"id": "1", "friend": {}}}}));
    let received = remote.received();
    assert_eq!(received.len(), 1);
    for gone in ["name ", "favorite", "@", "$no"] {
        assert!(
            !received[0]
                .query()
                .replace("__typename ", "")
                .contains(gone),
            "{gone}: {}",
            received[0].query()
        );
    }
}

#[tokio::test]
async fn nulls_come_back_as_nulls() {
    let remote = stub::start().await;
    let gateway = Gateway::with([RemoteSchema::new("stub", &remote.url)]).await;
    assert_eq!(
        gateway.ask(r#"{ user(id: "0") { id } numbers }"#).await,
        json!({"data": {"user": null, "numbers": [1, null, 3]}})
    );
}

// ----------------------------------------------------------------- mutations

#[tokio::test]
async fn a_mutation_goes_to_the_remotes_mutation_root_once() {
    let remote = stub::start().await;
    let gateway = Gateway::with([RemoteSchema::new("stub", &remote.url)]).await;
    let answer = gateway
        .ask_as(
            ADMIN,
            r#"mutation ($name: String!) { rename(id: "1", name: $name) { id name } }"#,
            json!({"name": "new"}),
        )
        .await;
    assert_eq!(
        answer,
        json!({"data": {"rename": {"id": "1", "name": "new"}}})
    );
    assert!(remote.received()[0].query().starts_with("mutation"));
    assert_eq!(remote.renamed.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_mutation_selected_twice_is_refused_before_it_runs() {
    let remote = stub::start().await;
    let gateway = Gateway::with([RemoteSchema::new("stub", &remote.url)]).await;
    let answer = gateway
        .ask(
            r#"mutation { rename(id: "1", name: "a") { id } ...Again }
               fragment Again on mutation_root { rename(id: "1", name: "a") { name } }"#,
        )
        .await;
    assert!(message(&answer).contains("more than once"), "{answer}");
    assert_eq!(remote.renamed.load(Ordering::SeqCst), 0);
}

// ------------------------------------------------------------- customization

#[tokio::test]
async fn a_namespace_holds_the_root_fields_and_names_the_root_types() {
    let remote = stub::start().await;
    let gateway = Gateway::with([RemoteSchema::new("stub", &remote.url)
        .namespace("up")
        .type_prefix("Up_")])
    .await;
    let answer = gateway
        .ask(
            r#"{ up { __typename a: user(id: "1") { __typename id } ...More } }
               fragment More on upUpstream { b: user(id: "2") { id } things { __typename } }"#,
        )
        .await;
    assert_eq!(
        answer,
        json!({"data": {"up": {
            "__typename": "upUpstream",
            "a": {"__typename": "Up_User", "id": "1"},
            "b": {"id": "2"},
            "things": [{"__typename": "Up_User"}, {"__typename": "Up_Pet"}]
        }}})
    );
    assert_eq!(
        remote.received().len(),
        1,
        "the namespace is one root field"
    );

    let answer = gateway
        .ask(r#"mutation { up { __typename rename(id: "1", name: "n") { name } } }"#)
        .await;
    assert_eq!(
        answer,
        json!({"data": {"up": {"__typename": "upUpstreamMutation", "rename": {"name": "n"}}}})
    );
    // Not on the root itself.
    let answer = gateway.ask(r#"{ user(id: "1") { id } }"#).await;
    assert!(answer["refused"].is_string(), "{answer}");
}

// -------------------------------------------------------------------- access

#[tokio::test]
async fn only_a_listed_role_and_an_administrator_have_the_fields() {
    let remote = stub::start().await;
    let gateway = Gateway::with([RemoteSchema::new("stub", &remote.url).roles(["reader"])]).await;
    let query = r#"{ user(id: "1") { id } }"#;
    let data = json!({"data": {"user": {"id": "1"}}});
    assert_eq!(gateway.ask_as(ADMIN, query, json!({})).await, data);
    assert_eq!(gateway.ask_as(Some("reader"), query, json!({})).await, data);
    remote.received();

    for role in [Some("other"), Some("nobody named"), None] {
        let answer = gateway.ask_as(role, query, json!({})).await;
        assert!(answer["refused"].is_string(), "{role:?}: {answer}");
        let sdl = gateway.state.schema_for(role, false).unwrap().sdl();
        assert!(!sdl.contains("PointInput"), "{role:?}: {sdl}");
    }
    assert!(remote.received().is_empty());
}

#[tokio::test]
async fn by_default_only_an_administrator_has_them() {
    let remote = stub::start().await;
    let gateway = Gateway::with([RemoteSchema::new("stub", &remote.url)]).await;
    let sdl = |role| gateway.state.schema_for(role, false).unwrap().sdl();
    assert!(sdl(ADMIN).contains("PointInput"));
    assert!(!sdl(Some("reader")).contains("PointInput"));
}

/// With no permission document the administrator's schema answers everyone, so
/// it is the resolver that has to refuse.
#[tokio::test]
async fn without_a_permission_document_a_stranger_is_refused_unless_it_is_public() {
    let remote = stub::start().await;
    let build = |config: RemoteSchema| async move {
        let plugin = RemoteSchemas::new([config]).unwrap();
        plugin.load().await.unwrap();
        Gateway::build(&plugin, "{}").unwrap()
    };
    let query = r#"{ user(id: "1") { id } }"#;
    let data = json!({"data": {"user": {"id": "1"}}});

    let gateway = build(RemoteSchema::new("stub", &remote.url).roles(["reader"])).await;
    remote.received();
    for role in [None, Some("other")] {
        let answer = gateway.ask_as(role, query, json!({})).await;
        assert!(
            message(&answer).contains("not open to this role"),
            "{answer}"
        );
        assert_eq!(answer["errors"][0]["extensions"]["code"], "access-denied");
        let mutation = r#"mutation { rename(id: "1", name: "a") { id } }"#;
        let answer = gateway.ask_as(role, mutation, json!({})).await;
        assert!(
            message(&answer).contains("not open to this role"),
            "{answer}"
        );
    }
    assert!(remote.received().is_empty(), "refused before it was sent");
    for role in [ADMIN, Some("reader")] {
        assert_eq!(gateway.ask_as(role, query, json!({})).await, data);
    }

    let public = build(RemoteSchema::new("stub", &remote.url).public()).await;
    assert_eq!(public.ask_as(None, query, json!({})).await, data);
}

// ------------------------------------------------------- part of it for a role

/// `reader` may look up a user and see its name.
const READER: &str = r#"
    schema { query: Upstream }
    type Upstream {
        user(id: ID!): User
        echo(point: PointInput, color: Color): Json
    }
    type User { id: ID! name: String favorite: Color }
    enum Color { GREEN }
    input PointInput { x: Int!, label: String! = "none", color: Color }
    scalar Json
    scalar Int
"#;

/// `other` may rename, and see pets.
const OTHER: &str = r#"
    schema { query: Upstream mutation: UpstreamMutation }
    type Upstream { things: [Thing!]! node(id: ID!): Node }
    type UpstreamMutation { rename(id: ID!, name: String!): User }
    union Thing = User | Pet
    interface Node { id: ID! }
    type User implements Node { id: ID! }
    type Pet implements Node { id: ID! sound: String }
"#;

fn parts(url: &str) -> RemoteSchema {
    RemoteSchema::new("stub", url)
        .role_schema("reader", READER)
        .role_schema("other", OTHER)
}

#[tokio::test]
async fn each_role_can_call_its_part_and_an_administrator_everything() {
    let remote = stub::start().await;
    let gateway = Gateway::with([parts(&remote.url)]).await;
    let user = r#"{ user(id: "1") { id name } }"#;
    let things = r#"{ things { __typename ... on Pet { sound } ... on User { id } } }"#;
    let rename = r#"mutation { rename(id: "1", name: "n") { id } }"#;
    let user_is = json!({"data": {"user": {"id": "1", "name": "user 1"}}});
    let things_are = json!({"data": {"things": [
        {"__typename": "User", "id": "1"}, {"__typename": "Pet", "sound": "woof"}]}});
    let renamed = json!({"data": {"rename": {"id": "1"}}});

    for (role, query, data) in [
        (Some("reader"), user, &user_is),
        (Some("other"), things, &things_are),
        (Some("other"), rename, &renamed),
        (ADMIN, user, &user_is),
        (ADMIN, things, &things_are),
        (ADMIN, rename, &renamed),
    ] {
        let answer = gateway.ask_as(role, query, json!({})).await;
        assert_eq!(answer, *data, "{role:?}: {query}");
        assert_eq!(remote.received().len(), 1);
    }
    let everything = gateway
        .ask(r#"{ user(id: "1") { friend { id } friends { id } } numbers }"#)
        .await;
    assert!(everything["data"]["numbers"].is_array(), "{everything}");
    remote.received();

    // The other's part, and what neither has: a root field, a field, an
    // argument, an enum value and an input field.
    for (role, query) in [
        ("reader", things),
        ("reader", rename),
        ("reader", "{ numbers }"),
        ("reader", r#"{ user(id: "1") { friend { id } } }"#),
        ("reader", r#"{ echo(text: "a") }"#),
        ("reader", "{ echo(color: RED) }"),
        ("reader", "{ echo(point: {x: 1, y: 2.5}) }"),
        ("other", user),
        ("other", "{ things { ... on User { name } } }"),
        ("other", r#"{ node(id: "1") { ... on User { name } } }"#),
        (
            "other",
            r#"mutation { rename(id: "1", name: "n") { name } }"#,
        ),
        ("nobody named", user),
    ] {
        let answer = gateway.ask_as(Some(role), query, json!({})).await;
        assert!(
            answer["refused"].is_string() || answer["errors"].is_array(),
            "{role}: {query}: {answer}"
        );
        assert!(answer.get("data").is_none(), "{role}: {query}: {answer}");
        assert!(remote.received().is_empty(), "{role}: {query} was sent");
    }
    assert_eq!(remote.renamed.load(Ordering::SeqCst), 2);
}

/// Refused as fields that do not exist, so that nothing says they do.
#[tokio::test]
async fn what_is_not_in_a_part_is_not_in_the_roles_schema() {
    let remote = stub::start().await;
    let gateway = Gateway::with([parts(&remote.url)]).await;
    let sdl = |role| gateway.state.schema_for(role, false).unwrap().sdl();
    let reader = sdl(Some("reader"));
    for gone in [
        "friend", "numbers", "RED", "y: Float", "Thing", "Node", "rename", "text",
    ] {
        assert!(sdl(ADMIN).contains(gone), "{gone}");
        assert!(!reader.contains(gone), "{gone}: {reader}");
    }
    let answer = gateway
        .ask_as(Some("reader"), "{ numbers }", json!({}))
        .await;
    let refused = answer["refused"].as_str().unwrap();
    assert!(refused.contains("'numbers' not found"), "{refused}");
}

/// async-graphql does not look into an argument with a variable in it that
/// was not given, and a variable's value is not in the query at all.
#[tokio::test]
async fn a_variable_does_not_get_a_name_past_the_part() {
    let remote = stub::start().await;
    let gateway = Gateway::with([parts(&remote.url)]).await;
    for (query, variables) in [
        (
            "query ($c: Color) { echo(point: {x: 1, y: 2.5, color: $c}) }",
            json!({}),
        ),
        (
            "query ($p: PointInput) { echo(point: $p) }",
            json!({"p": {"x": 1, "y": 2.5}}),
        ),
        (
            "query ($p: PointInput = {x: 1, y: 2.5}) { echo(point: $p) }",
            json!({}),
        ),
        ("query ($c: Color) { echo(color: $c) }", json!({"c": "RED"})),
        (
            "query ($c: Color = RED) { echo(point: {x: 1, color: $c}) }",
            json!({}),
        ),
        (
            "query ($c: Json) { echo(point: {x: 1, color: $c}) }",
            json!({"c": "RED"}),
        ),
        (
            "query ($c: String) { echo(color: $c) }",
            json!({"c": "RED"}),
        ),
    ] {
        let answer = gateway.ask_as(Some("reader"), query, variables).await;
        assert!(answer.get("data").is_none(), "{query}: {answer}");
        assert!(remote.received().is_empty(), "{query} was sent");
    }
    let query = "query ($p: PointInput, $c: Color) { echo(point: $p, color: $c) }";
    let given = json!({"p": {"x": 1, "color": "GREEN"}, "c": "GREEN"});
    let answer = gateway.ask_as(Some("reader"), query, given).await;
    assert_eq!(answer["data"]["echo"]["color"], "GREEN", "{answer}");
}

/// Without the validation in front of it, which refuses the same: what is
/// written for the remote does not depend on that having run.
#[test]
fn a_query_outside_the_part_is_not_written_even_unvalidated() {
    use crate::document::{outgoing, Operation};
    use postrust_server::graphql::async_graphql::parser::{parse_query, types::Selection};

    let mut echo = field("echo", named("SCALAR", "ID"));
    echo["args"] = json!([{"name": "point", "type": named("INPUT_OBJECT", "P")},
                          {"name": "color", "type": named("ENUM", "C")},
                          {"name": "by", "type": named("SCALAR", "ID")},
                          {"name": "hidden", "type": named("SCALAR", "ID")}]);
    let types = introspected(json!([
        object("Q", json!([echo, field("other", named("SCALAR", "ID"))])),
        {"kind": "INPUT_OBJECT", "name": "P", "inputFields": [
            {"name": "x", "type": named("SCALAR", "ID")},
            {"name": "y", "type": named("SCALAR", "ID")},
            {"name": "c", "type": named("ENUM", "C")}]},
        {"kind": "ENUM", "name": "C", "enumValues": [{"name": "RED"}, {"name": "GREEN"}]},
    ]));
    let whole = Model::read(types, &RemoteSchema::new("m", "")).unwrap();
    let sdl = "schema { query: Q } input P { x: ID c: C } enum C { GREEN }
               type Q { echo(point: P, color: C, by: ID @preset(value: \"me\")): ID }";
    let part = crate::subset::part(&whole, "reader", sdl, false).unwrap();

    let write = |query: &str, variables: Value| {
        let document = parse_query(query).unwrap();
        let operation = &document.operations.iter().next().unwrap().1.node;
        let Selection::Field(field) = &operation.selection_set.node.items[0].node else {
            panic!("{query}")
        };
        let given = Operation {
            ty: operation.ty,
            fragments: &document.fragments,
            definitions: &operation.variable_definitions,
            variables: &serde_json::from_value(variables).unwrap(),
            session: json!({}),
        };
        outgoing(&part, &given, &field.node, false).map(|outgoing| outgoing.query)
    };
    for (query, variables, said) in [
        ("{ other }", json!({}), "no field \"other\""),
        ("{ echo(hidden: 1) }", json!({}), "no argument \"hidden\""),
        ("{ echo(by: 1) }", json!({}), "no argument \"by\""),
        ("{ echo(color: RED) }", json!({}), "no value \"RED\""),
        (
            "query ($c: C) { echo(point: {y: 1, c: $c}) }",
            json!({}),
            "no field \"y\"",
        ),
        (
            "query ($p: P) { echo(point: $p) }",
            json!({"p": {"y": 1}}),
            "no field \"y\"",
        ),
        (
            "query ($p: P = {y: 1}) { echo(point: $p) }",
            json!({}),
            "no field \"y\"",
        ),
        (
            "query ($c: C) { echo(color: $c) }",
            json!({"c": "RED"}),
            "no value \"RED\"",
        ),
        (
            "query ($c: ID) { echo(color: $c) }",
            json!({"c": "RED"}),
            "not declared as C",
        ),
        (
            "query ($c: ID) { echo(point: {c: $c}) }",
            json!({"c": "RED"}),
            "not declared as C",
        ),
        ("{ echo(point: [{x: 1}]) }", json!({}), "is not one"),
    ] {
        let refused = write(query, variables).unwrap_err();
        assert!(refused.contains(said), "{query}: {refused}");
    }
    let sent = write("{ echo(point: {x: 1, c: GREEN}) }", json!({})).unwrap();
    assert!(sent.contains("by: \"me\""), "{sent}");
}

/// The remote gives RED, which the role's `Color` does not have.
#[tokio::test]
async fn an_answer_outside_the_part_is_an_error_that_does_not_repeat_it() {
    let remote = stub::start().await;
    let gateway = Gateway::with([RemoteSchema::new("stub", &remote.url)
        .role_schema("reader", READER)
        .role_schema(
            "other",
            "schema { query: Upstream } type Upstream { things: [Thing!]! }
             union Thing = Pet type Pet { id: ID! }",
        )])
    .await;
    for (role, query, said) in [
        (
            "reader",
            r#"{ user(id: "1") { favorite } }"#,
            "a value its enum does not have",
        ),
        ("other", "{ things { __typename } }", "does not allow there"),
    ] {
        let answer = gateway.ask_as(Some(role), query, json!({})).await;
        assert!(message(&answer).contains(said), "{answer}");
        assert!(answer.get("data").is_none());
        assert!(!answer.to_string().contains("RED") && !answer.to_string().contains("User"));
    }
}

#[tokio::test]
async fn a_part_is_written_in_the_remotes_names_and_served_in_ours() {
    let remote = stub::start().await;
    let gateway = Gateway::with([parts(&remote.url)
        .namespace("up")
        .type_prefix("P_")
        .type_suffix("_s")])
    .await;
    let answer = gateway
        .ask_as(
            Some("reader"),
            r#"query ($p: P_PointInput_s) {
                 up { __typename user(id: "1") { ...F } echo(point: $p) } }
               fragment F on P_User_s { __typename name }"#,
            json!({"p": {"x": 1}}),
        )
        .await;
    assert_eq!(
        answer,
        json!({"data": {"up": {"__typename": "upUpstream",
            "user": {"__typename": "P_User_s", "name": "user 1"},
            "echo": {"point": {"x": 1}}}}})
    );
    assert!(remote.received()[0].query().contains("fragment F on User"));
    for query in [
        "{ up { numbers } }",
        r#"mutation { up { rename(id: "1", name: "n") { id } } }"#,
    ] {
        let answer = gateway.ask_as(Some("reader"), query, json!({})).await;
        assert!(answer["refused"].is_string(), "{query}: {answer}");
    }
    let answer = gateway
        .ask_as(
            Some("other"),
            r#"mutation { up { rename(id: "1", name: "n") { id } } }"#,
            json!({}),
        )
        .await;
    assert_eq!(answer, json!({"data": {"up": {"rename": {"id": "1"}}}}));
}

/// `public` and a list of roles do not widen it.
#[tokio::test]
async fn a_public_remote_is_still_a_part_for_a_role_that_has_one() {
    let remote = stub::start().await;
    let config = || {
        RemoteSchema::new("stub", &remote.url)
            .role_schema("reader", READER)
            .public()
    };
    let gateway = Gateway::with([config()]).await;
    let numbers = json!({"data": {"numbers": [1, null, 3]}});
    assert_eq!(
        gateway
            .ask_as(Some("other"), "{ numbers }", json!({}))
            .await,
        numbers
    );
    let answer = gateway
        .ask_as(Some("reader"), "{ numbers }", json!({}))
        .await;
    assert!(answer["refused"].is_string(), "{answer}");
    remote.received();

    // With no permission document the schema is the whole, and the role was
    // not given that.
    let plugin = RemoteSchemas::new([config()]).unwrap();
    plugin.load().await.unwrap();
    let gateway = Gateway::build(&plugin, "{}").unwrap();
    for query in ["{ numbers }", r#"{ user(id: "1") { id } }"#] {
        let answer = gateway.ask_as(Some("reader"), query, json!({})).await;
        assert!(message(&answer).contains("permission document"), "{answer}");
        assert_eq!(answer["errors"][0]["extensions"]["code"], "access-denied");
    }
    assert!(remote.received().is_empty());
    for role in [ADMIN, None] {
        assert_eq!(
            gateway.ask_as(role, "{ numbers }", json!({})).await,
            numbers
        );
    }
}

/// Why a schema for `reader` does not fit the stub.
async fn misfit(sdl: &str) -> String {
    let remote = stub::start().await;
    let plugin =
        RemoteSchemas::new([RemoteSchema::new("stub", &remote.url).role_schema("reader", sdl)])
            .unwrap_or_else(|e| panic!("{e}: {sdl}"));
    match plugin.load().await {
        Err(RemoteSchemaError::RoleSchema {
            remote,
            role,
            reason,
        }) => {
            assert_eq!((remote.as_str(), role.as_str()), ("stub", "reader"));
            reason
        }
        other => panic!("{other:?}: {sdl}"),
    }
}

#[tokio::test]
async fn a_part_that_is_not_part_of_the_remote_stops_the_start() {
    let on_user = |user: &str| {
        format!("schema {{ query: Upstream }} type Upstream {{ user(id: ID!): User }} {user}")
    };
    let on_echo = |args: &str, rest: &str| {
        format!(
            "schema {{ query: Upstream }} type Upstream {{ echo({args}): Json }} scalar Json {rest}"
        )
    };
    let color = "enum Color { RED }";
    for (sdl, said) in [
        // The roots.
        ("type User { id: ID! }".to_string(), "no query root, which is \"Upstream\""),
        ("type Query { a: Int }".to_string(), "no type \"Query\""),
        ("type Upstream { numbers: [Int] }".to_string(), "`schema { query: Upstream }`"),
        (
            "schema { query: User } type User { id: ID! }".to_string(),
            "not the remote's query root",
        ),
        ("schema { query: Upstream }".to_string(), "is not declared"),
        (
            "schema { query: Upstream mutation: User } type Upstream { numbers: [Int] }
             type User { id: ID! }".to_string(),
            "not the remote's mutation root",
        ),
        (
            "schema { query: Upstream subscription: User } type Upstream { numbers: [Int] }
             type User { id: ID! }".to_string(),
            "not the remote's subscription root",
        ),
        // Types.
        (on_user("type User { id: ID! } type Gone { id: ID! }"), "no type \"Gone\""),
        (on_user("input User { id: ID! }"), "another kind"),
        (on_user("type User { id: ID! } type User { id: ID! }"), "declared twice"),
        (on_user("type User { id: ID! } type Int { id: ID! }"), "built-in"),
        (on_user("type User"), "nothing in it"),
        (on_user(""), "\"User\", which is not declared"),
        // Fields.
        (on_user("type User { gone: ID! }"), "no field User.gone"),
        (on_user("type User { id: ID }"), "User.id is ID here and ID! in the remote"),
        (on_user("type User { name: String! }"), "User.name is String! here"),
        (on_user("type User { friends: [User]! }"), "User.friends"),
        (on_user("type User { id: ID! id: ID! }"), "declared twice"),
        // Arguments.
        (on_user("type User { friend(x: ID): User }"), "no input User.friend(x)"),
        (on_user("type User { friend(id: ID!): User }"), "User.friend(id) is ID! here"),
        (on_user("type User { friend(id: ID = 8): User }"), "not the remote's"),
        (
            "schema { query: Upstream } type Upstream { user: User } type User { id: ID! }"
                .to_string(),
            "Upstream.user(id) is non-null in the remote and is left out",
        ),
        // Inputs and enums.
        (on_echo("color: Color", "enum Color { BLUE }"), "no value \"BLUE\""),
        (on_echo("color: Color", "enum Color { RED RED }"), "declared twice"),
        (
            on_echo("point: PointInput", "input PointInput { x: Int! label: String! z: Int }"),
            "no input PointInput(z)",
        ),
        (
            on_echo("point: PointInput", "input PointInput { x: Int label: String! }"),
            "PointInput(x) is Int here",
        ),
        (
            on_echo("point: PointInput", "input PointInput { x: Int! }"),
            "PointInput(label) is non-null",
        ),
        // Interfaces and unions.
        (
            on_user("type User implements Thing { id: ID! } union Thing = User"),
            "not an interface of",
        ),
        (on_user("type User implements Node { id: ID! }"), "\"Node\", which is not declared"),
        (
            on_user("interface Node { id: ID! } type User implements Node { name: String }"),
            "User.id is left out",
        ),
        (
            format!(
                "schema {{ query: Upstream }} type Upstream {{ things: [Thing!]! echo(color: Color): Json }}
                 scalar Json union Thing = Color {color}"
            ),
            "not a member of",
        ),
    ] {
        let reason = misfit(&sdl).await;
        assert!(reason.contains(said), "{said}: {reason} for {sdl}");
    }
}

/// With `start_without_it` the role goes without, and never gets the whole.
#[tokio::test]
async fn a_part_that_does_not_fit_leaves_the_role_with_nothing() {
    let remote = stub::start().await;
    let gateway = Gateway::with([RemoteSchema::new("stub", &remote.url)
        .role_schema(
            "reader",
            "schema { query: Upstream } type Upstream { gone: Int }",
        )
        .role_schema("other", OTHER)
        .public()
        .start_without_it()])
    .await;
    let sdl = |role| gateway.state.schema_for(role, false).unwrap().sdl();
    assert!(!sdl(Some("reader")).contains("Upstream") && !sdl(Some("reader")).contains("numbers"));
    assert!(sdl(Some("other")).contains("rename"));
    remote.received();
    let answer = gateway
        .ask_as(Some("reader"), "{ numbers }", json!({}))
        .await;
    assert!(answer["refused"].is_string(), "{answer}");
    assert!(remote.received().is_empty());
    assert!(gateway.ask("{ numbers }").await["data"].is_object());
}

// ------------------------------------------------------------------- presets

/// The types of the arguments of `echo`, less the enum value GREEN.
const ECHOED: &str = r#"enum Color { RED } input PointInput {
    x: Int! y: Float label: String! = "none" color: Color next: PointInput }"#;

/// A stub whose `echo` is all `reader` has, with these arguments.
async fn echoing(args: &str) -> (stub::Remote, Gateway) {
    let remote = stub::start().await;
    let sdl = format!(
        r#"schema {{ query: Upstream }} scalar Json {ECHOED}
           type Upstream {{ echo({args}): Json }}"#
    );
    let config = RemoteSchema::new("stub", &remote.url).role_schema("reader", sdl);
    let gateway = Gateway::with([config]).await;
    (remote, gateway)
}

#[tokio::test]
async fn a_static_preset_is_sent_and_is_not_the_roles_to_give() {
    let (remote, gateway) = echoing(
        r#"text: String @preset(value: "a \"b\" ) {")
           color: Color @preset(value: RED)
           number: Float @preset(value: 1.5)
           points: [PointInput!] @preset(value: [{x: 1, label: "a", color: RED}, {x: 2, label: "b"}])
           any: Json"#,
    )
    .await;
    let sent = json!({
        "text": "a \"b\" ) {", "color": "RED", "number": 1.5,
        "points": [{"x": 1, "label": "a", "color": "RED"}, {"x": 2, "label": "b"}]
    });
    let answer = gateway.ask_as(Some("reader"), "{ echo }", json!({})).await;
    assert_eq!(answer, json!({"data": {"echo": sent}}));
    // Beside what the role does give, and in a fragment.
    let answer = gateway
        .ask_as(
            Some("reader"),
            "{ ...F } fragment F on query_root { echo(any: 4) }",
            json!({}),
        )
        .await;
    assert_eq!(answer["data"]["echo"]["any"], 4, "{answer}");
    assert_eq!(answer["data"]["echo"]["text"], sent["text"]);

    remote.received();
    let sdl = gateway.state.schema_for(Some("reader"), false).unwrap();
    assert!(sdl.sdl().contains("echo(any: Json): Json"), "{}", sdl.sdl());
    for query in [
        r#"{ echo(text: "mine") }"#,
        r#"{ echo(any: 1, color: RED) }"#,
        "{ echo(text: null) }",
    ] {
        let answer = gateway.ask_as(Some("reader"), query, json!({})).await;
        assert!(answer["refused"].is_string(), "{query}: {answer}");
    }
    assert!(remote.received().is_empty());
}

#[tokio::test]
async fn a_session_preset_is_the_callers_own_and_of_the_arguments_type() {
    let (_remote, gateway) = echoing(
        r#"text: String @preset(value: "X-Hasura-User-Id")
           color: Color @preset(value: "x-hasura-color")
           number: Float @preset(value: "x-hasura-number")
           any: Json @preset(value: "x-hasura-role")
           point: PointInput @preset(value: {x: "x-hasura-count", label: "x-hasura-user-id"})"#,
    )
    .await;
    let session = |id: &'static str, color: &'static str, count: &'static str| {
        [
            ("user_id", id),
            ("color", color),
            ("number", "2.5"),
            ("count", count),
        ]
    };
    // What would end the string and add an argument, if it were not escaped.
    let id = "7\", number: 1) { x \\";
    let answer = gateway
        .ask_with(
            Some("reader"),
            &session(id, "RED", "3"),
            "{ echo }",
            json!({}),
        )
        .await;
    assert_eq!(
        answer,
        json!({"data": {"echo": {"text": id, "color": "RED", "number": 2.5, "any": "reader",
                                 "point": {"x": 3, "label": id}}}})
    );
    for (color, count, said) in [
        ("BLUE) { x", "3", "x-hasura-color"),
        // The remote has it, and the role does not.
        ("GREEN", "3", "x-hasura-color"),
        ("RED", "3.5", "x-hasura-count"),
        ("RED", "99999999999", "x-hasura-count"),
        ("RED", "", "x-hasura-count"),
    ] {
        let answer = gateway
            .ask_with(
                Some("reader"),
                &session("7", color, count),
                "{ echo }",
                json!({}),
            )
            .await;
        assert!(message(&answer).contains(said), "{answer}");
        assert!(message(&answer).contains("not of the type"), "{answer}");
    }
}

#[tokio::test]
async fn a_session_variable_the_caller_does_not_have_refuses_the_request() {
    let remote = stub::start().await;
    let gateway = Gateway::with([RemoteSchema::new("stub", &remote.url).role_schema(
        "reader",
        r#"schema { query: Upstream }
           type Upstream { user(id: ID! @preset(value: "x-hasura-user-id")): User }
           type User { id: ID! friend(id: ID @preset(value: "x-hasura-friend")): User }"#,
    )])
    .await;
    // The second is nullable, and a null would have been taken.
    for (session, query, missing) in [
        (&[][..], "{ user { id } }", "x-hasura-user-id"),
        (
            &[("user_id", "4")][..],
            "{ user { friend { id } } }",
            "x-hasura-friend",
        ),
    ] {
        let answer = gateway
            .ask_with(Some("reader"), session, query, json!({}))
            .await;
        assert!(message(&answer).contains(missing), "{answer}");
        assert!(answer.get("data").is_none());
        assert!(remote.received().is_empty(), "{query} was sent");
    }
    let session = [("user_id", "4"), ("friend", "5")];
    assert_eq!(
        gateway
            .ask_with(
                Some("reader"),
                &session,
                "{ user { id friend { id } } }",
                json!({})
            )
            .await,
        json!({"data": {"user": {"id": "4", "friend": {"id": "5"}}}})
    );
}

#[tokio::test]
async fn a_static_preset_that_looks_like_a_session_variable_is_text() {
    let (_remote, gateway) =
        echoing(r#"text: String @preset(value: "x-hasura-user-id", static: true)"#).await;
    let answer = gateway
        .ask_with(Some("reader"), &[("user_id", "4")], "{ echo }", json!({}))
        .await;
    assert_eq!(answer["data"]["echo"]["text"], "x-hasura-user-id");
}

#[tokio::test]
async fn a_preset_of_the_wrong_type_does_not_fit() {
    for (args, said) in [
        (r#"number: Float @preset(value: "SECRET")"#, "type Float"),
        ("text: String @preset(value: 3)", "type String"),
        (r#"color: Color @preset(value: "RED")"#, "type Color"),
        ("color: Color @preset(value: BLUE)", "type Color"),
        ("color: Color @preset(value: GREEN)", "type Color"),
        ("point: PointInput @preset(value: 3)", "type PointInput"),
        ("point: PointInput @preset(value: {x: null})", "null is not"),
        (
            "point: PointInput @preset(value: {})",
            "needs the field \"x\"",
        ),
        (
            "point: PointInput @preset(value: {x: 1, z: 1})",
            "no field \"z\"",
        ),
        ("point: PointInput @preset(value: {x: 1.5})", "type Int"),
        (
            r#"points: [PointInput!] @preset(value: "x-hasura-points")"#,
            "cannot be a list",
        ),
        (
            r#"any: Json @preset(value: {a: "x-hasura-user-id"})"#,
            "type Json",
        ),
        (
            r#"gone: Json @preset(value: 1)"#,
            "no input Upstream.echo(gone)",
        ),
    ] {
        let sdl = format!(
            "schema {{ query: Upstream }} scalar Json {ECHOED}
             type Upstream {{ echo({args}): Json }}"
        );
        let reason = misfit(&sdl).await;
        assert!(reason.contains(said), "{said}: {reason}");
        assert!(!reason.contains("SECRET"), "{reason}");
    }
}

/// Hasura leaves the mutations out and GraphQL has them in, so it is asked
/// for. A preset is read by the types the role has.
#[test]
fn a_mutation_root_and_a_presets_type_have_to_be_declared() {
    let mut a = field("a", named("SCALAR", "ID"));
    a["args"] = json!([{"name": "c", "type": named("ENUM", "C")}]);
    let types = json!([
        object("Query", json!([a])),
        object("Mutation", json!([field("b", named("SCALAR", "ID"))])),
        {"kind": "ENUM", "name": "C", "enumValues": [{"name": "RED"}]},
    ]);
    let schema = json!({"__schema": {"queryType": {"name": "Query"},
        "mutationType": {"name": "Mutation"}, "types": types}});
    let whole = Model::read(schema, &RemoteSchema::new("m", "")).unwrap();
    let part = |sdl: &str| crate::subset::part(&whole, "reader", sdl, false);

    let both = "type Query { a: ID } type Mutation { b: ID }";
    let refused = part(both).unwrap_err();
    assert!(
        refused.contains("schema { mutation: Mutation }"),
        "{refused}"
    );
    let block = format!("schema {{ query: Query mutation: Mutation }} {both}");
    assert_eq!(part(&block).unwrap().mutation.as_deref(), Some("Mutation"));
    let without = part("schema { query: Query } type Query { a: ID }").unwrap();
    assert_eq!(without.mutation, None);

    let preset = "type Query { a(c: C @preset(value: RED)): ID }";
    let refused = part(preset).unwrap_err();
    assert!(refused.contains("type C is not declared"), "{refused}");
    part(&format!("{preset} enum C {{ RED }}")).unwrap();
}

/// What is wrong whatever the remote has is found before it is asked.
#[test]
fn a_role_schema_that_cannot_be_kept_to_is_refused_without_repeating_secrets() {
    let with = |sdl: &str| RemoteSchema::new("r", "http://localhost/").role_schema("user", sdl);
    let fine = "type Query { a(x: Int): Int }";
    for (config, said) in [
        (
            with(r#"type Query { a(x: ID @preset(value: "SECRET") }"#),
            "syntax error at line 1",
        ),
        (with(""), "not a GraphQL schema"),
        (with("schema { mutation: M }"), "no query root"),
        (
            with("schema { query: Q } schema { query: Q }"),
            "one schema block",
        ),
        (with("extend type Query { a: Int }"), "extend"),
        (
            with("type Query { a(x: Int @presets(value: 1)): Int }"),
            "@presets",
        ),
        (
            with("type Query { a: Int @preset(value: 1) }"),
            "nowhere else",
        ),
        (with("type Query { a: Int @auth }"), "@auth"),
        (with("type Query @key(fields: \"id\") { a: Int }"), "@key"),
        (
            with("input I { a: Int @preset(value: 1) }"),
            "I.a has @preset",
        ),
        (with("enum E { A @preset(value: 1) }"), "E.A has @preset"),
        (with("type Query { a(x: Int @preset): Int }"), "no value"),
        (
            with("type Query { a(x: Int @preset(val: 1)): Int }"),
            "\"val\"",
        ),
        (
            with(r#"type Query { a(x: Int @preset(value: 1, static: "SECRET")): Int }"#),
            "static",
        ),
        (
            with("type Query { a(x: Int @preset(value: 1) @preset(value: 2)): Int }"),
            "@preset twice",
        ),
        (with(fine).role_schema("user", fine), "given two"),
        (with(fine).roles(["user"]), "by `roles`"),
        (with(fine).role_schema("admin", fine), "administrator"),
        (with(fine).role_schema(" ", fine), "empty name"),
    ] {
        let shown = format!("{config:?}");
        assert!(!shown.contains("SECRET"), "{shown}");
        let refused = RemoteSchemas::new([config]).err().expect(said).to_string();
        assert!(refused.contains(said), "{said}: {refused}");
        assert!(!refused.contains("SECRET"), "{refused}");
    }
    RemoteSchemas::new([with(fine)]).unwrap();
}

/// An object's field can be asked for through its interface, so a preset on
/// one alone would keep nothing from anybody.
#[tokio::test]
async fn an_interface_does_not_get_around_a_preset() {
    let nn = |ty: Value| json!({"kind": "NON_NULL", "ofType": ty});
    let mut posts = field("posts", named("SCALAR", "Int"));
    posts["args"] = json!([{"name": "by", "type": named("SCALAR", "ID")}]);
    let types = json!([
        object("Query", json!([field("node", nn(named("INTERFACE", "Node")))])),
        {"kind": "INTERFACE", "name": "Node", "possibleTypes": [{"name": "A"}],
         "fields": [posts]},
        {"kind": "OBJECT", "name": "A", "interfaces": [{"name": "Node"}], "fields": [posts]},
    ]);
    let schema =
        json!({"data": {"__schema": {"queryType": {"name": "Query"}, "types": types}}}).to_string();
    let load = |interface: &'static str, object: &'static str| {
        let schema = schema.clone();
        async move {
            let url = stub::scripted(vec![(200, vec![], schema)]).await;
            let sdl = format!(
                "type Query {{ node: Node! }} interface Node {{ {interface} }}
                 type A implements Node {{ {object} }}"
            );
            let config = RemoteSchema::new("r", url).role_schema("reader", sdl);
            let plugin = RemoteSchemas::new([config]).unwrap();
            plugin.load().await.err().map(|e| e.to_string())
        }
    };
    const PRESET: &str = "posts(by: ID @preset(value: \"x-hasura-user-id\")): Int";
    assert_eq!(load(PRESET, PRESET).await, None);
    for (interface, object, said) in [
        ("posts(by: ID): Int", PRESET, "does not take \"by\""),
        ("posts: Int", PRESET, "same presets"),
        (PRESET, "posts(by: ID): Int", "same presets"),
        (
            PRESET,
            "posts(by: ID @preset(value: \"1\")): Int",
            "same presets",
        ),
        ("posts(by: ID): Int", "posts: Int", "does not take \"by\""),
    ] {
        let refused = load(interface, object).await.unwrap_or_default();
        assert!(refused.contains(said), "{interface} / {object}: {refused}");
    }
}

/// From the metadata a Hasura exports to the answer.
#[tokio::test]
async fn a_remote_read_from_hasura_metadata_is_served_by_its_permissions() {
    let remote = stub::start().await;
    let metadata = json!({"version": 3, "sources": [], "remote_schemas": [{
        "name": "stub",
        "definition": {
            "url": remote.url, "timeout_seconds": 60,
            "customization": {"type_names": {"prefix": "S_"}}
        },
        "permissions": [{"role": "reader", "definition": {"schema":
            "schema { query: Upstream }\n\
             type Upstream { user(id: ID! @preset(value: \"x-hasura-user-id\")): User }\n\
             type User { id: ID! }"}}]
    }]});
    let read = RemoteSchema::from_hasura_metadata(&metadata).unwrap();
    let gateway = Gateway::with(read.remotes).await;
    let answer = gateway
        .ask_with(
            Some("reader"),
            &[("user_id", "3")],
            "{ user { __typename id } }",
            json!({}),
        )
        .await;
    assert_eq!(
        answer,
        json!({"data": {"user": {"__typename": "S_User", "id": "3"}}})
    );
    let answer = gateway
        .ask_as(Some("other"), r#"{ user(id: "1") { id } }"#, json!({}))
        .await;
    assert!(answer["refused"].is_string(), "{answer}");
}

/// What a client may try: a session of its own making in several spellings,
/// the admin secret, and headers about its own request.
const CLIENT: &[(&str, &str)] = &[
    ("authorization", "Bearer CLIENT"),
    ("cookie", "session=1"),
    ("x-request-id", "r1"),
    ("x-hasura-user-id", "999"),
    ("X_Hasura_User_Id", "999"),
    ("x-hasura-role", "admin"),
    ("x-hasura-org-id", "999"),
    ("x-hasura-admin-secret", "SECRET"),
    ("x-hasura-access-key", "SECRET"),
    ("content-length", "7"),
    ("content-md5", "x"),
    ("user-agent", "client"),
    ("host", "client.example.com"),
    ("origin", "client"),
    ("referer", "client"),
    ("accept", "text/html"),
    ("accept-encoding", "br"),
    ("accept-language", "en"),
    ("accept-datetime", "x"),
    ("cache-control", "no-cache"),
    ("connection", "upgrade"),
    ("dnt", "1"),
    ("content-type", "text/plain"),
    ("content-encoding", "gzip"),
    ("expect", "100-continue"),
    ("keep-alive", "x"),
    ("proxy-authenticate", "x"),
    ("proxy-authorization", "x"),
    ("te", "trailers"),
    ("trailer", "x"),
    ("transfer-encoding", "chunked"),
    ("upgrade", "websocket"),
    ("sec-websocket-key", "x"),
    ("sec-websocket-protocol", "graphql-transport-ws"),
];

/// The headers `remote` receives from `reader`, user 42, as `CLIENT`, without
/// those any request has.
async fn told(remote: &stub::Remote, config: RemoteSchema) -> Vec<String> {
    let gateway = Gateway::with([config.roles(["reader"])]).await;
    let answer = gateway
        .ask_from(
            Some("reader"),
            // `admin_secret` is what a claim `x-hasura-admin_secret` becomes.
            &[("user_id", "42"), ("admin_secret", "SECRET")],
            CLIENT,
            "{ numbers }",
            json!({}),
        )
        .await;
    assert_eq!(answer, json!({"data": {"numbers": [1, null, 3]}}));
    let received = remote.received();
    assert_eq!(received.len(), 1);
    let headers = &received[0].headers;
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(
        headers["accept"],
        "application/graphql-response+json, application/json"
    );
    assert!(remote.url.contains(headers["host"].to_str().unwrap()));
    assert!(headers["user-agent"]
        .to_str()
        .unwrap()
        .starts_with("postrust-remote-schema/"));
    let usual = [
        "accept",
        "content-length",
        "content-type",
        "host",
        "user-agent",
    ];
    let mut told: Vec<String> = headers
        .iter()
        .filter(|(name, _)| !usual.contains(&name.as_str()))
        .map(|(name, value)| format!("{name}: {}", value.to_str().unwrap()))
        .collect();
    told.sort();
    told
}

const FORWARDED: [&str; 6] = [
    "authorization: Bearer CLIENT",
    "cookie: session=1",
    "x-forwarded-host: client.example.com",
    "x-forwarded-origin: client",
    "x-forwarded-user-agent: client",
    "x-request-id: r1",
];

#[tokio::test]
async fn a_remote_is_told_of_the_caller_only_what_was_asked_for() {
    let remote = stub::start().await;
    let stub = || RemoteSchema::new("stub", &remote.url);
    let session = ["x-hasura-role: reader", "x-hasura-user-id: 42"];

    assert_eq!(told(&remote, stub()).await, [""; 0]);
    assert_eq!(
        told(&remote, stub().send_session_variables()).await,
        session
    );
    // No identity at all, rather than the one the client made up.
    assert_eq!(
        told(&remote, stub().forward_client_headers()).await,
        FORWARDED
    );
    let mut both = [&FORWARDED[..], &session[..]].concat();
    both.sort_unstable();
    assert_eq!(
        told(
            &remote,
            stub().send_session_variables().forward_client_headers()
        )
        .await,
        both
    );
}

#[tokio::test]
async fn a_configured_header_wins_over_the_session_and_the_client() {
    let remote = stub::start().await;
    let config = RemoteSchema::new("stub", &remote.url)
        .send_session_variables()
        .forward_client_headers()
        .header("X-Hasura-Role", "gateway")
        .header("x-hasura-admin-secret", "CONFIGURED")
        .header("authorization", "Bearer CONFIGURED")
        .header("x-forwarded-host", "configured");
    assert_eq!(
        told(&remote, config).await,
        [
            "authorization: Bearer CONFIGURED",
            "cookie: session=1",
            "x-forwarded-host: configured",
            "x-forwarded-origin: client",
            "x-forwarded-user-agent: client",
            "x-hasura-admin-secret: CONFIGURED",
            "x-hasura-role: gateway",
            "x-hasura-user-id: 42",
            "x-request-id: r1",
        ]
    );
}

/// The remote would take a request without the variable for somebody else's.
#[tokio::test]
async fn a_session_variable_that_cannot_be_a_header_refuses_the_request() {
    let remote = stub::start().await;
    let gateway = Gateway::with([RemoteSchema::new("stub", &remote.url)
        .send_session_variables()
        .roles(["reader"])])
    .await;
    for (name, value) in [
        ("user_id", "SECRET\nx-hasura-role: admin"),
        ("user_id", "SECRET\0"),
        ("user_id", "SECRET "),
        ("user_id", "\tSECRET"),
        ("user id", "SECRET"),
        ("user:id", "SECRET"),
    ] {
        for query in [
            "{ numbers }",
            r#"mutation { rename(id: "1", name: "a") { id } }"#,
        ] {
            let answer = gateway
                .ask_with(Some("reader"), &[(name, value)], query, json!({}))
                .await;
            assert!(
                message(&answer).contains("cannot be sent as a header"),
                "{answer}"
            );
            assert!(!answer.to_string().contains("SECRET"), "{answer}");
        }
    }
    assert!(remote.received().is_empty());
    // What can be sent arrives byte for byte.
    gateway
        .ask_with(
            Some("reader"),
            &[("user_id", "zo\u{eb}")],
            "{ numbers }",
            json!({}),
        )
        .await;
    assert_eq!(
        remote.received()[0].headers["x-hasura-user-id"].as_bytes(),
        "zo\u{eb}".as_bytes()
    );
}

/// The start-up query is nobody's.
#[tokio::test]
async fn introspection_sends_the_configured_headers_only() {
    let remote = stub::start().await;
    let plugin = RemoteSchemas::new([RemoteSchema::new("stub", &remote.url)
        .send_session_variables()
        .forward_client_headers()
        .header("x-key", "k")])
    .unwrap();
    plugin.load().await.unwrap();
    let all = remote.received_with_introspection();
    assert_eq!(all.len(), 1);
    let mut names: Vec<&str> = all[0].headers.keys().map(|name| name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "accept",
            "content-length",
            "content-type",
            "host",
            "user-agent",
            "x-key"
        ]
    );
}

/// Hasura's own behaviour, an admin secret with no role beside it included:
/// the other server is told whom to answer as.
#[tokio::test]
async fn a_remote_from_metadata_is_told_of_the_caller_as_hasura_tells_it() {
    let remote = stub::start().await;
    for forward in [false, true] {
        let metadata = json!([{"name": "stub", "definition": {
            "url": remote.url, "forward_client_headers": forward,
            "headers": [{"name": "x-hasura-admin-secret", "value": "CONFIGURED"}]
        }}]);
        let mut read = RemoteSchema::from_hasura_metadata(&metadata).unwrap();
        assert_eq!(read.ignored, []);
        let mut expected = vec![
            "x-hasura-admin-secret: CONFIGURED",
            "x-hasura-role: reader",
            "x-hasura-user-id: 42",
        ];
        if forward {
            expected.extend(FORWARDED);
            expected.sort_unstable();
        }
        assert_eq!(told(&remote, read.remotes.remove(0)).await, expected);
    }
}

/// The configured headers and nothing about the caller.
#[tokio::test]
async fn the_remote_is_sent_the_configured_headers_and_no_others() {
    let remote = stub::start().await;
    let gateway = Gateway::with([
        RemoteSchema::new("stub", &remote.url).header("authorization", "Bearer CONFIGURED")
    ])
    .await;
    gateway.ask("{ numbers }").await;
    let received = remote.received();
    let mut names: Vec<&str> = received[0]
        .headers
        .keys()
        .map(|name| name.as_str())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "accept",
            "authorization",
            "content-length",
            "content-type",
            "host",
            "user-agent"
        ]
    );
    assert_eq!(received[0].headers["authorization"], "Bearer CONFIGURED");
}

// ------------------------------------------------------------------- failure

#[tokio::test]
async fn the_remotes_errors_are_errors_on_the_field() {
    let remote = stub::start().await;
    let gateway = Gateway::with([RemoteSchema::new("stub", &remote.url)]).await;
    let answer = gateway.ask("{ b: broken }").await;
    assert_eq!(message(&answer), "the remote says no");
    assert_eq!(
        answer["errors"][0]["extensions"]["path"],
        "$.selectionSet.b"
    );
    assert!(answer.get("data").is_none());
}

/// The answer to the introspection query of a remote with these types.
fn introspected(types: Value) -> Value {
    json!({"__schema": {"queryType": {"name": "Q"}, "mutationType": null, "types": types}})
}

fn named(kind: &str, name: &str) -> Value {
    json!({"kind": kind, "name": name})
}

fn object(name: &str, fields: Value) -> Value {
    json!({"kind": "OBJECT", "name": name, "fields": fields, "interfaces": []})
}

fn field(name: &str, ty: Value) -> Value {
    json!({"name": name, "args": [], "type": ty})
}

fn a_list_of_items() -> Value {
    introspected(json!([
        object(
            "Q",
            json!([field(
                "items",
                json!({"kind": "LIST", "ofType": named("OBJECT", "Item")})
            )])
        ),
        object("Item", json!([field("id", named("SCALAR", "ID"))])),
    ]))
}

/// A remote that is introspected and then answers with this.
async fn that_answers(status: u16, headers: Vec<(&'static str, String)>, body: &str) -> Gateway {
    let schema = json!({ "data": a_list_of_items() }).to_string();
    let url = stub::scripted(vec![
        (200, vec![], schema),
        (status, headers, body.to_string()),
    ])
    .await;
    Gateway::with([RemoteSchema::new("scripted", url)]).await
}

#[tokio::test]
async fn an_answer_that_makes_no_sense_is_an_error_and_nothing_worse() {
    let deep = format!("{{\"data\": {}1{}}}", "[".repeat(5000), "]".repeat(5000));
    for (status, body, said) in [
        (200, "", "not a JSON object"),
        (200, "[]", "not a JSON object"),
        (200, deep.as_str(), "not a JSON object"),
        (200, "{}", "neither data nor errors"),
        (200, r#"{"data": null}"#, "neither data nor errors"),
        (200, r#"{"data": 3}"#, "neither data nor errors"),
        (200, r#"{"data": {}, "errors": "no"}"#, "not a list"),
        (200, r#"{"data": {}, "errors": [3]}"#, "no message"),
        (200, r#"{"data": {}}"#, "\"items\" is missing"),
        (200, r#"{"data": {"items": 3}}"#, "not a list"),
        (200, r#"{"data": {"items": [3]}}"#, "not an object"),
        (200, r#"{"data": {"items": [null]}}"#, "null in a list"),
        (200, r#"{"data": {"items": [{}]}}"#, "\"id\" is missing"),
        (502, "<html>bad gateway</html>", "HTTP status 502"),
        (500, r#"{"data": {"items": []}}"#, "HTTP status 500"),
        (
            400,
            r#"{"errors": [{"message": "bad query"}]}"#,
            "bad query",
        ),
    ] {
        let gateway = that_answers(status, vec![], body).await;
        let answer = gateway.ask("{ items { id } }").await;
        assert!(message(&answer).contains(said), "{body:.60}: {answer}");
    }
}

#[tokio::test]
async fn a_number_keeps_its_digits() {
    let gateway = that_answers(200, vec![], r#"{"data": {"items": [{"id": 1.50}]}}"#).await;
    let answer = gateway.ask("{ items { id } }").await;
    assert_eq!(answer.to_string(), r#"{"data":{"items":[{"id":1.50}]}}"#);
}

#[tokio::test]
async fn several_errors_are_all_passed_on() {
    let gateway = that_answers(
        200,
        vec![],
        r#"{"errors": [{"message": "a"}, {"message": "b"}]}"#,
    )
    .await;
    let answer = gateway.ask("{ items { id } }").await;
    let messages: Vec<&Value> = answer["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|error| &error["message"])
        .collect();
    assert_eq!(messages, ["a", "b"]);
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let elsewhere = stub::start().await;
    let gateway = that_answers(307, vec![("location", elsewhere.url.clone())], "").await;
    let answer = gateway.ask("{ items { id } }").await;
    assert!(message(&answer).contains("redirect"), "{answer}");
    assert!(elsewhere.received().is_empty());
}

#[tokio::test]
async fn a_remote_that_does_not_answer_in_time_is_given_up_on() {
    let remote = stub::start().await;
    let gateway =
        Gateway::with([RemoteSchema::new("stub", &remote.url).timeout(Duration::from_millis(700))])
            .await;
    let asked = Instant::now();
    let answer = gateway.ask("{ slow }").await;
    assert!(
        message(&answer).contains("did not answer within"),
        "{answer}"
    );
    assert!(asked.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn an_answer_over_the_limit_is_dropped() {
    let remote = stub::start().await;
    let gateway =
        Gateway::with([RemoteSchema::new("stub", &remote.url).max_response_bytes(100_000)]).await;
    let answer = gateway.ask("{ big }").await;
    assert!(
        message(&answer).contains("more than 100000 bytes"),
        "{answer}"
    );
}

/// The limit holds where the length is not announced.
#[tokio::test]
async fn an_answer_that_does_not_say_its_length_is_counted() {
    use axum::body::{Body, Bytes};
    use axum::routing::post;
    let endless = || async {
        let chunk = Bytes::from(vec![b' '; 4096]);
        Body::from_stream(futures::stream::repeat_with(move || {
            Ok::<_, std::io::Error>(chunk.clone())
        }))
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let router = axum::Router::new().route("/", post(endless));
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let plugin =
        RemoteSchemas::new([RemoteSchema::new("endless", url).max_response_bytes(50_000)]).unwrap();
    let refused = plugin.load().await.unwrap_err().to_string();
    assert!(refused.contains("more than 50000 bytes"), "{refused}");
}

// ------------------------------------------------------------------ start-up

#[tokio::test]
async fn a_remote_that_is_not_there_stops_the_start_and_is_named() {
    let url = stub::nowhere().await;
    let plugin = RemoteSchemas::new([RemoteSchema::new("away", &url)]).unwrap();
    let refused = plugin.load().await.unwrap_err();
    assert!(matches!(
        &refused,
        RemoteSchemaError::Introspection { remote, .. } if remote == "away"
    ));
    let address = url
        .trim_start_matches("http://")
        .trim_end_matches("/graphql");
    assert!(!refused.to_string().contains(address), "{refused}");
}

/// At start-up, and at a request once it has started. Neither the client nor
/// the log is told the address.
#[tokio::test]
async fn a_remote_at_a_private_address_is_refused_where_that_is_asked_for() {
    let remote = stub::start().await;
    let by_name = remote.url.replace("127.0.0.1", "localhost");
    assert_ne!(by_name, remote.url);
    for url in [&remote.url, &by_name] {
        let plugin = RemoteSchemas::new([RemoteSchema::new("stub", url)]).unwrap();
        plugin.deny_private(true);
        let refused = plugin.load().await.unwrap_err().to_string();
        assert!(refused.contains("not a public one"), "{refused}");
        assert!(!refused.contains("127.0.0.1"), "{refused}");
        assert_eq!(remote.received_with_introspection().len(), 0);

        plugin.deny_private(false);
        plugin.load().await.unwrap();
        let gateway = Gateway::build(&plugin, PERMISSIONS).unwrap();
        plugin.deny_private(true);
        remote.received_with_introspection();
        let answer = gateway.ask("{ user(id: 1) { id } }").await;
        assert!(message(&answer).contains("could not be reached"));
        assert!(!answer.to_string().contains("public"), "{answer}");
        assert_eq!(remote.received().len(), 0);
    }
}

#[tokio::test]
async fn an_optional_remote_is_asked_again_and_appears_on_a_rebuild() {
    let answer = json!({ "data": a_list_of_items() }).to_string();
    let url = stub::scripted(vec![(503, vec![], String::new()), (200, vec![], answer)]).await;
    let plugin = RemoteSchemas::new([RemoteSchema::new("late", url).start_without_it()]).unwrap();
    plugin.load().await.unwrap();
    let mut gateway = Gateway::build(&plugin, PERMISSIONS).unwrap();
    let has_it = |gateway: &Gateway| gateway.state.schema.sdl().contains("items");
    assert!(!has_it(&gateway));

    let wait = Duration::from_millis(10);
    RemoteSchemas::retry(plugin.remotes(), (wait, wait)).await;
    assert!(!has_it(&gateway), "not before a rebuild");
    gateway.state.rebuild().unwrap();
    assert!(has_it(&gateway));
}

#[tokio::test]
async fn a_clash_with_a_table_is_refused_and_names_the_remote() {
    let types = json!([
        object("Q", json!([field("item", named("OBJECT", "users"))])),
        object("users", json!([field("id", named("SCALAR", "ID"))])),
    ]);
    let url = stub::scripted(vec![(
        200,
        vec![],
        json!({ "data": introspected(types) }).to_string(),
    )])
    .await;
    let plugin = RemoteSchemas::new([RemoteSchema::new("crm", &url)]).unwrap();
    plugin.load().await.unwrap();
    let refused = Gateway::build(&plugin, PERMISSIONS).err().unwrap();
    for part in ["crm", "type_prefix", "the type \"users\""] {
        assert!(refused.contains(part), "{part}: {refused}");
    }

    let plugin = RemoteSchemas::new([RemoteSchema::new("crm", url).type_prefix("Crm_")]).unwrap();
    plugin.load().await.unwrap();
    let gateway = Gateway::build(&plugin, PERMISSIONS).unwrap();
    assert!(gateway.state.schema.sdl().contains("type Crm_users"));
}

#[tokio::test]
async fn two_remotes_that_clash_are_refused_and_both_named() {
    let remote = stub::start().await;
    let plugin = RemoteSchemas::new([
        RemoteSchema::new("one", &remote.url),
        RemoteSchema::new("two", &remote.url),
    ])
    .unwrap();
    let refused = plugin.load().await.unwrap_err();
    assert!(matches!(
        &refused,
        RemoteSchemaError::Clash { first, second, .. } if first == "one" && second == "two"
    ));

    // Named apart, they are served side by side.
    let gateway = Gateway::with([
        RemoteSchema::new("one", &remote.url),
        RemoteSchema::new("two", &remote.url)
            .type_prefix("Two_")
            .namespace("two"),
    ])
    .await;
    assert_eq!(
        gateway
            .ask(r#"{ user(id: "1") { id } two { user(id: "2") { id } } }"#)
            .await,
        json!({"data": {"user": {"id": "1"}, "two": {"user": {"id": "2"}}}})
    );
}

// ------------------------------------------------------------- introspection

/// What a remote with these types is refused for, or nothing.
async fn refusal(types: Value) -> Option<String> {
    let body = json!({ "data": introspected(types) }).to_string();
    let url = stub::scripted(vec![(200, vec![], body)]).await;
    let plugin = RemoteSchemas::new([RemoteSchema::new("odd", url)]).unwrap();
    plugin.load().await.err().map(|e| e.to_string())
}

/// Each of these would be an assertion in async-graphql, a schema that does
/// not build, or something registered under a name that is not one.
#[tokio::test]
async fn a_schema_that_is_not_one_is_refused_without_a_panic() {
    let id = || named("SCALAR", "ID");
    let q = |ty: Value| object("Q", json!([field("a", ty)]));
    let deep = (0..12).fold(id(), |ty, _| json!({"kind": "LIST", "ofType": ty}));
    let unfinished = json!({"kind": "LIST", "ofType": null});
    let mut with_args = field("a", id());
    let arg = json!({"name": "x", "type": id(), "defaultValue": null});
    with_args["args"] = json!([arg, arg]);
    let mut bad_default = field("a", id());
    bad_default["args"] = json!([{
        "name": "x", "defaultValue": "[".repeat(100_000),
        "type": {"kind": "NON_NULL", "ofType": id()}
    }]);
    for (types, said) in [
        (json!([]), "\"Q\" is not an object"),
        (json!([object("Q", json!([]))]), "remote schema \"odd\""),
        (json!([q(named("OBJECT", "Gone"))]), "not declared"),
        (json!([q(unfinished)]), "wrapped deeper"),
        (json!([q(json!({"kind": "SCALAR"}))]), "no name"),
        (json!([q(id()), q(id())]), "declared twice"),
        (
            json!([object("Q", json!([field("a", id()), field("a", id())]))]),
            "declared twice",
        ),
        (json!([object("Q", json!([with_args]))]), "declared twice"),
        (json!([object("Q", json!([bad_default]))]), "cannot be read"),
        (
            json!([object("Q", json!([field("a b", id())]))]),
            "valid name",
        ),
        (
            json!([object("Q", json!([field("__a", id())]))]),
            "valid name",
        ),
        (json!([q(id()), object("x\" { y", json!([]))]), "valid name"),
        (json!([q(id()), object("Int", json!([]))]), "built-in"),
        (json!([q(id()), named("MONAD", "M")]), "unknown kind"),
        (
            json!([q(named("INPUT_OBJECT", "I")),
                   {"kind": "INPUT_OBJECT", "name": "I", "inputFields": [
                       {"name": "x", "type": id()}]}]),
            "output type",
        ),
        (
            json!([q(named("UNION", "U")),
                   {"kind": "UNION", "name": "U", "possibleTypes": [{"name": "ID"}]}]),
            "is not an object",
        ),
        (
            json!([q(id()), {"kind": "OBJECT", "name": "O", "fields": [field("a", id())],
                             "interfaces": [{"name": "Q"}]}]),
            "not an interface",
        ),
        (
            json!([q(named("ENUM", "E")),
                   {"kind": "ENUM", "name": "E", "enumValues": [{"name": "true"}]}]),
            "is not a name",
        ),
    ] {
        let refused = refusal(types.clone()).await.unwrap_or_default();
        assert!(refused.contains(said), "{said}: {refused} for {types:.300}");
        assert!(refused.contains("\"odd\""), "{refused}");
    }
    assert_eq!(refusal(json!([q(deep)])).await, None);
}

/// An object may narrow what its interface says. async-graphql refuses it, so
/// what it is told of the interface is what every object agrees on.
#[tokio::test]
async fn an_object_may_narrow_a_field_of_its_interface() {
    let node = || named("INTERFACE", "Node");
    let nn = |ty: Value| json!({"kind": "NON_NULL", "ofType": ty});
    let implementing = |name: &str, fields: Value| json!({"kind": "OBJECT", "name": name, "fields": fields, "interfaces": [{"name": "Node"}]});
    let types = json!([
        object("Q", json!([field("node", node())])),
        {"kind": "INTERFACE", "name": "Node", "possibleTypes": [{"name": "A"}, {"name": "B"}],
         "fields": [field("same", named("SCALAR", "ID")), field("next", node()),
                    field("mixed", named("SCALAR", "ID"))]},
        implementing("A", json!([field("same", nn(named("SCALAR", "ID"))),
            field("next", named("OBJECT", "A")), field("mixed", nn(named("SCALAR", "ID")))])),
        implementing("B", json!([field("same", nn(named("SCALAR", "ID"))),
            field("next", named("OBJECT", "A")), field("mixed", named("SCALAR", "ID"))])),
    ]);
    let answer = json!({"data": {"node": {
        "postrust__typename": "B", "same": "1", "mixed": null, "next": {"same": "2"}}}});
    let url = stub::scripted(vec![
        (
            200,
            vec![],
            json!({ "data": introspected(types) }).to_string(),
        ),
        (200, vec![], answer.to_string()),
    ])
    .await;
    let gateway = Gateway::with([RemoteSchema::new("narrow", url)]).await;
    let sdl = gateway.state.schema.sdl();
    let interface = &sdl[sdl.find("interface Node").unwrap()..];
    let interface = &interface[..interface.find('}').unwrap()];
    assert!(interface.contains("same: ID!"), "{interface}");
    assert!(interface.contains("next: A"), "{interface}");
    assert!(!interface.contains("mixed"), "{interface}");
    assert_eq!(
        gateway
            .ask("{ node { same next { same } ... on B { mixed } } }")
            .await,
        json!({"data": {"node": {"same": "1", "next": {"same": "2"}, "mixed": null}}})
    );
}

#[test]
fn a_default_is_read_and_only_as_a_value() {
    let default = |text: &str| {
        let mut with_default = field("a", named("SCALAR", "ID"));
        with_default["args"] =
            json!([{"name": "x", "type": named("SCALAR", "ID"), "defaultValue": text}]);
        let types = introspected(json!([object("Q", json!([with_default]))]));
        let model = Model::read(types, &RemoteSchema::new("m", "")).unwrap();
        model.fields("Q").unwrap()["a"].args["x"]
            .default
            .as_ref()
            .map(ToString::to_string)
    };
    assert_eq!(default("3").as_deref(), Some("3"));
    assert_eq!(default("{a: [RED]}").as_deref(), Some("{a: [RED]}"));
    for not_a_value in ["", "$v", "1) { f } query q($w: V = 2", "1, $w: V = 2"] {
        assert_eq!(default(not_a_value), None, "{not_a_value}");
    }
}

// ------------------------------------------------------------- configuration

#[test]
fn a_configuration_that_cannot_work_is_refused_without_repeating_secrets() {
    let url = "https://SECRET@example.com/";
    let fine = || RemoteSchema::new("r", url);
    for config in [
        RemoteSchema::new("", url),
        RemoteSchema::new("r", "SECRET"),
        RemoteSchema::new("r", "file:///SECRET"),
        RemoteSchema::from_env("r", "NO_SUCH_VARIABLE_IS_SET"),
        fine().header("bad name", "SECRET"),
        fine().header("x-a", "SECRET\n"),
        fine().header("x-a", "SECRET").header("X-A", "SECRET"),
        fine().header("content-length", "SECRET"),
        fine().header_from_env("x-a", "NO_SUCH_VARIABLE_IS_SET"),
        fine().timeout(Duration::ZERO),
        fine().timeout(Duration::MAX),
        fine().max_response_bytes(0),
        fine().type_prefix("a-b"),
        fine().type_suffix(" "),
        fine().namespace("__x"),
        fine().roles([""]),
    ] {
        let shown = format!("{config:?}");
        assert!(!shown.contains("SECRET"), "{shown}");
        let refused = RemoteSchemas::new([config])
            .err()
            .expect(&shown)
            .to_string();
        assert!(!refused.contains("SECRET"), "{refused}");
    }
    assert_eq!(
        RemoteSchemas::new([fine(), fine()]).err(),
        Some(ConfigError::DuplicateName("r".to_string()))
    );
    RemoteSchemas::new([fine().type_suffix("2")]).unwrap();
}
