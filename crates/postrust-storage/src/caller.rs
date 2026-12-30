//! Asking the server's own GraphQL endpoint, as the caller.
//!
//! What a role may do with a row is applied in one place, where GraphQL
//! operations are answered, and this goes there. The plugin's layer is given
//! the whole application and leaves a copy of it on each request for its
//! routes, which send it `POST /v1/graphql` with the caller's headers: no
//! socket, and no second reading of who the caller is or what they may do.
//! Whatever settles that for GraphQL -- a token, the admin secret, an auth
//! hook, the role for strangers -- settles it here, and so does whatever is
//! added to it later.

use crate::error::ApiError;
use axum::body::Body;
use axum::extract::{MatchedPath, OriginalUri, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use axum::Router;
use http::{header, Extensions, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;
use tower::Service;
use uuid::Uuid;

const ENDPOINT: &str = "/v1/graphql";

/// The most an answer can be. It has one short row in it, or an error.
const MAX_ANSWER: usize = 1024 * 1024;

/// What `storage.files` is called in the GraphQL schema.
///
/// The default is what the server calls it where `public` is the first of
/// `PGRST_DB_SCHEMAS` and the permission document renames nothing:
/// `storage_files`, `insert_storage_files`, `delete_storage_files`, and the
/// columns by their own names. A document brought from Nhost renames most of
/// them:
///
/// ```
/// use postrust_storage::GraphqlNames;
///
/// let names = GraphqlNames::new("files")
///     .insert("insertFiles")
///     .delete("deleteFiles")
///     .bucket_id("bucketId")
///     .mime_type("mimeType");
/// ```
///
/// A wrong name is refused like a missing permission: a 403 whose message
/// names the field that is not there.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct GraphqlNames {
    table: String,
    select: String,
    insert: String,
    delete: String,
    pub(crate) id: String,
    pub(crate) bucket_id: String,
    pub(crate) name: String,
    pub(crate) size: String,
    pub(crate) mime_type: String,
}

macro_rules! setters {
    ($($(#[$doc:meta])* $name:ident),* $(,)?) => {$(
        $(#[$doc])*
        pub fn $name(mut self, name: impl Into<String>) -> Self {
            self.$name = name.into();
            self
        }
    )*};
}

impl GraphqlNames {
    /// For a table exposed as `table`: its types are `<table>_bool_exp` and
    /// `<table>_insert_input`, and its fields `<table>`, `insert_<table>` and
    /// `delete_<table>` until told otherwise.
    pub fn new(table: impl Into<String>) -> Self {
        let table = table.into();
        GraphqlNames {
            select: table.clone(),
            insert: format!("insert_{table}"),
            delete: format!("delete_{table}"),
            table,
            id: "id".into(),
            bucket_id: "bucket_id".into(),
            name: "name".into(),
            size: "size".into(),
            mime_type: "mime_type".into(),
        }
    }

    setters! {
        /// The root field that lists rows.
        select,
        /// The root field that inserts several rows.
        insert,
        /// The root field that deletes the rows a condition matches.
        delete,
        /// The column `id`.
        id,
        /// The column `bucket_id`.
        bucket_id,
        /// The column `name`.
        name,
        /// The column `size`.
        size,
        /// The column `mime_type`.
        mime_type,
    }

    /// A name that is not one would be part of a document as it is.
    pub(crate) fn check(&self) -> Result<(), String> {
        let names = [
            &self.table,
            &self.select,
            &self.insert,
            &self.delete,
            &self.id,
            &self.bucket_id,
            &self.name,
            &self.size,
            &self.mime_type,
        ];
        match names.into_iter().find(|name| !is_name(name)) {
            Some(name) => Err(format!("{name:?} is not a name GraphQL can have")),
            None => Ok(()),
        }
    }

    pub(crate) fn operations(&self) -> Operations {
        let Self {
            table,
            select,
            insert,
            delete,
            id,
            name,
            ..
        } = self;
        Operations {
            select: format!(
                "query StorageDownload($where: {table}_bool_exp!) \
                 {{ files: {select}(where: $where) {{ name: {name} id: {id} }} }}"
            ),
            insert: format!(
                "mutation StorageUpload($object: {table}_insert_input!) \
                 {{ files: {insert}(objects: [$object]) {{ affected_rows }} }}"
            ),
            delete: format!(
                "mutation StorageDelete($where: {table}_bool_exp!) \
                 {{ files: {delete}(where: $where) {{ affected_rows }} }}"
            ),
        }
    }
}

impl Default for GraphqlNames {
    fn default() -> Self {
        Self::new("storage_files")
    }
}

fn is_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The documents sent. The same three every time, with everything a caller
/// chose in their variables, so an allowlist can name them.
#[derive(Debug, Clone)]
pub(crate) struct Operations {
    pub(crate) select: String,
    pub(crate) insert: String,
    pub(crate) delete: String,
}

/// What the layer keeps.
#[derive(Clone)]
pub(crate) struct Inside {
    pub(crate) app: Router,
    pub(crate) prefix: Arc<str>,
}

/// The application and what was put on this request before it got here.
#[derive(Clone)]
struct Outer {
    app: Router,
    extensions: Extensions,
}

/// Leave the application on a request for the plugin's own routes.
///
/// On the request and not in the routes' state, which the application holds:
/// it would then hold itself, and never be dropped.
pub(crate) async fn attach(
    State(inside): State<Inside>,
    mut request: Request,
    next: Next,
) -> Response {
    let ours = request
        .uri()
        .path()
        .strip_prefix(&*inside.prefix)
        .is_some_and(|rest| rest.starts_with('/'));
    if ours {
        // What layers further out left -- an audit log's observer, a gate on
        // each role, the client's address -- is for the operation too. Layers
        // further in are part of `app`, and will see it themselves.
        let mut extensions = request.extensions().clone();
        extensions.remove::<OriginalUri>();
        extensions.remove::<MatchedPath>();
        let app = inside.app;
        request.extensions_mut().insert(Outer { app, extensions });
    }
    next.run(request).await
}

/// Whoever sent the request, to do things as.
pub(crate) struct Caller {
    outer: Outer,
    headers: HeaderMap,
}

impl Caller {
    pub(crate) fn of(parts: &http::request::Parts) -> Result<Self, ApiError> {
        let Some(outer) = parts.extensions.get::<Outer>().cloned() else {
            tracing::error!("Storage: its layer is not around its routes");
            return Err(ApiError::internal());
        };
        Ok(Caller {
            outer,
            headers: forwarded(&parts.headers),
        })
    }

    /// Run a document, and return its data or what the refusal comes to.
    async fn ask(&self, document: &str, variables: Value) -> Result<Value, ApiError> {
        let body = json!({"query": document, "variables": variables}).to_string();
        let mut request = Request::new(Body::from(body));
        *request.method_mut() = Method::POST;
        *request.uri_mut() = http::Uri::from_static(ENDPOINT);
        *request.headers_mut() = self.headers.clone();
        *request.extensions_mut() = self.outer.extensions.clone();
        // A `Router` is always ready, and cannot fail.
        let mut app = self.outer.app.clone();
        let response = match app.call(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        };
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), MAX_ANSWER)
            .await
            .unwrap_or_default();
        let mut answer: Value = serde_json::from_slice(&bytes).unwrap_or_default();
        if let Some(errors) = answer.get("errors") {
            return Err(ApiError::from_graphql(errors));
        }
        match answer.get_mut("data").map(Value::take) {
            Some(data) if !data.is_null() => Ok(data),
            // Turned away before GraphQL had it: by a rate limit, say.
            _ if status.is_client_error() => {
                Err(ApiError::new(status, "refused", "the request was refused"))
            }
            _ => {
                tracing::error!("Storage: {ENDPOINT} answered {status} without data");
                Err(ApiError::internal())
            }
        }
    }

    /// Insert the row. `Ok` is that it was.
    pub(crate) async fn insert(&self, ops: &Operations, object: Value) -> Result<(), ApiError> {
        let data = self.ask(&ops.insert, json!({"object": object})).await?;
        match affected(&data) {
            1 => Ok(()),
            // A trigger that keeps rows out.
            _ => Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "permission-error",
                "the file was not accepted",
            )),
        }
    }

    /// The name of the file, if the caller may select its row.
    pub(crate) async fn select(
        &self,
        ops: &Operations,
        names: &GraphqlNames,
        id: Uuid,
    ) -> Result<String, ApiError> {
        let data = self.ask(&ops.select, by_id(names, id)).await?;
        data.pointer("/files/0/name")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(ApiError::not_found)
    }

    /// Delete the row, if the caller may.
    pub(crate) async fn delete(
        &self,
        ops: &Operations,
        names: &GraphqlNames,
        id: Uuid,
    ) -> Result<(), ApiError> {
        let data = self.ask(&ops.delete, by_id(names, id)).await?;
        match affected(&data) {
            0 => Err(ApiError::not_found()),
            _ => Ok(()),
        }
    }
}

fn by_id(names: &GraphqlNames, id: Uuid) -> Value {
    json!({"where": {&names.id: {"_eq": id}}})
}

fn affected(data: &Value) -> i64 {
    data.pointer("/files/affected_rows")
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

/// The caller's headers, but for those about the body and the connection,
/// which are not this request's.
fn forwarded(headers: &HeaderMap) -> HeaderMap {
    const NOT: [HeaderName; 10] = [
        header::CONTENT_LENGTH,
        header::CONTENT_ENCODING,
        header::TRANSFER_ENCODING,
        // The answer is read here, and not decompressed.
        header::ACCEPT_ENCODING,
        header::CONNECTION,
        header::UPGRADE,
        header::EXPECT,
        header::TE,
        header::TRAILER,
        header::RANGE,
    ];
    let mut headers = headers.clone();
    for name in NOT {
        headers.remove(name);
    }
    let json = HeaderValue::from_static("application/json");
    headers.insert(header::CONTENT_TYPE, json.clone());
    headers.insert(header::ACCEPT, json);
    headers
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn names_go_where_they_belong() {
        let names = GraphqlNames::new("files")
            .insert("insertFiles")
            .name("fileName");
        names.check().unwrap();
        let ops = names.operations();
        assert_eq!(
            ops.select,
            "query StorageDownload($where: files_bool_exp!) \
             { files: files(where: $where) { name: fileName id: id } }"
        );
        assert_eq!(
            ops.insert,
            "mutation StorageUpload($object: files_insert_input!) \
             { files: insertFiles(objects: [$object]) { affected_rows } }"
        );
        assert!(ops.delete.contains("files: delete_files(where: $where)"));
    }

    #[test]
    fn a_name_that_is_not_one_is_refused() {
        for bad in ["", "a b", "1a", "a{b}", "a-b"] {
            assert!(GraphqlNames::default().size(bad).check().is_err(), "{bad}");
        }
    }

    #[test]
    fn credentials_are_passed_on_and_the_body_is_not_described() {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("authorization", "Bearer x"),
            ("x-hasura-admin-secret", "s"),
            ("cookie", "c=d"),
            ("content-length", "7"),
            ("content-type", "text/plain"),
            ("accept-encoding", "gzip"),
        ] {
            headers.insert(name, HeaderValue::from_static(value));
        }
        let sent = forwarded(&headers);
        assert_eq!(sent["authorization"], "Bearer x");
        assert_eq!(sent["x-hasura-admin-secret"], "s");
        assert_eq!(sent["cookie"], "c=d");
        assert_eq!(sent["content-type"], "application/json");
        assert!(!sent.contains_key("content-length") && !sent.contains_key("accept-encoding"));
    }
}
