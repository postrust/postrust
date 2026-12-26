//! Relationships from a table's rows, without a table: the rows are made up
//! and handed to the resolver as the server hands it a row's columns.
//! `tests/server.rs` has the rows of a database.

use super::*;
use crate::introspection::Model;
use crate::plugin::Remote;
use crate::{resolve, types, RemoteRelationship};
use postrust_server::graphql::async_graphql::dynamic::{
    Field, FieldFuture, FieldValue, Object, Schema, TypeRef,
};
use postrust_server::graphql::async_graphql::Response;
use pretty_assertions::assert_eq;
use std::collections::BTreeSet;

const ROWS: &str = "{ rows { user { id name } } }";

/// `rows { user }`, by a column of the row.
fn user_by(column: &str) -> RemoteRelationship {
    RemoteRelationship::new("public", "rows", "user", "user").column("id", column)
}

fn ids(ids: impl IntoIterator<Item = u32>) -> Vec<Value> {
    ids.into_iter().map(|id| json!({ "user_id": id })).collect()
}

struct Rows {
    schema: Schema,
    remote: Arc<Remote>,
}

impl Rows {
    async fn of(config: RemoteSchema, rows: Vec<Value>) -> Self {
        Self::for_role(config, None, rows).await
    }

    /// `rows`, and `groups { rows }` with a few rows in each.
    async fn for_role(config: RemoteSchema, role: Option<&str>, rows: Vec<Value>) -> Self {
        let plugin = RemoteSchemas::new([config]).unwrap();
        plugin.load().await.unwrap();
        let (remote, model) = plugin.served_to(role);
        let list = |rows: &[Value]| {
            FieldValue::list(
                rows.iter()
                    .map(|row| FieldValue::owned_any(row.clone()))
                    .collect::<Vec<_>>(),
            )
        };

        let mut row = Object::new("Row");
        for relationship in &remote.config.relationships {
            let bound = Arc::new(relationship.bind(&model).unwrap());
            let (remote, model) = (Arc::clone(&remote), Arc::clone(&model));
            let (ty, args) = (model.local_ref(&bound.ty), Arc::clone(&bound));
            let of = Arc::clone(&model);
            let field = Field::new(&relationship.name, ty, move |ctx| {
                let row = ctx.parent_value.downcast_ref::<Value>().unwrap();
                let columns = bound
                    .columns
                    .iter()
                    .filter_map(|name| Some((name.clone(), row.get(name)?.clone())))
                    .collect();
                resolve::related(
                    Arc::clone(&remote),
                    Arc::clone(&model),
                    Arc::clone(&bound),
                    columns,
                    ctx,
                )
            });
            row = row.field(types::related(&of, &args, field));
        }
        let groups: Vec<Value> = rows.chunks(3).map(|rows| json!(rows)).collect();
        let group = Object::new("Group").field(Field::new(
            "rows",
            TypeRef::named_nn_list_nn("Row"),
            move |ctx| {
                let rows = ctx.parent_value.downcast_ref::<Value>().unwrap();
                FieldFuture::Value(Some(list(rows.as_array().unwrap())))
            },
        ));
        let query = Object::new("Q")
            .field(Field::new(
                "rows",
                TypeRef::named_nn_list_nn("Row"),
                move |_| FieldFuture::Value(Some(list(&rows))),
            ))
            .field(Field::new(
                "groups",
                TypeRef::named_nn_list_nn("Group"),
                move |_| FieldFuture::Value(Some(list(&groups))),
            ));
        let schema = types::types(&remote, &model, Default::default())
            .into_iter()
            .fold(Schema::build("Q", None, None), |schema, ty| {
                schema.register(ty)
            })
            .register(row)
            .register(group)
            .register(query)
            .finish()
            .unwrap();
        Rows { schema, remote }
    }

    async fn ask_as(&self, role: Option<&str>, user: &str, query: &str) -> Response {
        self.ask_with(role, user, query, json!({})).await
    }

    async fn ask_with(
        &self,
        role: Option<&str>,
        user: &str,
        query: &str,
        variables: Value,
    ) -> Response {
        let context = GraphQLContext::new(
            sqlx::PgPool::connect_lazy("postgres://nobody@127.0.0.1:1/nowhere").unwrap(),
            Default::default(),
            postrust_auth::AuthResult {
                role: "authenticator".to_string(),
                claims: Default::default(),
            },
        )
        .with_identity(role.map(str::to_string), false)
        .with_session([("user_id".to_string(), user.to_string())].into());
        let variables = serde_json::from_str::<Variables>(&variables.to_string()).unwrap();
        self.schema
            .execute(Request::new(query).variables(variables).data(context))
            .await
    }

    async fn ask(&self, query: &str) -> Response {
        self.ask_as(ADMIN, "1", query).await
    }
}

/// The data of an answer without errors.
fn data(response: Response) -> Value {
    assert!(response.errors.is_empty(), "{:?}", response.errors);
    response.data.into_json().unwrap()
}

fn messages(response: &Response) -> Vec<&str> {
    response.errors.iter().map(|e| e.message.as_str()).collect()
}

// ------------------------------------------------------------------ batching

#[tokio::test]
async fn the_rows_of_a_request_are_one_request_to_the_remote() {
    let remote = stub::start().await;
    let config = || RemoteSchema::new("stub", &remote.url).relationship(user_by("user_id"));
    // Few and many: the lists are driven differently from thirty on.
    for count in [1, 5, 90] {
        let rows = Rows::of(config(), ids(1..=count)).await;
        remote.received();
        for (query, at) in [
            (ROWS, "/rows"),
            ("{ groups { rows { user { id name } } } }", "/groups"),
        ] {
            let answer = data(rows.ask(query).await);
            let users: Vec<Value> = match at {
                "/rows" => answer["rows"].as_array().unwrap().clone(),
                _ => answer["groups"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|group| group["rows"].as_array().unwrap().clone())
                    .collect(),
            };
            let expected: Vec<Value> = (1..=count)
                .map(|id| json!({"user": {"id": id.to_string(), "name": format!("user {id}")}}))
                .collect();
            assert_eq!(users, expected);
            assert_eq!(remote.received().len(), 1, "{count} rows: {query}");
        }
    }
}

/// Also on a runtime with more than one thread, where others get in between.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_request_whatever_else_the_runtime_is_doing() {
    let remote = stub::start().await;
    let config = RemoteSchema::new("stub", &remote.url).relationship(user_by("user_id"));
    let rows = Arc::new(Rows::of(config, ids(1..=60)).await);
    remote.received();
    let asked = (0..20).map(|_| {
        let rows = Arc::clone(&rows);
        tokio::spawn(async move { data(rows.ask(ROWS).await) })
    });
    for answer in futures::future::join_all(asked).await {
        assert_eq!(answer.unwrap()["rows"][59]["user"]["id"], "60");
    }
    assert_eq!(remote.received().len(), 20, "one for each client's request");
}

#[tokio::test]
async fn equal_rows_are_looked_up_once_and_null_ones_not_at_all() {
    let remote = stub::start().await;
    let config = RemoteSchema::new("stub", &remote.url).relationship(user_by("user_id"));
    let rows = Rows::of(
        config,
        vec![
            json!({"user_id": 4}),
            json!({"user_id": null}),
            json!({"user_id": 4}),
            json!({"user_id": 0}),
            json!({"user_id": 5}),
        ],
    )
    .await;
    remote.received();
    let answer = data(rows.ask("{ rows { user { id } } }").await);
    assert_eq!(
        answer["rows"],
        json!([{"user": {"id": "4"}}, {"user": null}, {"user": {"id": "4"}},
               {"user": null}, {"user": {"id": "5"}}])
    );
    let received = remote.received();
    assert_eq!(received.len(), 1);
    assert_eq!(
        received[0].body["variables"],
        json!({"postrust__0_0": "4", "postrust__1_0": "0", "postrust__2_0": "5"})
    );

    // Many alike do not look like the end of the list.
    let config = RemoteSchema::new("stub", &remote.url).relationship(user_by("user_id"));
    let alike = Rows::of(config, ids((0..90).map(|row| 1 + row / 40))).await;
    remote.received();
    for query in [ROWS, "{ groups { rows { user { id } } } }"] {
        data(alike.ask(query).await);
        let received = remote.received();
        assert_eq!(received.len(), 1, "{query}");
        assert_eq!(received[0].body["variables"].as_object().unwrap().len(), 3);
    }

    let config = RemoteSchema::new("stub", &remote.url).relationship(user_by("user_id"));
    let nobody = Rows::of(config, vec![json!({"user_id": null})]).await;
    remote.received();
    assert_eq!(
        data(nobody.ask(ROWS).await),
        json!({"rows": [{"user": null}]})
    );
    assert!(remote.received().is_empty());
}

#[tokio::test]
async fn a_large_batch_is_split() {
    let remote = stub::start().await;
    let config = RemoteSchema::new("stub", &remote.url)
        .relationship(user_by("user_id"))
        .batch_size(10);
    let rows = Rows::of(config, ids(1..=95)).await;
    remote.received();
    let answer = data(rows.ask(ROWS).await);
    for id in 1..=95 {
        assert_eq!(answer["rows"][id - 1]["user"]["id"], id.to_string());
    }
    let received = remote.received();
    assert_eq!(received.len(), 10);
    for request in received {
        assert!(request.body["variables"].as_object().unwrap().len() <= 10);
    }
}

/// What is asked for differs, so one request cannot be for both.
#[tokio::test]
async fn two_selections_of_a_relationship_do_not_mix() {
    let remote = stub::start().await;
    let config = RemoteSchema::new("stub", &remote.url).relationship(user_by("user_id"));
    let rows = Rows::of(config, ids(1..=4)).await;
    remote.received();
    let answer = data(
        rows.ask("{ rows { a: user { id } b: user { x: name } } more: rows { user { id } } }")
            .await,
    );
    assert_eq!(
        answer["rows"][3],
        json!({"a": {"id": "4"}, "b": {"x": "user 4"}})
    );
    assert_eq!(answer["more"][3], json!({"user": {"id": "4"}}));
    // `a` and that under `more` are the same question.
    assert_eq!(remote.received().len(), 2);
}

/// Two callers asking the same thing at the same moment, in one task and in
/// several. Each goes with its own session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_clients_never_share_a_request() {
    let remote = stub::start().await;
    let config = RemoteSchema::new("stub", &remote.url)
        .send_session_variables()
        .relationship(user_by("user_id"))
        .roles(["reader"]);
    let rows = Arc::new(Rows::of(config, ids(1..=40)).await);
    remote.received();

    let clients: Vec<String> = (0..25).map(|client| format!("client-{client}")).collect();
    let together = clients
        .iter()
        .map(|client| rows.ask_as(Some("reader"), client, ROWS));
    for answer in futures::future::join_all(together).await {
        assert_eq!(data(answer)["rows"][39]["user"]["id"], "40");
    }
    let apart = clients.iter().map(|client| {
        let (rows, client) = (Arc::clone(&rows), client.clone());
        tokio::spawn(async move { rows.ask_as(Some("reader"), &client, ROWS).await })
    });
    for answer in futures::future::join_all(apart).await {
        assert_eq!(data(answer.unwrap())["rows"][39]["user"]["id"], "40");
    }

    let received = remote.received();
    assert_eq!(received.len(), 50);
    let mut callers: Vec<&str> = received
        .iter()
        .map(|request| request.headers["x-hasura-user-id"].to_str().unwrap())
        .collect();
    callers.sort_unstable();
    let mut expected: Vec<&str> = clients.iter().chain(&clients).map(String::as_str).collect();
    expected.sort_unstable();
    assert_eq!(callers, expected);
    for request in &received {
        assert_eq!(request.body["variables"].as_object().unwrap().len(), 40);
    }
}

/// A client that goes away, at any point, leaves nobody waiting and nothing
/// behind.
#[tokio::test]
async fn an_abandoned_request_does_not_hold_up_another() {
    use futures::FutureExt;

    let remote = stub::start().await;
    let config = RemoteSchema::new("stub", &remote.url).relationship(user_by("user_id"));
    let rows = Rows::of(config, ids(1..=5)).await;
    for polls in 1..6 {
        let mut abandoned = Box::pin(rows.ask(ROWS));
        for _ in 0..polls {
            if abandoned.as_mut().now_or_never().is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
        drop(abandoned);
        let answer = tokio::time::timeout(Duration::from_secs(5), rows.ask(ROWS))
            .await
            .expect("it waited for somebody who left");
        assert_eq!(data(answer)["rows"][4]["user"]["id"], "5");
    }
    assert_eq!(rows.remote.lookups.operations(), 1, "only the last one's");
}

// --------------------------------------------------------- what is asked for

#[tokio::test]
async fn other_arguments_are_the_clients_and_those_given_are_not() {
    let remote = stub::start().await;
    let config = RemoteSchema::new("stub", &remote.url)
        .type_prefix("S_")
        .relationship(
            RemoteRelationship::new("public", "rows", "said", "echo")
                .column("text", "label")
                .column("number", "amount")
                .value("color", "GREEN")
                .template(
                    "point",
                    &json!({"x": "$user_id", "color": "RED", "next": {"x": 1, "label": "$label"}}),
                ),
        );
    let rows = Rows::of(
        config,
        vec![
            json!({"user_id": 1, "label": "a\"}) { x", "amount": "2"}),
            json!({"user_id": 2, "label": "$x", "amount": 3}),
        ],
    )
    .await;
    remote.received();
    let answer = rows
        .ask_with(
            ADMIN,
            "1",
            "query ($any: S_Json, $x: Int!) {
               rows { said(any: $any, points: [{x: $x}]) } }",
            json!({"any": {"k": [1]}, "x": 7}),
        )
        .await;
    let said = |row: usize, label: &str, amount: usize| {
        json!({"said": {
            "text": label, "number": amount, "color": "GREEN", "any": {"k": [1]},
            "points": [{"x": 7}],
            "point": {"x": row, "color": "RED", "next": {"x": 1, "label": label}}}})
    };
    assert_eq!(
        data(answer)["rows"],
        json!([said(1, "a\"}) { x", 2), said(2, "$x", 3)])
    );
    assert_eq!(remote.received().len(), 1);

    let sdl = rows.schema.sdl();
    let line = sdl.lines().find(|line| line.contains("said(")).unwrap();
    assert!(
        line.contains("any: S_Json") && line.contains("points:"),
        "{line}"
    );
    for gone in ["text", "number", "color", "point:"] {
        assert!(!line.contains(gone), "{gone}: {line}");
    }
    let refused = rows.ask(r#"{ rows { said(text: "mine") } }"#).await;
    assert!(!refused.errors.is_empty());
    // A variable cannot stand in for a row's.
    let refused = rows
        .ask_with(
            ADMIN,
            "1",
            "query ($postrust__0_0: S_Json) { rows { said(any: $postrust__0_0) } }",
            json!({"postrust__0_0": 1}),
        )
        .await;
    assert!(messages(&refused)[0].contains("kept for this server"));
    assert!(remote.received().is_empty());
}

/// The types of PostgreSQL in those of GraphQL. The numbers are looked at here
/// because the stub's server refuses a fraction in a variable of type `Float`.
#[tokio::test]
async fn a_columns_value_becomes_what_the_argument_takes() {
    let remote = stub::start().await;
    let plugin = RemoteSchemas::new([RemoteSchema::new("stub", &remote.url)]).unwrap();
    plugin.load().await.unwrap();
    let (_, model) = plugin.served_to(None);
    let wrapped = json!({"$serde_json::private::Number": "1.50"});
    for (argument, column, sent) in [
        ("number", json!("2.250"), Some("2.250")),
        (
            "number",
            serde_json::from_str("1.50").unwrap(),
            Some("1.50"),
        ),
        ("number", wrapped.clone(), Some("1.50")),
        ("number", json!("NaN"), None),
        ("text", json!(5), Some("\"5\"")),
        ("text", wrapped, Some("\"1.50\"")),
        ("color", json!("RED"), Some("\"RED\"")),
        ("any", json!({"a": [1, null]}), Some(r#"{"a":[1,null]}"#)),
    ] {
        let bound = RemoteRelationship::new("public", "rows", "said", "echo")
            .column(argument, "c")
            .bind(&model)
            .unwrap();
        let values = bound.values(&model, &[("c".to_string(), column.clone())]);
        let values = values.ok().map(|values| values.unwrap()[0].to_string());
        assert_eq!(values.as_deref(), sent, "{argument}: {column}");
    }
}

#[tokio::test]
async fn fragments_and_abstract_types_work_as_at_the_root() {
    let remote = stub::start().await;
    let config = RemoteSchema::new("stub", &remote.url)
        .type_prefix("S_")
        .relationship(
            RemoteRelationship::new("public", "rows", "node", "node").column("id", "node"),
        )
        .relationship(RemoteRelationship::new(
            "public", "rows", "things", "things",
        ));
    let rows = Rows::of(config, vec![json!({"node": "p1"}), json!({"node": "u"})]).await;
    remote.received();
    let answer = rows
        .ask(
            "{ rows { node { __typename id ...P } things { ... on S_User { name } } } }
             fragment P on S_Pet { sound }",
        )
        .await;
    let things = json!([{"name": "user 1"}, {}]);
    assert_eq!(
        data(answer)["rows"],
        json!([
            {"node": {"__typename": "S_Pet", "id": "p1", "sound": "woof"}, "things": things},
            {"node": {"__typename": "S_User", "id": "1"}, "things": things}
        ])
    );
    let received = remote.received();
    assert_eq!(received.len(), 2);
    // Without a column every row asks the same.
    assert!(received
        .iter()
        .any(|request| request.query().matches("things").count() == 1));
}

#[tokio::test]
async fn a_field_further_down_is_answered_in_its_own_type() {
    let remote = stub::start().await;
    let nested = |last: RemoteRelationship| {
        RemoteSchema::new("stub", &remote.url)
            .type_prefix("S_")
            .relationship(last)
    };
    let config = nested(
        RemoteRelationship::new("public", "rows", "friend", "again")
            .then("user")
            .column("id", "user_id")
            .then("friend"),
    );
    let rows = Rows::of(config, ids([1, 0, 3])).await;
    remote.received();
    let answer = data(
        rows.ask(r#"{ rows { friend(id: "8") { __typename id } } }"#)
            .await,
    );
    let friend = json!({"friend": {"__typename": "S_User", "id": "8"}});
    // Null halfway is null.
    assert_eq!(answer["rows"], json!([friend, {"friend": null}, friend]));
    assert_eq!(remote.received().len(), 1);
}

// ------------------------------------------------------------------- failure

const TWO: &str = r#"{"data": {"r0": {"id": "1"}, "r1": null, "r2": {"id": "3"}},
    "errors": [{"message": "not yours", "path": ["r1"]},
               {"message": "nor this", "path": ["r1", "name"]}]}"#;

async fn answered_with(status: u16, body: &str) -> Rows {
    // Asked for its schema first.
    let remote = stub::start().await;
    let schema: Value = reqwest::Client::new()
        .post(&remote.url)
        .json(&json!({ "query": crate::introspection::QUERY }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let url = stub::scripted(vec![
        (200, vec![], schema.to_string()),
        (status, vec![], body.to_string()),
    ])
    .await;
    let config = RemoteSchema::new("stub", url).relationship(user_by("user_id"));
    Rows::of(config, ids(1..=3)).await
}

#[tokio::test]
async fn an_error_on_one_row_is_that_rows() {
    for status in [200, 400] {
        let rows = answered_with(status, TWO).await;
        let answer = rows.ask("{ rows { user { id } } }").await;
        assert_eq!(messages(&answer), ["not yours", "nor this"]);
        assert_eq!(
            answer.data.clone().into_json().unwrap()["rows"],
            json!([{"user": {"id": "1"}}, {"user": null}, {"user": {"id": "3"}}])
        );
        let code = &answer.errors[0].extensions.as_ref().unwrap().get("code");
        assert_eq!(
            serde_json::to_value(code).unwrap(),
            json!("remote-schema-error")
        );
        // As the server answers it: Hasura has no data beside an error.
        let answer = hasura::envelope(answer);
        assert!(answer.get("data").is_none());
        assert_eq!(
            answer["errors"][0]["extensions"]["path"],
            json!("$.selectionSet.rows.selectionSet.user")
        );
    }
}

#[tokio::test]
async fn an_error_that_does_not_say_whose_it_is_fails_all_once() {
    let nowhere = r#"{"data": {"r0": {"id": "1"}, "r1": null, "r2": null},
        "errors": [{"message": "one of them"}]}"#;
    let elsewhere = r#"{"data": {"r0": {"id": "1"}, "r1": null, "r2": null},
        "errors": [{"message": "one of them", "path": ["user"]}]}"#;
    let nothing = r#"{"errors": [{"message": "one of them"}]}"#;
    for (status, body, said) in [
        (200, nowhere, "one of them"),
        (200, elsewhere, "one of them"),
        (400, nothing, "one of them"),
        (500, "oops", "status 500"),
        (
            500,
            r#"{"data": {"r0": null, "r1": null, "r2": null}}"#,
            "status 500",
        ),
        (200, "oops", "not a GraphQL response"),
        (200, "{}", "neither data nor errors"),
        (200, r#"{"data": {"r0": null, "r1": null}}"#, "missing"),
        (
            200,
            r#"{"data": {"r0": 1, "r1": null, "r2": null}}"#,
            "not an object",
        ),
    ] {
        let rows = answered_with(status, body).await;
        let answer = rows.ask("{ rows { user { id } } }").await;
        let messages = messages(&answer);
        assert_eq!(messages.len(), 1, "{body}: {messages:?}");
        assert!(messages[0].contains(said), "{body}: {messages:?}");
    }
}

/// This remote gives no data at all when one field fails.
#[tokio::test]
async fn a_row_is_told_when_anothers_error_left_it_without_an_answer() {
    let remote = stub::start().await;
    let config = RemoteSchema::new("stub", &remote.url).relationship(user_by("user_id"));
    let rows = Rows::of(config, ids([1, 666])).await;
    let answer = rows.ask(ROWS).await;
    assert!(
        messages(&answer).iter().all(|e| e.contains("no such user")),
        "{answer:?}"
    );
}

/// One bad value would fail the request, so it is not sent.
#[tokio::test]
async fn a_value_that_does_not_fit_is_not_sent_or_repeated() {
    let remote = stub::start().await;
    for (argument, value) in [
        ("color", json!("BLUE")),
        ("number", json!("SECRET")),
        ("text", json!(true)),
        ("text", json!({"SECRET": 1})),
    ] {
        let config = RemoteSchema::new("stub", &remote.url).relationship(
            RemoteRelationship::new("public", "rows", "said", "echo").column(argument, "c"),
        );
        let rows = Rows::of(config, vec![json!({ "c": value })]).await;
        remote.received();
        let answer = rows.ask("{ rows { said } }").await;
        let messages = messages(&answer);
        assert!(messages[0].contains("does not fit"), "{messages:?}");
        assert!(!messages[0].contains("SECRET") && !messages[0].contains("BLUE"));
        assert!(remote.received().is_empty());
    }
}

// -------------------------------------------------------------------- access

/// Everyone is answered from one schema where there is no permission document.
#[tokio::test]
async fn a_stranger_is_refused_before_anything_is_sent() {
    let remote = stub::start().await;
    let config = || {
        RemoteSchema::new("stub", &remote.url)
            .relationship(user_by("user_id"))
            .roles(["reader"])
            .role_schema(
                "customer",
                "schema { query: Upstream } type Upstream { user(id: ID!): User }
                 type User { id: ID! }",
            )
    };
    let rows = Rows::of(config(), ids(1..=3)).await;
    remote.received();
    for role in [None, Some("other"), Some("customer")] {
        let answer = rows.ask_as(role, "1", ROWS).await;
        assert!(messages(&answer)[0].contains("not open to this role"));
    }
    assert!(remote.received().is_empty());
    for role in [ADMIN, Some("reader")] {
        data(rows.ask_as(role, "1", ROWS).await);
    }

    // And the part of one role is no other's, an administrator's included.
    let rows = Rows::for_role(config(), Some("customer"), ids(1..=3)).await;
    remote.received();
    let query = "{ rows { user { id } } }";
    for role in [None, ADMIN, Some("reader")] {
        let answer = rows.ask_as(role, "1", query).await;
        assert!(messages(&answer)[0].contains("not open to this role"));
    }
    assert!(remote.received().is_empty());
    data(rows.ask_as(Some("customer"), "1", query).await);
    assert!(!rows
        .ask_as(Some("customer"), "1", ROWS)
        .await
        .errors
        .is_empty());
}

#[tokio::test]
async fn a_roles_presets_go_with_what_the_relationship_gives() {
    let remote = stub::start().await;
    let config = RemoteSchema::new("stub", &remote.url)
        .relationship(
            RemoteRelationship::new("public", "rows", "said", "echo").column("number", "user_id"),
        )
        .role_schema(
            "customer",
            r#"schema { query: Upstream } scalar Json
               type Upstream { echo(number: Float, any: Json,
                                    text: String @preset(value: "x-hasura-user-id")): Json }"#,
        );
    let rows = Rows::for_role(config, Some("customer"), ids([1, 2])).await;
    remote.received();
    let answer = rows
        .ask_as(Some("customer"), "me", "{ rows { said(any: 5) } }")
        .await;
    assert_eq!(
        data(answer)["rows"],
        json!([{"said": {"number": 1, "any": 5, "text": "me"}},
               {"said": {"number": 2, "any": 5, "text": "me"}}])
    );
    assert_eq!(remote.received().len(), 1);
}

/// The model `role` has of the stub, and the reasons a relationship has not to
/// be in it.
async fn part(sdl: &str) -> Arc<Model> {
    let remote = stub::start().await;
    let config = RemoteSchema::new("stub", &remote.url).role_schema("customer", sdl);
    let plugin = RemoteSchemas::new([config]).unwrap();
    plugin.load().await.unwrap();
    plugin.served_to(Some("customer")).1
}

#[tokio::test]
async fn a_role_whose_part_does_not_have_all_of_it_does_not_get_it() {
    let refused = |model: &Model, relationship: RemoteRelationship| {
        relationship.bind(model).map(|_| ()).unwrap_err()
    };
    let model = part(
        r#"schema { query: Upstream } scalar Json enum Color { RED }
           type Upstream { user(id: ID! @preset(value: "x-hasura-user-id")): User
                           echo(color: Color): Json }
           type User { id: ID! }"#,
    )
    .await;
    // The preset is the role's limit. A column does not take its place.
    let e = refused(&model, user_by("user_id"));
    assert!(e.contains("@preset"), "{e}");
    assert!(user_by("user_id").is_offered(&model));
    let echo = || RemoteRelationship::new("public", "rows", "said", "echo");
    let e = refused(&model, echo().column("text", "a"));
    assert!(e.contains("no argument"), "{e}");
    let e = refused(&model, echo().value("color", "GREEN"));
    assert!(e.contains("does not fit") && !e.contains("GREEN"), "{e}");
    let numbers = RemoteRelationship::new("public", "rows", "n", "numbers");
    assert!(!numbers.is_offered(&model));
    refused(&model, numbers);
    echo().value("color", "RED").bind(&model).unwrap();
}

// --------------------------------------------------------------- declaration

#[tokio::test]
async fn a_relationship_that_does_not_fit_stops_the_start_and_is_named() {
    let remote = stub::start().await;
    let to = |field: &str| RemoteRelationship::new("public", "rows", "rel", field);
    for (relationship, said) in [
        (to("nothing"), "no field Upstream.nothing"),
        (to("rename"), "no field"),
        (to("user").column("nothing", "a"), "no argument"),
        (to("user").value("id", Value::Null), "null is not a ID!"),
        (to("echo").column("point", "a"), "is an input object"),
        (to("echo").template("color", &json!(["$a"])), "not a list"),
        (
            to("echo").template("color", &json!({"a": "$a"})),
            "not an input object",
        ),
        (
            to("echo").template("point", &json!({"z": "$a"})),
            "no field \"z\"",
        ),
        (
            to("echo").template("point", &json!({"y": "$a"})),
            "needs the field \"x\"",
        ),
        (to("echo").value("number", "SECRET"), "not a value of type"),
        (to("echo").value("point", json!({"x": "SECRET"})), "Int"),
        (to("user").then("name"), "needs the argument \"id\""),
        (to("things").then("id"), "not one object"),
        (to("numbers").then("id"), "not one object"),
        (to("again").then("nothing"), "no field Upstream.nothing"),
    ] {
        let config = || RemoteSchema::new("stub", &remote.url).relationship(relationship.clone());
        let plugin = RemoteSchemas::new([config()]).unwrap();
        let refused = plugin.load().await.err().unwrap().to_string();
        assert!(
            refused.contains(said)
                && refused.contains("\"stub\"")
                && refused.contains("public.rows.rel"),
            "{said}: {refused}"
        );
        assert!(!refused.contains("SECRET"), "{refused}");
        // The rest of a remote that may be away is served.
        let plugin = RemoteSchemas::new([config().start_without_it()]).unwrap();
        plugin.load().await.unwrap();
        assert!(plugin.remotes().missing().is_empty());
        let gateway = Gateway::build(&plugin, PERMISSIONS).unwrap();
        assert_eq!(
            gateway.ask("{ numbers }").await,
            json!({"data": {"numbers": [1, null, 3]}})
        );
    }
}

#[test]
fn a_relationship_that_cannot_be_one_is_refused_without_repeating_secrets() {
    let to = |name: &str| RemoteRelationship::new("public", "rows", name, "user");
    let remote = |name: &str| RemoteSchema::new(name, "https://example.com");
    for remotes in [
        vec![remote("a").relationship(to("not a name"))],
        vec![remote("a").relationship(to("__a"))],
        vec![remote("a").relationship(RemoteRelationship::new("public", "", "a", "user"))],
        vec![remote("a").relationship(to("a").column("id", ""))],
        vec![remote("a").relationship(to("a").template("id", &json!("$")))],
        vec![remote("a").relationship(to("a").value("id", "SECRET").column("id", "b"))],
        vec![remote("a").relationship(to("a")).relationship(to("a"))],
        vec![
            remote("a").relationship(to("a")),
            remote("b").relationship(to("a")),
        ],
    ] {
        let refused = RemoteSchemas::new(remotes).err().unwrap();
        assert!(
            matches!(refused, ConfigError::Relationship { .. }),
            "{refused}"
        );
        assert!(!refused.to_string().contains("SECRET"), "{refused}");
    }
    assert!(RemoteSchemas::new([remote("a").batch_size(0)]).is_err());
    let shown = format!(
        "{:?}",
        remote("a").relationship(to("a").value("id", "SECRET"))
    );
    assert!(!shown.contains("SECRET"), "{shown}");
}

/// On the server's own types: the whole goes to an administrator and a listed
/// role, and a role that may use nothing of the remote sees no field.
#[tokio::test]
async fn the_field_is_on_the_tables_type_for_those_who_may_use_the_remote() {
    let remote = stub::start().await;
    let gateway = Gateway::with([RemoteSchema::new("stub", &remote.url)
        .relationship(
            RemoteRelationship::new("public", "users", "account", "user").column("id", "id"),
        )
        .roles(["reader"])])
    .await;
    let query = r#"{ __type(name: "users") { fields { name } } }"#;
    let mut having = BTreeSet::new();
    for role in ["admin", "reader", "other"] {
        let answer = gateway.ask_as(Some(role), query, json!({})).await;
        assert!(answer["data"]["__type"].is_object(), "{role}: {answer}");
        if answer.to_string().contains("\"account\"") {
            having.insert(role);
        }
    }
    assert_eq!(having, BTreeSet::from(["admin", "reader"]));
}
