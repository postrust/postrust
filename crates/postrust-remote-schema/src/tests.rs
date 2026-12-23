//! The whole path without a database: a remote on a port of its own, a schema
//! built as the server builds it, and operations prepared, executed and
//! answered as the server does. `tests/server.rs` has what needs the server
//! itself.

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
        .with_identity(role.map(str::to_string), false);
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
