//! Asking a webhook whether a write may go ahead: Hasura's `validate_input`.
//!
//! A permission may name a webhook, and a write under that permission is put
//! to it first. This module is the half that decides *when* it is asked and
//! *what* it is told; the half that makes the call is an [`InputValidator`]
//! the server installs, because this crate has no HTTP client and should not
//! grow one to make a single request.
//!
//! What holds whoever makes the call:
//!
//! - **No validator, no write.** A permission that names a check and a server
//!   with nothing to make it with refuses the write. The check is part of the
//!   permission, and a permission is not skipped for want of a means.
//! - **Anything but a yes is a no.** A refusal carries the webhook's message
//!   to the client. A timeout, an unreadable answer or an unexpected status
//!   refuses the write as well and says only that the check failed; why is
//!   logged, since it may name an address the caller has no business knowing.
//! - **An administrator is not asked.** A check belongs to a role's
//!   permission, and an unrestricted caller is under none.
//! - **Nested rows are checked under their own table's permission**, as Hasura
//!   checks them, and before any row is written.
//!
//! One thing is not Hasura's. There every check of a request is made before
//! its transaction starts. Here the checks of one root field are made before
//! that field writes anything, but a mutation naming several root fields has
//! already made the first field's writes -- uncommitted, in the operation's
//! transaction -- when the second field's check is asked. A refusal still
//! rolls all of it back; what differs is that a slow webhook holds a
//! transaction open.

use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::Value;

use crate::context::GraphQLContext;
use crate::names::{NameOverrides, ValidateInput};
use crate::role::Verb;

/// What a webhook is told about a write.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ValidationRequest<'a> {
    /// The role the caller speaks as.
    pub role: &'a str,
    /// The caller's session, as `x-hasura-*` keys.
    pub session_variables: Value,
    /// What is to be written, in the client's own words: rows for an insert,
    /// and the mutation's arguments for an update or a delete.
    pub input: Vec<Value>,
    /// The headers the caller's request came with, for a check that asked for
    /// them. Over a WebSocket they are those the connection was opened with.
    pub client_headers: &'a [(String, String)],
}

impl ValidationRequest<'_> {
    /// The body Hasura sends, version 1.
    pub fn payload(&self) -> Value {
        serde_json::json!({
            "version": 1,
            "role": self.role,
            "session_variables": self.session_variables,
            "data": { "input": self.input },
        })
    }
}

/// Why a write does not go ahead.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Rejection {
    /// The webhook said no, and this is what it said. Shown to the client.
    Refused(String),
    /// The webhook could not be asked or did not answer as one. Logged, and
    /// never shown to the client.
    Failed(String),
}

/// Something that can put a write to a webhook.
pub trait InputValidator: Send + Sync + std::fmt::Debug {
    /// Ask `check` about `request`. `Ok` only where the webhook accepted.
    fn validate<'a>(
        &'a self,
        check: &'a ValidateInput,
        request: ValidationRequest<'a>,
    ) -> BoxFuture<'a, Result<(), Rejection>>;
}

/// The validator a request carries, where the server installed one.
pub type SharedValidator = Arc<dyn InputValidator>;

/// What Hasura says when a check could not be made.
const FAILED: &str = "internal error when validating input data";

/// Put one write to the webhook its permission names, if it names one.
///
/// `input` is built only when there is a check to send it to.
pub(crate) async fn check(
    gql_ctx: &GraphQLContext,
    names: &NameOverrides,
    schema: &str,
    table: &str,
    verb: Verb,
    input: impl FnOnce() -> Vec<Value>,
) -> Result<(), async_graphql::Error> {
    let caller = gql_ctx.caller();
    let Some(check) = crate::role::input_check(&caller, names, schema, table, verb)
        .map_err(|fault| coded(fault.code(), fault.for_verb(verb)))?
    else {
        return Ok(());
    };
    let Some(validator) = gql_ctx.validator.as_ref() else {
        tracing::error!(
            table,
            "a permission names an input check and this server has nothing to make it with; \
             the write is refused"
        );
        return Err(coded("unexpected", FAILED));
    };
    let request = ValidationRequest {
        role: gql_ctx.acting_role(),
        session_variables: gql_ctx.hasura_session(),
        input: input(),
        client_headers: gql_ctx.client_headers.as_slice(),
    };
    match validator.validate(check, request).await {
        Ok(()) => Ok(()),
        Err(Rejection::Refused(message)) => Err(coded("validation-failed", message)),
        Err(Rejection::Failed(why)) => {
            tracing::warn!(
                table,
                role = gql_ctx.acting_role(),
                "input check failed: {why}"
            );
            Err(coded("unexpected", FAILED))
        }
    }
}

fn coded(code: &'static str, message: impl Into<String>) -> async_graphql::Error {
    let mut error = async_graphql::Error::new(message);
    let mut extensions = async_graphql::ErrorExtensionValues::default();
    extensions.set("code", code);
    error.extensions = Some(extensions);
    error
}

#[cfg(test)]
mod tests {
    use super::*;
    use postrust_auth::AuthResult;
    use postrust_core::schema_cache::SchemaCacheRef;
    use std::sync::Mutex;

    /// Answers as it was told to, and keeps what it was asked.
    #[derive(Debug)]
    struct Fixed(Result<(), Rejection>, Mutex<Vec<Value>>);

    impl InputValidator for Fixed {
        fn validate<'a>(
            &'a self,
            _: &'a ValidateInput,
            request: ValidationRequest<'a>,
        ) -> BoxFuture<'a, Result<(), Rejection>> {
            self.1
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(request.payload());
            Box::pin(async move { self.0.clone() })
        }
    }

    fn names() -> NameOverrides {
        NameOverrides::parse(
            r#"{"tables": {"public.article": {"permissions": {"user": {
                "insert": {"columns": "*", "validate_input":
                    {"type": "http", "definition": {"url": "http://checks/article"}}},
                "delete": {"filter": {}}
            }}}}}"#,
        )
        .expect("the document reads")
    }

    fn caller(role: Option<&str>) -> GraphQLContext {
        GraphQLContext::new(
            sqlx::PgPool::connect_lazy("postgres://localhost/test").expect("valid test URL"),
            SchemaCacheRef::default(),
            AuthResult {
                role: "authenticator".into(),
                claims: Default::default(),
            },
        )
        .with_identity(role.map(str::to_string), false)
        .with_session([("user_id".to_string(), "7".to_string())].into())
    }

    async fn insert(context: &GraphQLContext, verb: Verb) -> Result<(), async_graphql::Error> {
        check(context, &names(), "public", "article", verb, || {
            vec![serde_json::json!({"title": "x"})]
        })
        .await
    }

    fn code(error: &async_graphql::Error) -> String {
        error
            .extensions
            .as_ref()
            .and_then(|extensions| extensions.get("code"))
            .map(|code| code.to_string())
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn a_check_with_nothing_to_make_it_refuses_the_write() {
        let refused = insert(&caller(Some("user")), Verb::Insert)
            .await
            .unwrap_err();
        assert_eq!(refused.message, FAILED);
        assert_eq!(code(&refused), "\"unexpected\"");
    }

    #[tokio::test]
    async fn the_webhook_is_told_who_and_what_and_its_answer_stands() {
        let accepting = Arc::new(Fixed(Ok(()), Mutex::default()));
        let context = caller(Some("user")).with_validator(accepting.clone());
        insert(&context, Verb::Insert).await.expect("accepted");
        assert_eq!(
            *accepting.1.lock().unwrap(),
            [serde_json::json!({
                "version": 1,
                "role": "user",
                "session_variables": {"x-hasura-role": "user", "x-hasura-user-id": "7"},
                "data": {"input": [{"title": "x"}]},
            })]
        );

        let refusing = Arc::new(Fixed(
            Err(Rejection::Refused("not that title".into())),
            Mutex::default(),
        ));
        let refused = insert(&caller(Some("user")).with_validator(refusing), Verb::Insert)
            .await
            .unwrap_err();
        assert_eq!(refused.message, "not that title");
        assert_eq!(code(&refused), "\"validation-failed\"");

        // Why a check failed is the operator's to read, not the caller's.
        let failing = Arc::new(Fixed(
            Err(Rejection::Failed("could not connect to 10.0.0.7".into())),
            Mutex::default(),
        ));
        let refused = insert(&caller(Some("user")).with_validator(failing), Verb::Insert)
            .await
            .unwrap_err();
        assert_eq!(refused.message, FAILED);
        assert_eq!(code(&refused), "\"unexpected\"");
    }

    #[tokio::test]
    async fn nobody_is_asked_where_no_check_applies() {
        let refusing = Arc::new(Fixed(
            Err(Rejection::Refused("no".into())),
            Mutex::default(),
        ));
        // A verb whose permission names no check.
        let context = caller(Some("user")).with_validator(refusing.clone());
        insert(&context, Verb::Delete)
            .await
            .expect("no check on delete");
        // An administrator, who is under no permission at all.
        let context = caller(Some("admin")).with_validator(refusing.clone());
        insert(&context, Verb::Insert).await.expect("unrestricted");
        assert!(refusing.1.lock().unwrap().is_empty());
    }
}
