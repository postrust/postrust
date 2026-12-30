//! What a client is told when something is refused or fails.

use axum::response::{IntoResponse, Response};
use axum::Json;
use http::{header, StatusCode};
use serde_json::{json, Value};

/// A refusal, as `{"code": ..., "message": ...}`.
///
/// The message is shown to the client, so nothing of the store or of the
/// database goes in it: what went wrong there is logged where it happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApiError {
    pub(crate) status: StatusCode,
    pub(crate) code: String,
    pub(crate) message: String,
}

impl ApiError {
    pub(crate) fn new(status: StatusCode, code: &str, message: impl Into<String>) -> Self {
        ApiError {
            status,
            code: code.to_string(),
            message: message.into(),
        }
    }

    pub(crate) fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad-request", message)
    }

    /// One answer for a file that does not exist, one the caller may not see
    /// and an id that is not one, so that they cannot be told apart.
    pub(crate) fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "not-found", "no such file")
    }

    pub(crate) fn not_uploaded() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "not-uploaded",
            "the file has not been uploaded",
        )
    }

    pub(crate) fn internal() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "unexpected",
            "something went wrong; see the server's log",
        )
    }

    pub(crate) fn store_failed() -> Self {
        Self::new(
            StatusCode::BAD_GATEWAY,
            "store-failed",
            "the object store did not do what it was asked",
        )
    }

    /// What the GraphQL endpoint answered instead of data.
    ///
    /// Its message is passed on where it is about the request: the caller
    /// would read the same at `/v1/graphql`. A field or a table missing from
    /// the role's schema is how "may not" is said there, so it is a 403.
    pub(crate) fn from_graphql(errors: &Value) -> Self {
        let text = |pointer: &str| errors.pointer(pointer).and_then(Value::as_str);
        let code = text("/0/extensions/code").unwrap_or("unexpected");
        let message = text("/0/message").unwrap_or_default();
        let status = match code {
            "access-denied" | "invalid-jwt" | "jwt-missing-role-claims" => StatusCode::UNAUTHORIZED,
            "validation-failed" | "permission-error" | "not-allowed" | "not-found" => {
                StatusCode::FORBIDDEN
            }
            "constraint-violation" | "data-exception" | "bad-request" | "parse-failed" => {
                StatusCode::BAD_REQUEST
            }
            // A gate of another plugin's, or a webhook's: a refusal, in words
            // meant for the client.
            "unexpected" | "postgres-error" | "remote-schema-error" | "not-supported" => {
                tracing::error!("Storage: GraphQL answered {code}: {message}");
                return Self::internal();
            }
            _ => StatusCode::FORBIDDEN,
        };
        Self::new(status, code, message)
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        tracing::error!("Storage: {error}");
        Self::internal()
    }
}

impl From<crate::s3::S3Error> for ApiError {
    fn from(error: crate::s3::S3Error) -> Self {
        tracing::error!("Storage: {error}");
        Self::store_failed()
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = Json(json!({"code": self.code, "message": self.message}));
        (self.status, [(header::CACHE_CONTROL, "no-store")], body).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(code: &str) -> u16 {
        let errors = json!([{"message": "said", "extensions": {"code": code}}]);
        ApiError::from_graphql(&errors).status.as_u16()
    }

    #[test]
    fn graphql_refusals_have_the_status_they_mean() {
        assert_eq!(status("invalid-jwt"), 401);
        assert_eq!(status("validation-failed"), 403);
        assert_eq!(status("constraint-violation"), 400);
        assert_eq!(status("a-gates-own-code"), 403);
        assert_eq!(status("postgres-error"), 500);
        // Not an error's shape at all.
        assert_eq!(ApiError::from_graphql(&json!({})).status.as_u16(), 500);
    }

    #[test]
    fn a_failure_of_the_database_is_not_repeated_to_the_client() {
        let errors = json!([{"message": "relation secret does not exist",
                             "extensions": {"code": "postgres-error"}}]);
        assert!(!ApiError::from_graphql(&errors).message.contains("secret"));
    }
}
