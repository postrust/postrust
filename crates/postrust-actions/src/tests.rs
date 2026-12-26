//! The whole path without a database: a handler on a port of its own, a schema
//! built as the server builds it, and operations prepared, executed and
//! answered as the server does. `tests/server.rs` has what needs the server
//! itself.

#[path = "../tests/stub/mod.rs"]
mod stub;

use crate::{
    Action, Actions, ConfigError, CustomType, EnumType, InputType, ObjectType, RequestTransform,
    ResponseTransform, ScalarType,
};
use postrust_core::SchemaCache;
use postrust_server::graphql::async_graphql::{Request, Response, Variables};
use postrust_server::graphql::context::GraphQLContext;
use postrust_server::graphql::handler::GraphQLState;
use postrust_server::graphql::hasura;
use postrust_server::graphql::names::NameOverrides;
use postrust_server::graphql::schema::SchemaConfig;
use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

const ADMIN: Option<&str> = Some("admin");

/// `reader` may read `users`; `other` may too, and is given no action.
const PERMISSIONS: &str = r#"{"tables": {"public.users": {"permissions": {
    "reader": {"select": {"columns": "*", "filter": {}}},
    "other": {"select": {"columns": "*", "filter": {}}}}}}}"#;

/// Who asks, and with what.
#[derive(Default)]
struct Asking<'a> {
    role: Option<&'a str>,
    session: &'a [(&'a str, &'a str)],
    client: &'a [(&'a str, &'a str)],
    variables: Value,
}

struct Gateway {
    state: GraphQLState,
}

/// One table, `users`, as the server reflects it.
fn cache() -> SchemaCache {
    let column = |name: &str, ty: &str, position: u32| {
        json!({
            "name": name, "description": null, "nullable": false, "data_type": ty,
            "nominal_type": ty, "max_len": null, "default": null, "enum_values": [],
            "is_pk": position == 1, "position": position
        })
    };
    serde_json::from_value(json!({
        "tables": [[{"schema": "public", "name": "users"}, {
            "schema": "public", "name": "users", "description": null, "is_view": false,
            "insertable": true, "updatable": true, "deletable": true, "pk_cols": ["id"],
            "columns": {"id": column("id", "int4", 1), "token": column("token", "uuid", 2)}
        }]],
        "relationships": [], "routines": [], "timezones": [], "pg_version": 160000,
        "media_handlers": [], "representations": []
    }))
    .unwrap()
}

impl Gateway {
    fn build(actions: &Actions, permissions: &str) -> Result<Self, String> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://nobody@127.0.0.1:1/nowhere")
            .unwrap();
        let mut config = SchemaConfig::default();
        config.names = NameOverrides::parse(permissions).unwrap();
        config.extensions.push(actions.extension());
        let state = GraphQLState::new(pool, cache().into(), config).map_err(|e| e.to_string())?;
        Ok(Gateway { state })
    }

    /// With these actions, on a server with a permission document.
    fn with(actions: impl IntoIterator<Item = Action>) -> Self {
        Self::build(&Actions::new(actions, types()).unwrap(), PERMISSIONS).unwrap()
    }

    async fn run(&self, asking: Asking<'_>, query: &str) -> Result<Response, String> {
        let owned = |(name, value): &(&str, &str)| (name.to_string(), value.to_string());
        let schema = self.state.schema_for(asking.role, false).expect("a schema");
        let mut request = Request::new(query);
        if !asking.variables.is_null() {
            // As the server reads them: out of the text of a request.
            let variables = asking.variables.to_string();
            request = request.variables(serde_json::from_str::<Variables>(&variables).unwrap());
        }
        let request = hasura::prepare(Some(schema), request, None)
            .map_err(|(_, errors)| errors[0].message.clone())?;
        let context = GraphQLContext::new(
            self.state.pool.clone(),
            postrust_core::schema_cache::SchemaCacheRef::from_static(cache()),
            postrust_auth::AuthResult {
                role: "authenticator".to_string(),
                claims: Default::default(),
            },
        )
        .with_identity(asking.role.map(str::to_string), false)
        .with_session(asking.session.iter().map(owned).collect())
        .with_client_headers(Arc::new(asking.client.iter().map(owned).collect()));
        Ok(schema.execute(request.data(context)).await)
    }

    async fn ask_as(&self, asking: Asking<'_>, query: &str) -> Value {
        match self.run(asking, query).await {
            Ok(response) => hasura::envelope(response),
            Err(message) => json!({"errors": [{"message": message}]}),
        }
    }

    async fn ask_with(&self, query: &str, variables: Value) -> Value {
        let asking = Asking {
            role: ADMIN,
            variables,
            ..Asking::default()
        };
        self.ask_as(asking, query).await
    }

    async fn ask(&self, query: &str) -> Value {
        self.ask_with(query, Value::Null).await
    }
}

fn message(answer: &Value) -> &str {
    answer["errors"][0]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("no error in {answer}"))
}

fn types() -> Vec<CustomType> {
    vec![
        ObjectType::new("Person")
            .field("id", "ID!")
            .field("name", "String")
            .field("color", "Color")
            .field("friends", "[Person!]")
            .field("score", "Float")
            .field("any", "Any")
            .description("Somebody")
            .into(),
        InputType::new("PersonInput")
            .field("name", "String!")
            .field("color", "Color")
            .field("tags", "[String!]")
            .field("next", "PersonInput")
            .into(),
        EnumType::new("Color").value("RED").value("GREEN").into(),
        ScalarType::new("Any").into(),
    ]
}

/// `person`, a query with an argument of every sort.
fn person(url: &str) -> Action {
    Action::query("person", url)
        .argument("id", "ID")
        .argument("n", "Int")
        .argument("x", "Float")
        .argument("ids", "[ID!]")
        .argument("color", "Color")
        .argument("any", "Any")
        .argument("input", "PersonInput")
        .returns("Person")
}

// ------------------------------------------------------------- what is sent

#[tokio::test]
async fn a_handler_is_sent_hasuras_payload() {
    let handler = stub::always(200, json!({"id": "1"})).await;
    let gateway = Gateway::with([person(&handler.url).roles(["reader"])]);
    let asking = Asking {
        role: Some("reader"),
        session: &[
            ("user_id", "42"),
            ("admin-secret", "s"),
            ("access_key", "s"),
        ],
        client: &[("x-hasura-user-id", "999"), ("x-hasura-role", "admin")],
        variables: json!({"id": "7"}),
    };
    let query = "query Q($id: ID) { person(id: $id) { id } }";
    let answer = gateway.ask_as(asking, query).await;
    assert_eq!(answer, json!({"data": {"person": {"id": "1"}}}));
    let received = handler.only();
    assert_eq!(received.method, "POST");
    assert_eq!(received.headers["content-type"], "application/json");
    assert_eq!(
        received.body,
        json!({
            "action": {"name": "person"},
            "input": {"id": "7"},
            "session_variables": {"x-hasura-role": "reader", "x-hasura-user-id": "42"},
            "request_query": "query Q($id: ID) { person(id: $id) { id } }",
        })
    );
    for name in received.headers.keys() {
        assert!(!name.as_str().starts_with("x-hasura"), "{name} went out");
    }
}

#[tokio::test]
async fn arguments_are_sent_as_their_types_say() {
    let handler = stub::always(200, json!(null)).await;
    let gateway = Gateway::with([person(&handler.url)]);
    for (query, variables, expected) in [
        ("{ person { id } }", json!(null), json!({})),
        // Left out, and null, are different things.
        (
            "query ($a: ID, $b: Int) { person(id: $a, n: $b) { id } }",
            json!({"b": null}),
            json!({"n": null}),
        ),
        (
            "query ($a: Int = 3) { person(n: $a) { id } }",
            json!({}),
            json!({"n": 3}),
        ),
        (
            "{ person(id: 5, x: 1.50, ids: \"a\", color: RED) { id } }",
            json!(null),
            // Every digit of a number is kept.
            serde_json::from_str(r#"{"id": "5", "x": 1.50, "ids": ["a"], "color": "RED"}"#)
                .unwrap(),
        ),
        (
            "query ($v: Any, $w: Color) { person(any: {a: [$v, 1, X]}, color: $w) { id } }",
            json!({"v": {"b": 1.25}, "w": "GREEN"}),
            json!({"any": {"a": [{"b": 1.25}, 1, "X"]}, "color": "GREEN"}),
        ),
        (
            "query ($i: PersonInput, $c: Color) {
                person(input: {name: \"é\\n\", color: $c, next: $i}) { id } }",
            json!({"i": {"name": "b", "tags": ["t"], "color": "RED"}}),
            json!({"input": {"name": "é\n",
                             "next": {"name": "b", "tags": ["t"], "color": "RED"}}}),
        ),
    ] {
        let answer = gateway.ask_with(query, variables).await;
        assert_eq!(answer, json!({"data": {"person": null}}), "{query}");
        assert_eq!(handler.only().body["input"], expected, "{query}");
    }
}

#[tokio::test]
async fn arguments_of_another_type_are_refused_before_anything_is_sent() {
    let handler = stub::always(200, json!(1)).await;
    let gateway = Gateway::with([
        person(&handler.url),
        Action::query("needs", &handler.url)
            .argument("n", "Int!")
            .argument("p", "PersonInput")
            .returns("Int"),
    ]);
    for (query, variables) in [
        ("{ needs }", json!(null)),
        ("{ needs(n: null) }", json!(null)),
        ("{ needs(n: \"a\") }", json!(null)),
        ("{ needs(n: 1, other: 2) }", json!(null)),
        ("{ needs(n: 1, p: {}) }", json!(null)),
        ("{ needs(n: 1, p: {name: \"a\", x: 1}) }", json!(null)),
        (
            "query ($s: String) { needs(n: 1, p: {name: $s}) }",
            json!({}),
        ),
        ("query ($n: Int!) { needs(n: $n) }", json!({})),
        ("{ person(color: BLUE) { id } }", json!(null)),
        (
            "query ($c: Color) { person(color: $c) { id } }",
            json!({"c": "BLUE"}),
        ),
    ] {
        let answer = gateway.ask_with(query, variables).await;
        assert!(answer["errors"].is_array(), "{query}: {answer}");
        assert!(handler.received().is_empty(), "{query}");
    }
}

/// What is sent as `request_query` is a query, and asks the same.
#[tokio::test]
async fn the_query_is_written_again_as_it_was() {
    let handler = stub::always(200, json!({"id": "1", "friends": []})).await;
    let gateway = Gateway::with([person(&handler.url)]);
    let query = "query Q($id: ID! = \"a\\\"b\", $yes: Boolean!) {
        # a comment
        one: person(id: $id, any: {a: [1, 2.5, true, null, X]}) { ...F friends { id } }
        person @include(if: $yes) { ... on Person @skip(if: false) { __typename } }
    }
    fragment F on Person { id name }";
    let answer = gateway.ask_with(query, json!({"yes": true})).await;
    assert_eq!(
        answer["data"],
        json!({"one": {"id": "1", "name": null, "friends": []},
               "person": {"__typename": "Person"}})
    );
    let received = handler.received();
    assert_eq!(received.len(), 2);
    let sent = received[0].body["request_query"].as_str().unwrap();
    assert_eq!(received[1].body["request_query"], sent);
    assert!(
        sent.starts_with("query Q($id: ID! = \"a\\\"b\", $yes: Boolean!) {"),
        "{sent}"
    );
    assert!(sent.contains("one: person(id: $id, any: {a: [1, 2.5, true, null, X]}) { ...F"));
    assert_eq!(gateway.ask_with(sent, json!({"yes": true})).await, answer);
}

#[tokio::test]
async fn headers_are_the_configured_ones_and_the_clients_when_asked_for() {
    std::env::set_var("POSTRUST_ACTIONS_TEST_HOST", "http://127.0.0.1");
    std::env::set_var("POSTRUST_ACTIONS_TEST_KEY", "from the environment");
    let handler = stub::always(200, json!(1)).await;
    let port = handler.url.rsplit_once(':').unwrap().1.to_string();
    let action = |name: &str| {
        Action::query(
            name,
            format!("{{{{POSTRUST_ACTIONS_TEST_HOST}}}}:{port}/there"),
        )
        .returns("Int")
        .header("x-key", "ours")
        .header("x-filled", "a {{ POSTRUST_ACTIONS_TEST_KEY }}")
        .header_from_env("x-env", "POSTRUST_ACTIONS_TEST_KEY")
    };
    let gateway = Gateway::with([
        action("plain"),
        action("telling")
            .forward_client_headers()
            .ignore_client_headers(["Cookie"]),
    ]);
    for (query, authorization) in [("{ plain }", None), ("{ telling }", Some("Bearer t"))] {
        let asking = Asking {
            role: ADMIN,
            client: &[
                ("authorization", "Bearer t"),
                ("cookie", "c=1"),
                ("x-key", "theirs"),
                ("x-hasura-admin-secret", "secret"),
                ("x-hasura-user-id", "1"),
                ("transfer-encoding", "chunked"),
            ],
            ..Asking::default()
        };
        gateway.ask_as(asking, query).await;
        let received = handler.only();
        assert_eq!(received.path, "/there");
        let sent = |name: &str| -> Vec<&str> {
            let all = received.headers.get_all(name);
            all.iter().map(|value| value.to_str().unwrap()).collect()
        };
        assert_eq!(sent("x-key"), ["ours"]);
        assert_eq!(sent("x-filled"), ["a from the environment"]);
        assert_eq!(sent("x-env"), ["from the environment"]);
        assert_eq!(sent("authorization"), Vec::from_iter(authorization));
        for name in [
            "cookie",
            "transfer-encoding",
            "x-hasura-admin-secret",
            "x-hasura-user-id",
        ] {
            assert_eq!(sent(name), [""; 0], "{name}");
        }
    }
}

// --------------------------------------------------------- what is answered

#[tokio::test]
async fn only_what_was_selected_is_returned() {
    let handler = stub::always(
        200,
        json!({"id": 1, "name": "a", "color": "GREEN", "score": 1.50, "secret": "x",
               "any": {"deep": [1.10]}, "friends": [{"id": "2", "name": "b", "friends": []}]}),
    )
    .await;
    let gateway = Gateway::with([person(&handler.url)]);
    let query = "{ p: person { called: name color score any friends { __typename id name } } }";
    assert_eq!(
        gateway.ask(query).await,
        json!({"data": {"p": {
            "called": "a", "color": "GREEN", "score": 1.50, "any": {"deep": [1.10]},
            "friends": [{"__typename": "Person", "id": "2", "name": "b"}]
        }}})
    );
    let answer = gateway.ask("{ person { secret } }").await;
    assert!(answer["errors"].is_array(), "{answer}");
}

#[tokio::test]
async fn lists_and_scalars_are_answered_too() {
    let handler = stub::start(|request| {
        let body = match request.path.as_str() {
            "/people" => json!([{"id": "1"}, {"id": "2"}]),
            "/any" => json!([{"a": 1}]),
            _ => json!([1, null]),
        };
        (200, Vec::new(), body.to_string())
    })
    .await;
    let at = |path: &str| format!("{}/{path}", handler.url);
    let gateway = Gateway::with([
        Action::query("people", at("people")).returns("[Person!]!"),
        Action::query("any", at("any")).returns("Any!"),
        Action::query("numbers", at("numbers")).returns("[Int]"),
    ]);
    assert_eq!(
        gateway.ask("{ people { id name } any numbers }").await,
        json!({"data": {"people": [{"id": "1", "name": null}, {"id": "2", "name": null}],
                        "any": [{"a": 1}], "numbers": [1, null]}})
    );
}

#[tokio::test]
async fn an_answer_against_its_type_is_an_error_that_names_the_action() {
    for (answered, expected) in [
        (json!({"name": "secret"}), "\"id\" is missing"),
        (
            json!({"id": "1", "friends": [{}]}),
            "\"friends[0].id\" is missing",
        ),
        (
            json!({"id": "1", "score": "secret"}),
            "\"score\" is not of its type",
        ),
        (json!(["secret"]), "is not an object"),
    ] {
        let handler = stub::always(200, answered).await;
        let gateway = Gateway::with([person(&handler.url)]);
        let answer = gateway.ask("{ person { __typename } }").await;
        let message = message(&answer);
        assert!(message.contains("\"person\""), "{message}");
        assert!(message.contains(expected), "{message}");
        assert!(!message.contains("secret"), "{message}");
        assert_eq!(answer["errors"][0]["extensions"]["code"], "unexpected");
    }
}

#[tokio::test]
async fn a_refusal_of_the_handlers_is_the_error() {
    let handler = stub::always(
        422,
        json!({"message": "no such person",
               "extensions": {"code": "no-person", "tries": 3}}),
    )
    .await;
    let gateway = Gateway::with([person(&handler.url)]);
    let asking = Asking {
        role: ADMIN,
        ..Asking::default()
    };
    let response = gateway.run(asking, "{ p: person { id } }").await.unwrap();
    let error = &response.errors[0];
    assert_eq!(error.message, "no such person");
    let extensions = serde_json::to_value(&error.extensions).unwrap();
    assert_eq!(
        extensions,
        // Marked as the handler's own, which is what gets them past the
        // server's envelope whole.
        json!({"code": "no-person", "tries": 3, "path": "$.selectionSet.p",
               "postrust:verbatim": true})
    );
}

#[tokio::test]
async fn what_a_handler_says_outside_the_contract_is_not_repeated() {
    let elsewhere = stub::always(200, json!({"id": "1"})).await;
    let to = elsewhere.url.clone();
    let handler = stub::start(move |request| match request.path.as_str() {
        "/redirect" => (307, vec![("location", to.clone())], "secret".to_string()),
        "/broken" => (500, vec![], json!({"message": "secret"}).to_string()),
        "/silent" => (400, vec![], json!({"error": "secret"}).to_string()),
        "/text" => (200, vec![], "secret".to_string()),
        _ => (
            200,
            vec![],
            json!({"id": "secret".repeat(1000)}).to_string(),
        ),
    })
    .await;
    for path in ["redirect", "broken", "silent", "text", "big"] {
        let action = person(&format!("{}/{path}", handler.url)).max_response_bytes(1000);
        let answer = Gateway::with([action]).ask("{ person { id } }").await;
        assert_eq!(
            message(&answer),
            "action \"person\": its handler's answer cannot be used",
            "{path}"
        );
        assert!(!answer.to_string().contains("secret"), "{path}: {answer}");
        handler.only();
    }
    assert!(elsewhere.received().is_empty(), "the redirect was followed");
}

#[tokio::test]
async fn a_handler_that_is_slow_or_away_fails_the_field() {
    let handler = stub::always(200, json!({"id": "1"})).await;
    let action = person(&format!("{}/slow", handler.url)).timeout(Duration::from_millis(200));
    let started = Instant::now();
    let answer = Gateway::with([action]).ask("{ person { id } }").await;
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(
        message(&answer).contains("did not answer in time"),
        "{answer}"
    );

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let answer = Gateway::with([person(&format!("http://{address}/x"))])
        .ask("{ person { id } }")
        .await;
    assert!(message(&answer).contains("could not be called"), "{answer}");
    assert!(!answer.to_string().contains(&address.port().to_string()));
}

#[tokio::test]
async fn a_mutation_selected_twice_under_one_name_is_not_run() {
    let handler = stub::always(200, json!(1)).await;
    let gateway = Gateway::with([Action::mutation("bump", &handler.url).returns("Int")]);
    let answer = gateway.ask("mutation { bump bump }").await;
    assert!(message(&answer).contains("more than once"), "{answer}");
    assert!(handler.received().is_empty());
    assert_eq!(
        gateway.ask("mutation { a: bump b: bump }").await,
        json!({"data": {"a": 1, "b": 1}})
    );
    assert_eq!(handler.received().len(), 2);
}

// --------------------------------------------------------------- who may ask

#[tokio::test]
async fn a_role_that_is_not_named_sees_neither_the_field_nor_its_types() {
    let handler = stub::always(200, json!({"id": "1"})).await;
    let gateway = Gateway::with([
        person(&handler.url).roles(["reader"]),
        Action::mutation("paint", &handler.url)
            .argument("color", "Color")
            .returns("Any")
            .roles(["other"]),
    ]);
    let asking = |role| Asking {
        role,
        ..Asking::default()
    };
    let schema = "{ __schema { types { name } } }";
    for (role, has, has_not) in [
        (ADMIN, vec!["Person", "PersonInput", "Color", "Any"], vec![]),
        (
            Some("reader"),
            vec!["Person", "PersonInput", "Color", "Any"],
            vec![],
        ),
        (
            Some("other"),
            vec!["Color", "Any"],
            vec!["Person", "PersonInput"],
        ),
        (
            Some("nobody"),
            vec![],
            vec!["Person", "PersonInput", "Color", "Any"],
        ),
    ] {
        let answer = gateway.ask_as(asking(role), schema).await;
        let types: Vec<&str> = answer["data"]["__schema"]["types"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|ty| ty["name"].as_str())
            .collect();
        assert!(has.iter().all(|name| types.contains(name)), "{role:?}");
        assert!(!has_not.iter().any(|name| types.contains(name)), "{role:?}");
        let answer = gateway.ask_as(asking(role), "{ person { id } }").await;
        let may = matches!(role, Some("admin" | "reader"));
        assert_eq!(answer["errors"].is_null(), may, "{role:?}: {answer}");
        assert_eq!(handler.received().len(), usize::from(may), "{role:?}");
    }
}

/// One schema for everybody, so it is the request that is checked.
#[tokio::test]
async fn without_a_permission_document_a_caller_is_checked_when_it_asks() {
    let handler = stub::always(200, json!({"id": "1"})).await;
    let actions = Actions::new([person(&handler.url).roles(["reader"])], types()).unwrap();
    let gateway = Gateway::build(&actions, "{}").unwrap();
    for (role, may) in [
        (ADMIN, true),
        (Some("reader"), true),
        (Some("other"), false),
        (None, false),
    ] {
        let asking = Asking {
            role,
            ..Asking::default()
        };
        let answer = gateway.ask_as(asking, "{ person { id } }").await;
        assert_eq!(handler.received().len(), usize::from(may), "{role:?}");
        if !may {
            assert!(
                message(&answer).contains("not open to this role"),
                "{answer}"
            );
            assert_eq!(answer["errors"][0]["extensions"]["code"], "access-denied");
        }
    }
}

// ------------------------------------------------------------- configuration

#[tokio::test]
async fn a_scalar_of_the_tables_is_named_and_not_registered_again() {
    let handler = stub::always(200, json!("5b0e4a5c-1c0e-4b5e-9f0a-000000000000")).await;
    let action = || {
        Action::query("token", &handler.url)
            .argument("of", "uuid!")
            .argument("json", "JSON")
            .returns("uuid")
    };
    let json_type = || ScalarType::new("JSON").into();
    let of_tables = ScalarType::of_tables("uuid").into();
    let actions = Actions::new([action()], [of_tables, json_type()]).unwrap();
    let gateway = Gateway::build(&actions, PERMISSIONS).unwrap();
    let query = "query ($of: uuid!) { token(of: $of, json: {a: 1}) }";
    let answer = gateway.ask_with(query, json!({"of": "x"})).await;
    assert!(answer["data"]["token"].is_string(), "{answer}");

    let clash = Actions::new([action()], [ScalarType::new("uuid").into(), json_type()]).unwrap();
    let refused = Gateway::build(&clash, PERMISSIONS).err().unwrap();
    assert!(refused.contains("ScalarType::of_tables"), "{refused}");
}

#[tokio::test]
async fn a_field_that_a_table_has_stops_the_start() {
    let clash = Action::query("users", "http://localhost").returns("Int");
    let clash = Actions::new([clash], []).unwrap();
    let refused = Gateway::build(&clash, PERMISSIONS).err().unwrap();
    assert!(refused.contains("\"users\""), "{refused}");
}

#[test]
fn what_is_not_configured_correctly_is_refused() {
    let new = |action: Action| Actions::new([action], types()).err().map(|e| e.to_string());
    let good = || Action::query("a", "http://localhost/secret").returns("Int");
    assert_eq!(new(good()), None);
    for (action, expected) in [
        (Action::query("a", "http://localhost"), "no output type"),
        (
            Action::query("a-b", "http://localhost").returns("Int"),
            "GraphQL name",
        ),
        (
            Action::query("__a", "http://localhost").returns("Int"),
            "GraphQL name",
        ),
        (Action::query("a", "secret").returns("Int"), "handler"),
        (
            Action::query("a", "ftp://secret").returns("Int"),
            "http or https",
        ),
        (
            Action::query("a", "{{POSTRUST_ACTIONS_TEST_UNSET}}/x").returns("Int"),
            "POSTRUST_ACTIONS_TEST_UNSET",
        ),
        (
            Action::query("a", "http://{{X").returns("Int"),
            "never closed",
        ),
        (
            good().header_from_env("x", "POSTRUST_ACTIONS_TEST_UNSET"),
            "POSTRUST_ACTIONS_TEST_UNSET",
        ),
        (good().header("x y", "secret"), "header name"),
        (good().header("x", "sec\nret"), "header value"),
        (good().header("x", "a").header("X", "b"), "twice"),
        (good().header("content-type", "a"), "set by the server"),
        (good().returns("Nothing"), "\"Nothing\" is not declared"),
        (good().returns("PersonInput"), "cannot be answered"),
        (good().returns("[Int"), "not a GraphQL type"),
        (good().argument("p", "Person"), "input object is needed"),
        (good().argument("p", "Int").argument("p", "Int"), "twice"),
        (good().argument("1", "Int"), "valid name"),
        (good().timeout(Duration::ZERO), "timeout"),
        (good().timeout(Duration::from_secs(3601)), "timeout"),
        (good().max_response_bytes(0), "max_response_bytes"),
        (good().roles([" "]), "empty name"),
    ] {
        let message = new(action).unwrap_or_else(|| panic!("not refused: {expected}"));
        assert!(message.contains(expected), "{message}");
        assert!(!message.contains("secret"), "{message}");
    }
    let twice = [
        good(),
        Action::mutation("a", "http://localhost").returns("Int"),
    ];
    assert_eq!(
        Actions::new(twice, []).err(),
        Some(ConfigError::DuplicateAction("a".to_string()))
    );
    let endless = InputType::new("Endless").field("a", "Endless!").into();
    let action = good().argument("a", "Endless");
    assert!(matches!(
        Actions::new([action], [endless]).err(),
        Some(ConfigError::Schema(_))
    ));
}

#[test]
fn a_configuration_does_not_show_what_may_be_a_secret() {
    let action = Action::query("a", "http://user:secret@localhost").header("x", "secret");
    assert!(!format!("{action:?}").contains("secret"));
}

// ---------------------------------------------------- asynchronous actions
// Their schema and what is refused before the database is asked. The rest is
// in `tests/asynchronous.rs`.

#[tokio::test]
async fn an_asynchronous_action_has_an_id_and_a_result() {
    let gateway = Gateway::with([Action::asynchronous("later", "http://localhost")
        .argument("n", "Int!")
        .returns("[Person!]!")
        .roles(["reader"])]);
    let fields = "fields { name args { name type { kind ofType { name } } }
                  type { kind name ofType { kind name } } }";
    let query = format!(
        "{{ __schema {{ mutationType {{ {fields} }} queryType {{ {fields} }} }}
            __type(name: \"later\") {{ {fields} }} }}"
    );
    let named = |fields: &Value, name: &str| {
        let fields = fields["fields"].as_array().unwrap();
        fields.iter().find(|field| field["name"] == name).cloned()
    };
    for role in [ADMIN, Some("reader")] {
        let asking = Asking {
            role,
            ..Asking::default()
        };
        let answer = gateway.ask_as(asking, &query).await;
        let schema = &answer["data"]["__schema"];
        let call = named(&schema["mutationType"], "later").unwrap();
        assert_eq!(call["type"]["kind"], "NON_NULL");
        assert_eq!(call["type"]["ofType"]["name"], "uuid");
        assert_eq!(call["args"][0]["name"], "n");
        let result = named(&schema["queryType"], "later").unwrap();
        assert_eq!(
            result["type"],
            json!({"kind": "OBJECT", "name": "later", "ofType": null})
        );
        assert_eq!(
            result["args"],
            json!([{"name": "id", "type": {"kind": "NON_NULL", "ofType": {"name": "uuid"}}}])
        );
        let ty = &answer["data"]["__type"];
        for (name, kind) in [
            ("id", "NON_NULL"),
            ("created_at", "NON_NULL"),
            ("errors", "SCALAR"),
            // Nullable, whatever the action declares: there may be none yet.
            ("output", "LIST"),
        ] {
            assert_eq!(named(ty, name).unwrap()["type"]["kind"], kind, "{name}");
        }
    }
    let asking = Asking {
        role: Some("other"),
        ..Asking::default()
    };
    let answer = gateway
        .ask_as(asking, "{ __schema { types { name } } }")
        .await;
    assert!(!answer.to_string().contains("later"), "{answer}");
}

#[tokio::test]
async fn an_asynchronous_action_refuses_before_it_is_queued() {
    // No permission document, so that everybody sees the fields.
    let action = Action::asynchronous("later", "http://localhost")
        .argument("n", "Int")
        .returns("Int")
        .roles(["reader"]);
    let gateway = Gateway::build(&Actions::new([action], []).unwrap(), "{}").unwrap();
    let id = "4b2f6a55-0b1f-4d8a-9a3e-0d3b7c1f8e11";
    for role in [None, Some("other")] {
        for query in [
            "mutation { later }".to_string(),
            format!("{{ later(id: \"{id}\") {{ output }} }}"),
        ] {
            let asking = Asking {
                role,
                ..Asking::default()
            };
            let answer = gateway.ask_as(asking, &query).await;
            assert!(
                message(&answer).contains("not open to this role"),
                "{answer}"
            );
        }
    }
    let answer = gateway.ask("{ later(id: \"x\") { output } }").await;
    assert!(message(&answer).contains("uuid"), "{answer}");
    let answer = gateway.ask("mutation { later later }").await;
    assert!(message(&answer).contains("more than once"), "{answer}");
}

#[test]
fn a_type_in_the_way_of_a_result_is_refused() {
    let action = |name: &str| Action::asynchronous(name, "http://localhost").returns("Int");
    let object = |name: &str| -> CustomType { ObjectType::new(name).field("a", "Int").into() };
    for (name, ty) in [("later", "later"), ("later", "uuid"), ("later", "json")] {
        let refused = Actions::new([action(name)], [object(ty)]).err().unwrap();
        assert!(
            matches!(&refused, ConfigError::Type { name, .. } if name == ty),
            "{refused}"
        );
    }
    assert!(Actions::new([action("uuid")], []).is_err());
    // Declared as a scalar, it is what is needed.
    Actions::new([action("later")], [ScalarType::of_tables("uuid").into()]).unwrap();
}

#[test]
fn an_error_is_stored_as_hasura_shows_it() {
    let stored = |extensions: Value| crate::plugin::stored_error("no", extensions.as_object());
    let plain = json!({"error": "no", "path": "$", "code": "unexpected"});
    assert_eq!(stored(json!(null)), plain);
    assert_eq!(stored(json!({})), plain);
    assert_eq!(
        stored(json!({"code": "c"})),
        json!({"error": "no", "path": "$", "code": "c"})
    );
    assert_eq!(
        stored(json!({"code": "c", "left": 0})),
        json!({"error": "no", "path": "$", "code": "c",
               "extensions": {"code": "c", "left": 0}})
    );
}

#[test]
fn a_relationship_is_joined_on_fields_the_type_has() {
    use crate::{Action, Actions, CustomType, ObjectType, TableRelationship};
    let of = |relationship: TableRelationship| {
        let ty: CustomType = ObjectType::new("Pick")
            .field("note_id", "Int")
            .relationship(relationship)
            .into();
        Actions::new(
            [Action::query("pick", "http://localhost").returns("Pick")],
            [ty],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    };
    let note = || TableRelationship::object("note", "public", "notes");
    assert_eq!(of(note().on("note_id", "id")), Ok(()));
    for (wrong, said) in [
        (note(), "joined on no field"),
        (note().on("other", "id"), "no field \"other\""),
        (
            TableRelationship::array("note_id", "public", "notes").on("note_id", "id"),
            "a field of that name",
        ),
        (
            TableRelationship::object("__note", "public", "notes").on("note_id", "id"),
            "valid name",
        ),
    ] {
        let refused = of(wrong).unwrap_err();
        assert!(refused.contains(said), "{refused}");
    }
}

// ------------------------------------------------------------- transforms

#[tokio::test]
async fn a_request_goes_out_as_its_transform_has_it() {
    let handler = stub::always(200, json!({"id": "1"})).await;
    let action = person(&format!("{}/base?own=1", handler.url))
        .roles(["reader"])
        .forward_client_headers()
        .header("x-action-secret", "s3cret")
        .request_transform(
            RequestTransform::new()
                .method("PUT")
                .url(format!(
                    "{}/people/{{{{escapeUri($body.input.id)}}}}",
                    handler.url
                ))
                .query("as", "{{$session_variables['x-hasura-user-id']}}")
                .query("after", "{{$body.input?.after}}")
                .body("{\"id\": {{$body.input.id}}, \"from\": \"{{$base_url}}\"}")
                .header("x-user", "{{getSessionVariable(\"x-hasura-user-id\")}}")
                .header("x-tag", "ours")
                .remove_header("cookie")
                .remove_header("user-agent"),
        );
    let gateway = Gateway::with([action]);
    let asking = Asking {
        role: Some("reader"),
        session: &[("user_id", "42")],
        client: &[
            ("cookie", "a=1"),
            ("x_tag", "theirs"),
            ("x-other", "2"),
            ("x-hasura-admin-secret", "s"),
        ],
        ..Asking::default()
    };
    let answer = gateway
        .ask_as(asking, "{ person(id: \"a/b\") { id } }")
        .await;
    assert_eq!(answer, json!({"data": {"person": {"id": "1"}}}));
    let received = handler.only();
    assert_eq!(received.method, "PUT");
    assert_eq!(received.path, "/people/a%2Fb");
    assert_eq!(received.query.as_deref(), Some("as=42"));
    assert_eq!(
        received.body,
        json!({"id": "a/b", "from": format!("{}/base?own=1", handler.url)})
    );
    let headers = &received.headers;
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(headers["x-action-secret"], "s3cret");
    assert_eq!(headers["x-user"], "42");
    assert_eq!(headers["x-tag"], "ours");
    assert_eq!(headers["x-other"], "2");
    for name in ["cookie", "user-agent", "x_tag", "x-hasura-admin-secret"] {
        assert!(!headers.contains_key(name), "{name} went out");
    }
}

#[tokio::test]
async fn a_form_or_nothing_is_sent_in_place_of_json() {
    let handler = stub::always(200, json!(1)).await;
    let action = |name: &str, transform| {
        Action::query(name, &handler.url)
            .argument("name", "String")
            .returns("Int")
            .request_transform(transform)
    };
    let gateway = Gateway::with([
        action(
            "form",
            RequestTransform::new()
                .form("name", "{{$body.input.name}}")
                .form("no", "{{null}}")
                .header("content-type", "application/x-www-form-urlencoded"),
        ),
        action(
            "nothing",
            RequestTransform::new()
                .method("GET")
                .remove_body()
                .remove_header("content-type"),
        ),
    ]);
    gateway.ask("{ form(name: \"a b&c\") }").await;
    let received = handler.only();
    assert_eq!(received.text, "name=a%20b%26c");
    let content_type: Vec<_> = received.headers.get_all("content-type").iter().collect();
    assert_eq!(content_type, ["application/x-www-form-urlencoded"]);

    let answer = gateway.ask("{ nothing }").await;
    assert_eq!(answer, json!({"data": {"nothing": 1}}));
    let received = handler.only();
    assert_eq!(
        (received.method.as_str(), received.text.as_str()),
        ("GET", "")
    );
    assert!(!received.headers.contains_key("content-type"));
}

/// Whatever the status, and before anything is made of it.
#[tokio::test]
async fn an_answer_is_read_as_its_transform_has_it() {
    let handler = stub::start(|received| match received.path.as_str() {
        "/good" => (
            200,
            Vec::new(),
            json!({"people": [{"id": 1}, {"id": 2}]}).to_string(),
        ),
        "/refused" => (422, Vec::new(), json!({"error": "too young"}).to_string()),
        "/text" => (200, Vec::new(), "no JSON".to_string()),
        _ => (
            503,
            Vec::new(),
            json!({"message": "not for a client"}).to_string(),
        ),
    })
    .await;
    let action = |name: &str| {
        Action::query(name, format!("{}/{name}", handler.url))
            .returns("[Int!]")
            .response_transform(ResponseTransform::new().body(
                "{{ if $response.status == 422 }}
                     {\"message\": {{ $body.error }}, \"extensions\": {\"code\": \"age\"}}
                 {{ elif $body == null }} null
                 {{ else }} {{ range _, x := $body?.people ?? [] }} {{ x.id }} {{ end }} {{ end }}",
            ))
    };
    let gateway = Gateway::with(["good", "refused", "text", "broken"].map(action));
    let answer = gateway.ask("{ good }").await;
    assert_eq!(answer, json!({"data": {"good": [1, 2]}}));
    let answer = gateway.ask("{ refused }").await;
    assert_eq!(message(&answer), "too young");
    assert_eq!(answer["errors"][0]["extensions"]["code"], "age");
    let answer = gateway.ask("{ text }").await;
    assert_eq!(answer, json!({"data": {"text": null}}));
    // A 5xx is one whatever is made of it.
    let answer = gateway.ask("{ broken }").await;
    let expected = "action \"broken\": its handler's answer cannot be used";
    assert_eq!(message(&answer), expected);
}

#[tokio::test]
async fn a_template_that_fails_tells_the_client_only_that() {
    let handler = stub::always(200, json!({"secret": "hunter2"})).await;
    let action = |name: &str| Action::query(name, &handler.url).returns("Int");
    let gateway = Gateway::with([
        action("asked").request_transform(
            RequestTransform::new().body("$session_variables[$session_variables['x-hasura-role']]"),
        ),
        action("answered").response_transform(ResponseTransform::new().body("$body.secret.x")),
    ]);
    let answer = gateway.ask("{ asked }").await;
    assert_eq!(
        message(&answer),
        "action \"asked\": its request transform failed"
    );
    assert_eq!(answer["errors"][0]["extensions"]["code"], "unexpected");
    assert!(handler.received().is_empty());

    let answer = gateway.ask("{ answered }").await;
    assert_eq!(
        message(&answer),
        "action \"answered\": its response transform failed"
    );
    assert!(!answer.to_string().contains("hunter2"), "{answer}");
    assert_eq!(handler.received().len(), 1);
}

#[test]
fn a_bad_template_stops_the_start_and_says_where() {
    let action = Action::query("a", "http://localhost").returns("Int");
    let action = action.request_transform(RequestTransform::new().body("{\n  \"a\": }"));
    let Err(refused) = Actions::new([action], []) else {
        panic!("it was taken");
    };
    assert!(
        matches!(refused, ConfigError::Template { .. }),
        "{refused:?}"
    );
    let expected = "the request_transform.body of action \"a\" is not a usable template: \
                    line 2, column 8: ";
    assert!(refused.to_string().starts_with(expected), "{refused}");
}

// ------------------------------------------------- where a request may go

/// Refused by name when it is called, by address when the server starts, and
/// by what a transform makes of the URL. The client is told none of it.
#[tokio::test]
async fn a_handler_at_a_private_address_is_refused_where_that_is_asked_for() {
    let handler = stub::always(200, json!({"id": "1"})).await;
    let by_name = handler.url.replace("127.0.0.1", "localhost");
    assert_ne!(by_name, handler.url);

    let actions = Actions::new([person(&handler.url)], types()).unwrap();
    assert_eq!(actions.deny_private(false), Ok(()));
    let refused = actions.deny_private(true).unwrap_err();
    assert!(refused.contains("\"person\""), "{refused}");
    assert!(!refused.contains("127.0.0.1"), "{refused}");

    let to_loopback = RequestTransform::new().url(&handler.url);
    for action in [
        person(&by_name),
        person("https://handler.example.com/").request_transform(to_loopback),
    ] {
        let actions = Actions::new([action], types()).unwrap();
        let gateway = Gateway::build(&actions, PERMISSIONS).unwrap();
        actions.deny_private(false).unwrap();
        let answer = gateway.ask("{ person { id } }").await;
        assert_eq!(answer, json!({"data": {"person": {"id": "1"}}}));
        handler.only();

        actions.deny_private(true).unwrap();
        let answer = gateway.ask("{ person { id } }").await;
        assert_eq!(
            message(&answer),
            "action \"person\": its handler could not be called"
        );
        assert!(!answer.to_string().contains("127.0.0.1"), "{answer}");
        assert_eq!(handler.received().len(), 0);
    }
}
