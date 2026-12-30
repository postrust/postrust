//! The routes.
//!
//! Each does the thing to the row first, as the caller, and what is the
//! server's to do only once that has succeeded.

use crate::caller::{Caller, GraphqlNames, Operations};
use crate::error::ApiError;
use crate::file::{self, Start};
use crate::s3::{MAX_EXPIRY, S3};
use crate::store;
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequestParts, Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use http::{header, request::Parts, StatusCode};
use postrust_server::AppState;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;
use uuid::Uuid;

/// What the routes work with, beside the server's state.
pub(crate) struct Settings {
    pub(crate) s3: S3,
    pub(crate) names: GraphqlNames,
    pub(crate) operations: Operations,
    pub(crate) upload_expires: Duration,
}

type Shared = axum::Extension<Arc<Settings>>;

pub(crate) fn router(settings: Settings) -> Router<Arc<AppState>> {
    Router::new()
        .route("/files", post(start))
        .route("/files/{id}", get(redirect).delete(delete))
        .route("/files/{id}/presignedurl", get(presigned_url))
        .route("/files/{id}/complete", post(complete))
        .layer(axum::Extension(Arc::new(settings)))
}

impl<S: Sync> FromRequestParts<S> for Caller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, ApiError> {
        Caller::of(parts)
    }
}

fn id_of(given: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(given).map_err(|_| ApiError::not_found())
}

fn body<T>(given: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    given
        .map(|Json(body)| body)
        .map_err(|e| ApiError::new(e.status(), "bad-request", e.body_text()))
}

fn answer(status: StatusCode, body: Value) -> Response {
    // Every one is about one caller, and most have a URL in them that is as
    // good as a key.
    (status, [(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

/// `POST /files`
async fn start(
    State(state): State<Arc<AppState>>,
    axum::Extension(settings): Shared,
    caller: Caller,
    given: Result<Json<Start>, JsonRejection>,
) -> Result<Response, ApiError> {
    let given = body(given)?.checked()?;
    let id = Uuid::new_v4();
    let names = &settings.names;
    let mut object = Map::from_iter([
        (names.id.clone(), json!(id)),
        (names.name.clone(), json!(given.name)),
        (names.size.clone(), json!(given.size)),
        (names.mime_type.clone(), json!(given.mime_type)),
    ]);
    // Only if it was given: a role's preset or the column's default says
    // otherwise, and a role with a preset may not name the column.
    if let Some(bucket) = given.bucket_id {
        object.insert(names.bucket_id.clone(), json!(bucket));
    }
    caller
        .insert(&settings.operations, Value::Object(object))
        .await?;

    match begin(&state.pool, &settings, id).await {
        Ok(body) => Ok(answer(StatusCode::CREATED, body)),
        Err(refused) => {
            if let Err(e) = store::discard(&state.pool, id).await {
                // The sweeper has it in the end.
                warn!("Storage: the row of a refused upload was left: {e}");
            }
            Err(refused)
        }
    }
}

/// The server's part of beginning an upload, for a row that is there.
///
/// Its bucket is looked at only now, because which one it is in is the row's
/// to say.
async fn begin(pool: &PgPool, settings: &Settings, id: Uuid) -> Result<Value, ApiError> {
    let Some((file, bucket)) = store::inserted(pool, id).await? else {
        warn!("Storage: the server's role does not see the row that was just inserted");
        return Err(ApiError::internal());
    };
    if !bucket.enabled {
        return Err(disabled());
    }
    bucket.limits().check(file.size)?;

    let key = file::upload_key();
    let token = store::new_token();
    let expires = settings.upload_expires;
    store::begin_upload(pool, &file, &key, &token, expires).await?;
    let url = settings
        .s3
        .upload_url(&key, file.size, &file.mime_type, expires);
    Ok(json!({
        "upload": {
            "method": "PUT",
            "url": url,
            "headers": {
                "content-type": file.mime_type,
                "content-length": file.size.to_string(),
            },
            "expiration": expires.as_secs(),
        },
        "upload_token": token,
        "file": file,
    }))
}

fn disabled() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "presigned-urls-disabled",
        "the bucket has presigned URLs turned off",
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Complete {
    upload_token: String,
}

/// `POST /files/{id}/complete`
///
/// Whoever has the token may, and nobody else: the caller may be a role that
/// can add files and see none, so there is no permission to ask about. All it
/// can do is finish the one upload it was given out for.
async fn complete(
    State(state): State<Arc<AppState>>,
    axum::Extension(settings): Shared,
    Path(id): Path<String>,
    given: Result<Json<Complete>, JsonRejection>,
) -> Result<Response, ApiError> {
    let id = id_of(&id)?;
    let token = body(given)?.upload_token;
    let (pool, s3) = (&state.pool, &settings.s3);
    let Some((upload, bucket)) = store::upload(pool, id, &token).await? else {
        return Err(ApiError::not_found());
    };
    // Asked again by a client that did not hear the answer.
    if upload.done {
        return done(pool, id).await;
    }
    if !upload.open {
        return Err(ApiError::new(
            StatusCode::GONE,
            "upload-expired",
            "the upload was not completed in time",
        ));
    }
    let Some(sent) = s3.head(&upload.object_key).await? else {
        return Err(ApiError::not_uploaded());
    };
    // The store should have refused it, since the size was signed; and a
    // bucket's limits may have changed since.
    let wrong = match sent.size == upload.size {
        true => bucket.limits().check(sent.size).err(),
        false => Some(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "size-mismatch",
            format!(
                "the file was said to have {} bytes, and has {}",
                upload.size, sent.size
            ),
        )),
    };
    if let Some(refused) = wrong {
        store::discard(pool, id).await?;
        tidy(pool, s3, &upload.object_key).await;
        return Err(refused);
    }

    // To a key no client was ever given a URL to write to. The one the client
    // has stays good until it expires, and what is PUT with it after this is
    // in a place nobody reads.
    let Some(key) = file::stored_key(&upload.bucket_id) else {
        return Err(ApiError::internal());
    };
    store::expect_object(pool, &key, &upload.mime_type).await?;
    let copied = s3
        .copy(&upload.object_key, &key, &sent.etag, &upload.mime_type)
        .await?;
    // Looked at rather than taken on trust; see `S3::copy`.
    let stored = match copied {
        true => s3.head(&key).await?,
        false => None,
    };
    let Some(stored) = stored.filter(|stored| stored.size == sent.size) else {
        tidy(pool, s3, &key).await;
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "upload-changed",
            "the file changed while it was being completed; try again",
        ));
    };
    let etag = stored.etag.trim_matches('"');
    let Some(file) = store::finish(pool, id, &key, stored.size, etag).await? else {
        tidy(pool, s3, &key).await;
        return done(pool, id).await;
    };
    tidy(pool, s3, &upload.object_key).await;
    Ok(answer(StatusCode::OK, json!(file)))
}

/// A file that is complete already, or gone.
async fn done(pool: &PgPool, id: Uuid) -> Result<Response, ApiError> {
    match store::file(pool, id).await? {
        Some(file) if file.is_uploaded => Ok(answer(StatusCode::OK, json!(file))),
        _ => Err(ApiError::not_found()),
    }
}

/// Delete an object now rather than at the next pass of the sweeper, which
/// does it if this does not.
async fn tidy(pool: &PgPool, s3: &S3, key: &str) {
    match s3.delete(key).await {
        Ok(()) => {
            if let Err(e) = store::forget(pool, key).await {
                warn!("Storage: {e}");
            }
        }
        Err(e) => warn!("Storage: an object is left for later: {e}"),
    }
}

/// `GET /files/{id}`
async fn redirect(
    state: State<Arc<AppState>>,
    settings: Shared,
    caller: Caller,
    id: Path<String>,
) -> Result<Response, ApiError> {
    let (url, _) = download_url(state, settings, caller, id).await?;
    let headers = [
        (header::LOCATION, url),
        // The URL runs out, and the next caller may not have one.
        (header::CACHE_CONTROL, "no-store".into()),
    ];
    Ok((StatusCode::FOUND, headers).into_response())
}

/// `GET /files/{id}/presignedurl`
async fn presigned_url(
    state: State<Arc<AppState>>,
    settings: Shared,
    caller: Caller,
    id: Path<String>,
) -> Result<Response, ApiError> {
    let (url, expiration) = download_url(state, settings, caller, id).await?;
    Ok(answer(
        StatusCode::OK,
        json!({"url": url, "expiration": expiration}),
    ))
}

async fn download_url(
    State(state): State<Arc<AppState>>,
    axum::Extension(settings): Shared,
    caller: Caller,
    Path(id): Path<String>,
) -> Result<(String, u64), ApiError> {
    let id = id_of(&id)?;
    let name = caller
        .select(&settings.operations, &settings.names, id)
        .await?;
    let found = store::download(&state.pool, id).await?;
    let found = found.ok_or_else(ApiError::not_found)?;
    let key = found.object_key.ok_or_else(ApiError::not_uploaded)?;
    if !found.enabled {
        return Err(disabled());
    }
    let expiration = u64::try_from(found.expiration)
        .unwrap_or(1)
        .clamp(1, MAX_EXPIRY.as_secs());
    let mime = found.mime_type.unwrap_or_default();
    let url = settings.s3.download_url(
        &key,
        file::disposition(&name, &mime),
        // The operator's, and still not worth sending if it is no header.
        found
            .cache_control
            .filter(|value| !value.is_empty() && !value.chars().any(char::is_control)),
        Duration::from_secs(expiration),
    );
    Ok((url, expiration))
}

/// `DELETE /files/{id}`
///
/// The row first. If the object cannot be deleted then, it is out of reach
/// already and the sweeper gets to it; the other way around, a failure would
/// leave a file that is listed and cannot be read.
async fn delete(
    State(state): State<Arc<AppState>>,
    axum::Extension(settings): Shared,
    caller: Caller,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let id = id_of(&id)?;
    let objects = store::objects_of(&state.pool, id).await?;
    caller
        .delete(&settings.operations, &settings.names, id)
        .await?;
    for key in &objects {
        tidy(&state.pool, &settings.s3, key).await;
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}
