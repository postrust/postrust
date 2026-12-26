//! A handler for actions, in this process and on a port of its own.

#![allow(dead_code)]

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use serde_json::Value;
use std::sync::{Arc, Mutex};

/// A request the handler was sent.
#[derive(Clone, Debug)]
pub struct Received {
    pub method: String,
    pub path: String,
    pub query: Option<String>,
    pub headers: HeaderMap,
    /// Null where it is not JSON, and then only `text` has it.
    pub body: Value,
    pub text: String,
}

/// A status, extra headers, and a body.
pub type Answer = (u16, Vec<(&'static str, String)>, String);
type Answering = Arc<dyn Fn(&Received) -> Answer + Send + Sync>;

#[derive(Clone)]
pub struct Handler {
    pub url: String,
    received: Arc<Mutex<Vec<Received>>>,
    answering: Answering,
}

impl Handler {
    /// What was sent since the last call.
    pub fn received(&self) -> Vec<Received> {
        std::mem::take(&mut *self.received.lock().unwrap())
    }

    /// The one request since the last call.
    pub fn only(&self) -> Received {
        let mut received = self.received();
        assert_eq!(received.len(), 1, "{received:#?}");
        received.remove(0)
    }
}

async fn answer(State(handler): State<Handler>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let received = Received {
        method: parts.method.to_string(),
        path: parts.uri.path().to_string(),
        query: parts.uri.query().map(str::to_string),
        headers: parts.headers,
        text: String::from_utf8_lossy(&body).into_owned(),
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    };
    if received.path == "/slow" {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    }
    let (status, headers, body) = (handler.answering)(&received);
    handler.received.lock().unwrap().push(received);
    let mut response = (StatusCode::from_u16(status).unwrap(), body).into_response();
    for (name, value) in headers {
        response.headers_mut().append(name, value.parse().unwrap());
    }
    response
}

/// Start a handler that answers with what `answering` makes of a request.
pub async fn start(answering: impl Fn(&Received) -> Answer + Send + Sync + 'static) -> Handler {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let handler = Handler {
        url: format!("http://{}", listener.local_addr().unwrap()),
        received: Arc::default(),
        answering: Arc::new(answering),
    };
    let router = Router::new().fallback(answer).with_state(handler.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    handler
}

/// Start one that always answers with this.
pub async fn always(status: u16, body: Value) -> Handler {
    let body = body.to_string();
    start(move |_| (status, Vec::new(), body.clone())).await
}
