//! A GraphQL server to be the remote, in this process and on a port of its
//! own. It executes what it is sent with async-graphql, so a query rewritten
//! wrongly is refused here as a real server would refuse it.

#![allow(dead_code)]

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use postrust_server::graphql::async_graphql::dynamic::*;
use postrust_server::graphql::async_graphql::{Error, Request, Value as ConstValue};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A request the remote was sent.
#[derive(Clone, Debug)]
pub struct Received {
    pub headers: HeaderMap,
    pub body: Value,
}

impl Received {
    pub fn query(&self) -> &str {
        self.body["query"].as_str().unwrap()
    }
}

#[derive(Clone)]
pub struct Remote {
    pub url: String,
    received: Arc<Mutex<Vec<Received>>>,
    /// How many times `rename` ran.
    pub renamed: Arc<AtomicUsize>,
}

impl Remote {
    /// What was sent since the introspection query, or the last call.
    pub fn received(&self) -> Vec<Received> {
        let mut all = self.received_with_introspection();
        all.retain(|request| !request.query().contains("IntrospectionQuery"));
        all
    }

    pub fn received_with_introspection(&self) -> Vec<Received> {
        std::mem::take(&mut *self.received.lock().unwrap())
    }
}

type Row = Value;

fn row(ctx: &ResolverContext<'_>) -> Row {
    ctx.parent_value
        .downcast_ref::<Row>()
        .cloned()
        .unwrap_or(Value::Null)
}

fn user(id: &str) -> Row {
    json!({"is": "User", "id": id, "name": format!("user {id}"), "favorite": "RED", "rank": 7})
}

fn pet() -> Row {
    json!({"is": "Pet", "id": "p1", "sound": "woof"})
}

/// A field read out of its parent's row.
fn column(name: &'static str, ty: TypeRef) -> Field {
    Field::new(name, ty, move |ctx| {
        let value = row(&ctx)[name].clone();
        FieldFuture::new(async move { Ok(Some(ConstValue::from_json(value)?)) })
    })
}

fn typed<'a>(row: Row) -> FieldValue<'a> {
    let is = row["is"].as_str().unwrap().to_string();
    FieldValue::owned_any(row).with_type(is)
}

fn arg(ctx: &ResolverContext<'_>, name: &str) -> Value {
    ctx.args
        .get(name)
        .map(|value| value.as_value().clone().into_json().unwrap())
        .unwrap_or(Value::Null)
}

/// `Upstream` and `UpstreamMutation` rather than the usual names, so that a
/// test finds a root type that was assumed to be called `Query`.
fn schema(renamed: Arc<AtomicUsize>) -> Schema {
    let color = Enum::new("Color").item("RED").item("GREEN");
    let point = InputObject::new("PointInput")
        .field(InputValue::new("x", TypeRef::named_nn("Int")))
        .field(InputValue::new("y", TypeRef::named("Float")))
        .field(InputValue::new("label", TypeRef::named_nn("String")).default_value("none"))
        .field(InputValue::new("color", TypeRef::named("Color")))
        .field(InputValue::new("next", TypeRef::named("PointInput")));
    let node = Interface::new("Node").field(InterfaceField::new("id", TypeRef::named_nn("ID")));
    let user_type = Object::new("User")
        .implement("Node")
        .description("Somebody")
        .field(column("id", TypeRef::named_nn("ID")))
        .field(column("name", TypeRef::named("String")))
        .field(column("favorite", TypeRef::named("Color")))
        // Nobody has one.
        .field(column("boss", TypeRef::named("ID")))
        .field(column("rank", TypeRef::named("Int")))
        .field(
            Field::new("friend", TypeRef::named("User"), |ctx| {
                let id = arg(&ctx, "id");
                FieldFuture::new(async move {
                    Ok(Some(FieldValue::owned_any(user(id.as_str().unwrap()))))
                })
            })
            .argument(InputValue::new("id", TypeRef::named("ID")).default_value("9")),
        )
        .field(Field::new(
            "friends",
            TypeRef::named_nn_list_nn("User"),
            |_| {
                FieldFuture::new(async {
                    Ok(Some(FieldValue::list(
                        ["7", "8"].map(|id| FieldValue::owned_any(user(id))),
                    )))
                })
            },
        ));
    let pet_type = Object::new("Pet")
        .implement("Node")
        .field(column("id", TypeRef::named_nn("ID")))
        .field(column("sound", TypeRef::named("String")));
    let thing = Union::new("Thing")
        .possible_type("User")
        .possible_type("Pet");

    let get_user = || {
        Field::new("user", TypeRef::named("User"), |ctx| {
            let id = arg(&ctx, "id");
            FieldFuture::new(async move {
                match id.as_str() {
                    Some("0") => Ok(None),
                    Some("666") => Err(Error::new("no such user")),
                    Some(id) => Ok(Some(FieldValue::owned_any(user(id)))),
                    None => Err(Error::new("no id")),
                }
            })
        })
        .argument(InputValue::new("id", TypeRef::named_nn("ID")))
    };
    let query = Object::new("Upstream")
        .field(get_user())
        .field(
            Field::new("echo", TypeRef::named("Json"), |ctx| {
                let given: serde_json::Map<String, Value> = ctx
                    .args
                    .iter()
                    .map(|(name, _)| (name.to_string(), arg(&ctx, name)))
                    .collect();
                FieldFuture::new(
                    async move { Ok(Some(ConstValue::from_json(Value::Object(given))?)) },
                )
            })
            .argument(InputValue::new("point", TypeRef::named("PointInput")))
            .argument(InputValue::new(
                "points",
                TypeRef::named_nn_list("PointInput"),
            ))
            .argument(InputValue::new("color", TypeRef::named("Color")))
            .argument(InputValue::new("any", TypeRef::named("Json")))
            .argument(InputValue::new("text", TypeRef::named("String")))
            .argument(InputValue::new("number", TypeRef::named("Float"))),
        )
        .field(Field::new(
            "things",
            TypeRef::named_nn_list_nn("Thing"),
            |_| {
                FieldFuture::new(async {
                    Ok(Some(FieldValue::list([typed(user("1")), typed(pet())])))
                })
            },
        ))
        .field(
            Field::new("node", TypeRef::named("Node"), |ctx| {
                let is_pet = arg(&ctx, "id") == "p1";
                FieldFuture::new(
                    async move { Ok(Some(typed(if is_pet { pet() } else { user("1") }))) },
                )
            })
            .argument(InputValue::new("id", TypeRef::named_nn("ID"))),
        )
        .field(Field::new("numbers", TypeRef::named_list("Int"), |_| {
            FieldFuture::new(async { Ok(Some(ConstValue::from_json(json!([1, null, 3]))?)) })
        }))
        .field(Field::new("slow", TypeRef::named("String"), |_| {
            FieldFuture::new(async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(Some(ConstValue::from("at last")))
            })
        }))
        .field(Field::new("big", TypeRef::named("String"), |_| {
            FieldFuture::new(async { Ok(Some(ConstValue::from("x".repeat(200_000)))) })
        }))
        .field(Field::new("broken", TypeRef::named("String"), |_| {
            FieldFuture::new(async {
                Err::<Option<ConstValue>, _>(Error::new("the remote says no"))
            })
        }))
        // The rest of the root, given back by a field, as Relay's are.
        .field(Field::new("again", TypeRef::named("Upstream"), |_| {
            FieldFuture::new(async { Ok(Some(FieldValue::owned_any(Value::Null))) })
        }));
    let mutation = Object::new("UpstreamMutation").field(
        Field::new("rename", TypeRef::named("User"), move |ctx| {
            renamed.fetch_add(1, Ordering::SeqCst);
            let mut renamed = user(arg(&ctx, "id").as_str().unwrap());
            renamed["name"] = arg(&ctx, "name");
            FieldFuture::new(async move { Ok(Some(FieldValue::owned_any(renamed))) })
        })
        .argument(InputValue::new("id", TypeRef::named_nn("ID")))
        .argument(InputValue::new("name", TypeRef::named_nn("String"))),
    );
    Schema::build("Upstream", Some("UpstreamMutation"), None)
        .register(Scalar::new("Json"))
        .register(color)
        .register(point)
        .register(node)
        .register(user_type)
        .register(pet_type)
        .register(thing)
        .register(query)
        .register(mutation)
        .finish()
        .unwrap()
}

async fn answer(
    State((remote, schema)): State<(Remote, Schema)>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let received = Received {
        headers,
        body: serde_json::from_str(&body).unwrap(),
    };
    remote.received.lock().unwrap().push(received);
    let request: Request = serde_json::from_str(&body).unwrap();
    let response = schema.execute(request).await;
    axum::Json(serde_json::to_value(response).unwrap()).into_response()
}

async fn listen(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{address}/graphql")
}

/// Start a remote.
pub async fn start() -> Remote {
    let mut remote = Remote {
        url: String::new(),
        received: Arc::default(),
        renamed: Arc::default(),
    };
    let schema = schema(Arc::clone(&remote.renamed));
    let router = Router::new()
        .route("/graphql", post(answer))
        .with_state((remote.clone(), schema));
    remote.url = listen(router).await;
    remote
}

/// A status, extra headers, and a body.
pub type Answer = (u16, Vec<(&'static str, String)>, String);

/// A server that answers each request with the next of `answers`, and with the
/// last from then on.
pub async fn scripted(answers: Vec<Answer>) -> String {
    let count = Arc::new(AtomicUsize::new(0));
    let handler = move || {
        let at = count.fetch_add(1, Ordering::SeqCst).min(answers.len() - 1);
        let (status, headers, body) = answers[at].clone();
        async move {
            let mut response = (StatusCode::from_u16(status).unwrap(), body).into_response();
            for (name, value) in headers {
                response.headers_mut().insert(name, value.parse().unwrap());
            }
            response
        }
    };
    listen(Router::new().route("/graphql", post(handler))).await
}

/// A URL nothing listens on.
pub async fn nowhere() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    format!("http://{}/graphql", listener.local_addr().unwrap())
}
