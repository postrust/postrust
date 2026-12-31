//! Request handling: from an HTTP request to the response the REST API gives
//! it, with no web framework in between.

use crate::openapi::Description;
use crate::state::State;
use bytes::Bytes;
use http::{Response, StatusCode};
use http_body_util::BodyExt;
use postrust_core::db::{Db, Tx};
use postrust_core::{
    create_action_plan, parse_request, parse_request_with, ActionPlan, ApiRequest, CallPlan,
    DbActionPlan,
};
use postrust_response::{format_response, QueryResult, Response as PgrstResponse};
use tracing::{debug, debug_span, error, field::Empty, Instrument};

/// Column carrying the parent's whole row, for computed relationships.
///
/// A computed relationship is a function taking the parent row. By the time an
/// embed expression runs, the parent is a derived table, and a derived table's
/// alias has type `record` -- which PostgreSQL will not cast to the table's
/// composite type. So the row is captured one level down, where the real table
/// is still in scope and a bare reference to it yields the composite, and the
/// embed expression reads it from there. It is stripped from the response like
/// any other column added for embedding.
///
/// Defined in `postrust-core` beside the `RETURNING` that emits it for a
/// mutation, so the two spellings cannot drift.
use postrust_core::query::PARENT_ROW_COLUMN;

/// Marks an embedded object whose columns belong to its parent.
///
/// A spread has no key of its own in the response -- its columns land in the
/// parent object. In SQL it is still one JSON column like any other embed, so
/// it is given a name nothing can collide with and dissolved into its parent
/// once the rows are JSON. Doing it there rather than in SQL is what lets a
/// spread nest inside another, and lets it spread a computed relationship.
const SPREAD_KEY_PREFIX: &str = "pgrst_spread_";
const PARENT_ROW_COLUMN_REF: &str = "\"src\".\"pgrst_parent_row\"";

/// Answer a request to the REST API.
///
/// The path is the API's own -- `/items`, `/rpc/f` -- with whatever prefix the
/// host mounted it under already taken off. The body is read here, after the
/// token has been checked, and no further than `max_body_size`.
pub async fn handle<S, B>(state: &S, request: http::Request<B>) -> Response<Bytes>
where
    S: State,
    B: http_body::Body<Data = Bytes>,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let method = request.method().clone();
    let path = request.uri().path().to_string();

    debug!("{} {}", method, path);

    // What a 405 needs to say what the resource does take: the address and
    // the schema it was asked in, which are all `allow` reads. Kept before the
    // request is consumed; both are cheap to clone.
    let uri = request.uri().clone();
    let profiles: Vec<_> = ["accept-profile", "content-profile"]
        .into_iter()
        .filter_map(|name| Some((name, request.headers().get(name)?.clone())))
        .collect();

    match process_request(state, request).await {
        Ok(response) => response,
        Err((e, authenticated)) => {
            let mut response = error_response_as(state.config(), e, authenticated);
            // A 405 must carry `Allow` (RFC 9110, section 15.5.6), and it is
            // the answer an OPTIONS on the same resource gives -- whichever
            // refusal it was: a function called with the wrong method, a PUT
            // with filters it cannot take, a view that cannot be written.
            //
            // PostgREST sends none, so in compatibility mode neither do we.
            if response.status() == StatusCode::METHOD_NOT_ALLOWED && !state.config().compat_mode {
                let mut probe = http::Request::builder()
                    .method(http::Method::OPTIONS)
                    .uri(uri);
                for (name, value) in profiles {
                    probe = probe.header(name, value);
                }
                if let Ok(probe) = probe.body(Bytes::new()) {
                    if let Ok(Ok(allow)) = allow(state, probe)
                        .await
                        .map(|a| http::HeaderValue::from_str(&a))
                    {
                        response.headers_mut().insert(http::header::ALLOW, allow);
                    }
                }
            }
            response
        }
    }
}

/// Process a request and return a response.
///
/// A failure comes with whether the request was authenticated, which a missing
/// grant is answered differently for. A failure before the role is known is
/// reported as not authenticated.
async fn process_request<S, B>(
    state: &S,
    request: http::Request<B>,
) -> Result<Response<Bytes>, (postrust_core::Error, bool)>
where
    S: State,
    B: http_body::Body<Data = Bytes>,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    // Authenticate, before the body is read. The same function serves a
    // host's own routes, so a token means the same thing to both.
    let auth_result = authenticate(state, request.headers())
        .await
        .map_err(|e| (e, false))?;
    debug!("Authenticated as role: {}", auth_result.role);
    let authenticated = state.config().is_authenticated_role(&auth_result.role);
    process_authenticated(state, request, auth_result)
        .await
        .map_err(|e| (e, authenticated))
}

/// The rest of [`process_request`], once the request has been authenticated.
async fn process_authenticated<S, B>(
    state: &S,
    request: http::Request<B>,
    auth_result: postrust_auth::AuthResult,
) -> Result<Response<Bytes>, postrust_core::Error>
where
    S: State,
    B: http_body::Body<Data = Bytes>,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    // Parse request.
    //
    // `max_body_size`, not a constant, and not `DefaultBodyLimit` either: that
    // layer works by setting an extension the body *extractors* read, and this
    // handler takes the whole `Request` and reads the body itself. The limit
    // was hardcoded at 10 MiB here, so `PGRST_MAX_BODY_SIZE` was configuring
    // nothing on this path however it was set.
    let (parts, body) = request.into_parts();
    // Still `InvalidBody`, so still a 400: `to_bytes` reports a body that
    // exceeded the limit and a connection that died mid-body as the same
    // error, and answering 413 to a truncated upload would be a worse lie than
    // the 400.
    //
    // What `axum::body::to_bytes` does, spelled out so it needs no axum: the
    // same limit, the same collection, and the same error text.
    let body_bytes = http_body_util::Limited::new(body, state.config().max_body_size)
        .collect()
        .await
        .map(|collected| collected.to_bytes())
        .map_err(|e| postrust_core::Error::InvalidBody(e.to_string()))?;

    // Build HTTP request for parsing
    let mut builder = http::Request::builder()
        .method(parts.method.clone())
        .uri(parts.uri.clone());

    for (key, value) in &parts.headers {
        builder = builder.header(key, value);
    }

    let http_request = builder
        .body(body_bytes.clone())
        .map_err(|e| postrust_core::Error::Internal(e.to_string()))?;

    // Parse API request
    let mut api_request = parse_request_with(
        &http_request,
        state.default_schema(),
        state.schemas(),
        state.config().db_max_rows,
        state.config().compat_mode,
    )?;
    // For the database's `request.trace_id`. The host put the context in the
    // extensions; `parse_request` saw a request rebuilt without them.
    api_request.trace_id = parts
        .extensions
        .get::<postrust_core::trace::TraceContext>()
        .map(|context| context.trace_id);

    // Parse payload. A request that takes no body may still come with one, a
    // DELETE say, and that one is not parsed.
    let takes_body = takes_body(&api_request);
    if takes_body && !reads_body_type(&api_request, state.config().compat_mode) {
        return Err(postrust_core::Error::InvalidBody(format!(
            "Content-Type not acceptable: {}",
            api_request.content_media_type.content_type()
        )));
    }
    if takes_body
        && (!body_bytes.is_empty()
            || matches!(
                api_request.content_media_type,
                postrust_core::api_request::MediaType::UrlEncoded
            ))
    {
        let payload = postrust_core::api_request::payload::parse_payload(
            body_bytes,
            &api_request.content_media_type,
        )?;
        api_request.payload = payload;
    }

    // A body that names different columns row by row cannot be written by one
    // statement. Skipped when `?columns=` says which columns to write, since
    // then the rows are free to differ.
    if api_request.query_params.columns.is_none() {
        if let Some(payload) = &api_request.payload {
            postrust_core::api_request::payload::validate_uniform_keys(payload)?;
        }
    }

    // A write with nothing to write is refused here rather than left to
    // produce an `UPDATE ... SET` with no assignments, which PostgreSQL
    // reports as a syntax error -- true, and no use at all to the client.
    if api_request.payload.is_none() && needs_payload(&api_request) {
        return Err(postrust_core::Error::InvalidBody(
            "Empty or invalid json".into(),
        ));
    }

    // `application/vnd.pgrst.plan` asks for the query plan instead of the
    // result. It is off unless a server turns it on -- it says a great deal
    // about the schema and the data -- and a server that has not is required
    // to say so rather than answer with something else.
    //
    // Checked after the body, not before it: a request that could not be read
    // at all has not got as far as asking for anything, and PostgREST answers
    // it with what is wrong with the request rather than with what the server
    // declines to serve.
    if let Some(plan) = requested_plan(&api_request) {
        return Err(postrust_core::Error::InvalidMediaType(plan));
    }

    // Get schema cache
    let schema_cache = state.schema_cache().await;

    // Embedding joins on a column of the parent row, so that column has to be
    // selected even when the client did not ask for it. Any column added this
    // way is removed from the response once the embed is attached.
    let added_join_columns = add_embed_join_columns(&mut api_request, &schema_cache)?;

    if !state.config().db_aggregates_enabled && selects_an_aggregate(&api_request) {
        return Err(postrust_core::Error::AggregatesNotAllowed);
    }

    // Create execution plan
    let compat_mode = state.config().compat_mode;
    let plan = debug_span!("plan")
        .in_scope(|| create_action_plan(&api_request, &schema_cache))
        .map_err(|error| match error {
            // PostgREST has no schema-cache check for a `select` column: the
            // name goes into the statement, and the database's own error comes
            // back -- `42703`, naming the table it looked in.
            postrust_core::Error::ColumnNotFound(column) if compat_mode && column.contains('.') => {
                postrust_core::Error::Database(postrust_core::error::DatabaseError {
                    code: "42703".to_string(),
                    message: format!("column {column} does not exist"),
                    details: None,
                    hint: None,
                    constraint: None,
                    table: None,
                    column: None,
                })
            }
            other => other,
        })?;

    // Released before the query runs, not held through it. tokio's `RwLock`
    // queues a reader behind any writer already waiting, so a schema reload
    // arriving mid-request used to wait for this guard while `execute_plan`
    // waited behind the reload for a guard of its own: neither moved again,
    // and every request after them queued too. Passing this guard down would
    // end the deadlock but keep the lock for as long as the query runs, and a
    // reload waiting on one slow request would hold up every new one behind
    // it. So the guard goes here, and `execute_plan` takes its own briefly
    // where it needs the cache. A reload landing in between can mean the plan
    // was made from the old cache and is finished against the new one; the
    // schema changed under the request either way, and the database is what
    // says whether the statement still holds.
    drop(schema_cache);

    // Execute plan
    let (result, tx) = execute_plan(
        state,
        &api_request,
        &plan,
        &auth_result,
        &added_join_columns,
    )
    .instrument(db_span(&plan))
    .await?;

    // A read has nothing for a refusal to undo -- it ran read-only -- so its
    // transaction ends now, and the connection goes back before the response
    // is serialised rather than after. A plain read has already committed,
    // with its query; this is a read that had more to do after it: a count,
    // embeds fetched by a second query, a rendered media type.
    let tx = match tx {
        Some(tx) if is_read_only(&api_request) => {
            tx.commit()
                .instrument(commit_span())
                .await
                .map_err(postrust_core::Error::from)?;
            None
        }
        tx => tx,
    };

    // An offset past the end: the error's body and status, on a response that
    // keeps what the read would have said about the window and the count --
    // `Content-Range` and `Preference-Applied`, and nothing else. Set, not
    // appended, so that no header can appear twice.
    if let Some(message) = result.unsatisfiable.clone() {
        let authenticated = state.config().is_authenticated_role(&auth_result.role);
        let mut response = error_response_as(
            state.config(),
            postrust_core::Error::InvalidRange(message),
            authenticated,
        );
        // PostgREST's 416 is a normal response, whose type names its charset.
        response.headers_mut().insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json; charset=utf-8"),
        );
        if let Ok(carried) = format_response(&api_request, &result) {
            for name in ["content-range", "preference-applied"] {
                if let Some(value) = carried.headers.get(name) {
                    response
                        .headers_mut()
                        .insert(http::header::HeaderName::from_static(name), value.clone());
                }
            }
        }
        return Ok(response);
    }

    // Format response
    // A singular response the result cannot satisfy is the client's business,
    // not an internal failure: it asked for one object and the query answered
    // with some other number of rows.
    let render_span = debug_span!("render");
    let response = render_span.in_scope(|| format_response(&api_request, &result));
    drop(render_span);
    let response = response.map_err(|e| match e {
        postrust_response::FormatError::MultipleRows | postrust_response::FormatError::NotFound => {
            // How many rows there were, not how many were kept: a write the
            // caller wanted no representation from still touched them, and
            // that count is what the client got wrong.
            postrust_core::Error::NotSingular {
                rows: result.rows.len().max(result.affected),
            }
        }
        other => postrust_core::Error::Internal(other.to_string()),
    })?;

    // The transaction commits last, once nothing is left that can refuse the
    // request. A write the client is told failed -- more rows than
    // `max-affected` allowed, several where it asked for one object -- must
    // not have happened, and PostgREST rolls it back. Committed any earlier, it
    // stayed written behind the error.
    //
    // A failure here is the database's answer, not the pool's: a deferred
    // constraint is checked at COMMIT, and a serializable transaction can be
    // refused there too. Each is reported with its own SQLSTATE and status --
    // a deferred foreign key is a 409 like an immediate one. Only a
    // connection that broke is reported as the database being unavailable.
    if let Some(tx) = tx {
        tx.commit()
            .instrument(commit_span())
            .await
            .map_err(postrust_core::Error::from)?;
    }

    Ok(build_response(response))
}

/// The span a `COMMIT` sent on its own runs in.
///
/// A sibling of `db.query` beneath the request, not a child of it: the
/// commit happens after the plan's statements are done -- for a write, after
/// the response is rendered, so that a refusal can still roll it back -- and
/// a `db.query` kept open until then would claim the rendering's time as the
/// database's. A read whose transaction ends with its query commits in the
/// same flight, and has no span of its own for it.
fn commit_span() -> tracing::Span {
    debug_span!(
        "db.commit",
        "db.system" = "postgresql",
        "db.operation.name" = "COMMIT",
    )
}

/// The span the count `Prefer: count` asks for runs in, beneath the plan's
/// `db.query`. Its own span, apart from the main statement's, so a trace
/// shows which of the request's round trips took the time -- an exact count
/// over a large table is often most of it.
///
/// `db.operation.name` says how it was counted: `count` for `exact`,
/// `explain` for `planned`; `estimated` may run both, and opens one span for
/// each.
fn count_span(operation: &'static str) -> tracing::Span {
    debug_span!(
        "db.count",
        "db.system" = "postgresql",
        "db.operation.name" = operation,
        "db.query.text" = Empty,
    )
}

/// The span the query fetching one embedded relation runs in, beneath the
/// plan's `db.query`: one per relation per level, for the embeds the main
/// statement could not carry. `db.collection.name` is the table the
/// relation reads.
fn embed_span(
    relation: &str,
    collection: &postrust_core::api_request::QualifiedIdentifier,
) -> tracing::Span {
    debug_span!(
        "db.embed",
        "db.system" = "postgresql",
        "db.operation.name" = "select",
        "db.collection.name" = %collection,
        "postrust.embed.relation" = relation,
        "db.query.text" = Empty,
    )
}

/// The span a plan's database work runs in, named and described as
/// OpenTelemetry's database conventions have it.
///
/// `db.operation.name` and `db.collection.name` rather than the older
/// `db.operation` and `db.sql.table`: the current conventions, and the names
/// an exporter added later will expect. A plan that never reaches the
/// database -- `OPTIONS` -- gets no span, and the OpenAPI document, which is
/// not a plan's, opens its own.
///
/// `db.query.text` is declared empty and filled in by `execute_plan` only when
/// `otel_db_statement` asks for it.
fn db_span(plan: &ActionPlan) -> tracing::Span {
    use postrust_core::plan::MutatePlan;

    let (operation, collection) = match plan {
        ActionPlan::Info(_) => return tracing::Span::none(),
        ActionPlan::Db(DbActionPlan::Read(tree)) => ("select", &tree.root.from),
        ActionPlan::Db(DbActionPlan::MutateRead { mutate, .. }) => match mutate {
            MutatePlan::Insert { target, .. } => ("insert", target),
            MutatePlan::Update { target, .. } => ("update", target),
            MutatePlan::Delete { target, .. } => ("delete", target),
        },
        ActionPlan::Db(DbActionPlan::Call { call, .. }) => ("call", &call.function),
    };
    debug_span!(
        "db.query",
        "db.system" = "postgresql",
        "db.operation.name" = operation,
        "db.collection.name" = %collection,
        "db.query.text" = Empty,
    )
}

/// The plan media type a request asked for, when that is all it will accept.
///
/// A request that would also take JSON gets JSON; one that will take only the
/// plan is refused, and the message names what it asked for.
fn requested_plan(api_request: &ApiRequest) -> Option<String> {
    use postrust_core::api_request::MediaType;

    // Named back with their parameters, since that is what was asked for: a
    // plan for CSV and a plan for JSON are different requests, and a client
    // told only that "application/vnd.pgrst.plan+json" is unavailable has not
    // been told which of its requests was refused.
    let accepted: Vec<String> = api_request
        .accept_media_types
        .iter()
        .filter(|media| matches!(media, MediaType::Plan { .. }))
        .map(MediaType::to_mime)
        .collect();

    match accepted.len() == api_request.accept_media_types.len() && !accepted.is_empty() {
        true => Some(accepted.join(", ")),
        false => None,
    }
}

/// Which kind of mutation this request is, if it is one.
fn mutation_kind(api_request: &ApiRequest) -> Option<postrust_core::api_request::Mutation> {
    use postrust_core::api_request::{Action, DbAction};

    match &api_request.action {
        Action::Db(DbAction::RelationMut { mutation, .. }) => Some(mutation.clone()),
        _ => None,
    }
}

/// Split a leading `WITH ... AS (...)` off the front of a statement.
///
/// Returns the clause -- with its trailing space, or empty when there is none
/// -- and the statement that follows it. A `WITH` containing an `INSERT`,
/// `UPDATE` or `DELETE` may only appear at the top level, so anything that
/// wraps the statement has to wrap what follows the clause and put the clause
/// back in front.
fn split_leading_cte(sql: &str) -> (String, &str) {
    let Some(open) = sql.strip_prefix("WITH ").and_then(|rest| rest.find('(')) else {
        return (String::new(), sql);
    };
    let open = open + "WITH ".len();

    let mut depth = 0usize;
    let mut quoted = None::<char>;
    for (index, ch) in sql[open..].char_indices() {
        match (quoted, ch) {
            (Some(quote), ch) if ch == quote => quoted = None,
            (Some(_), _) => {}
            (None, '\'') | (None, '"') => quoted = Some(ch),
            (None, '(') => depth += 1,
            (None, ')') => {
                depth -= 1;
                if depth == 0 {
                    let end = open + index + 1;
                    return (format!("{} ", &sql[..end]), sql[end..].trim_start());
                }
            }
            _ => {}
        }
    }

    (String::new(), sql)
}

/// The prefix given to primary key columns added only to build `Location`.
const LOCATION_KEY_PREFIX: &str = "pgrst_location_";

/// The column a media handler's statement carries its row count in.
///
/// Named like the other bookkeeping columns so it cannot collide with anything
/// the request selected. Never reaches the client: the response body is the
/// rendered value, read from the first column.
const MEDIA_ROW_COUNT_COLUMN: &str = "pgrst_media_rows";

/// Whether the request's body is part of what it asks for: a write that is not
/// a deletion, or a function called with POST.
fn takes_body(api_request: &ApiRequest) -> bool {
    use postrust_core::api_request::{Action, DbAction, InvokeMethod, Mutation};

    match &api_request.action {
        Action::Db(DbAction::RelationMut { mutation, .. }) => !matches!(mutation, Mutation::Delete),
        Action::Db(DbAction::Routine { invoke_method, .. }) => {
            matches!(invoke_method, InvokeMethod::Inv)
        }
        _ => false,
    }
}

/// Whether a body of the request's `Content-Type` can be what it asks for.
///
/// Text, XML and bytes are one value. A function can take that as its argument,
/// and rows cannot be read from it: `fetch` calls a string `text/plain`, so JSON
/// sent without a `Content-Type` was written as a row of defaults.
///
/// Any other type is read as JSON, and refused in compatibility mode, as
/// PostgREST does.
fn reads_body_type(api_request: &ApiRequest, compat_mode: bool) -> bool {
    use postrust_core::api_request::{Action, DbAction, MediaType};

    match &api_request.content_media_type {
        MediaType::ApplicationJson
        | MediaType::ArrayJson { strip_nulls: false }
        | MediaType::UrlEncoded
        | MediaType::TextCsv => true,
        MediaType::OctetStream | MediaType::TextPlain | MediaType::TextXml => {
            matches!(api_request.action, Action::Db(DbAction::Routine { .. }))
        }
        _ => !compat_mode,
    }
}

/// Whether this request writes the row its URL names.
fn is_upsert(api_request: &ApiRequest) -> bool {
    use postrust_core::api_request::{Action, DbAction, Mutation};

    matches!(
        &api_request.action,
        Action::Db(DbAction::RelationMut {
            mutation: Mutation::SingleUpsert,
            ..
        })
    )
}

/// The `Location` of a newly created row, and removal of the key columns that
/// were added to find it.
///
/// `/projects?id=eq.7` -- the address the row can be read back from, which is
/// what a 201 is required to give. A key column that came back null is
/// addressed with `is.null`, since `eq.` would match nothing.
fn build_location(
    api_request: &ApiRequest,
    rows: &mut [serde_json::Value],
    keys: &[String],
) -> Option<String> {
    if keys.is_empty() {
        return None;
    }

    let table = api_request.path.rsplit('/').next()?;
    let mut conditions = Vec::with_capacity(keys.len());

    for key in keys {
        let value = rows
            .first()?
            .get(key)
            .or_else(|| rows.first()?.get(format!("{}{}", LOCATION_KEY_PREFIX, key)))?;
        conditions.push(match value {
            serde_json::Value::Null => format!("{}=is.null", urlencode(key)),
            serde_json::Value::String(text) => {
                format!("{}=eq.{}", urlencode(key), urlencode(text))
            }
            other => format!("{}=eq.{}", urlencode(key), urlencode(&other.to_string())),
        });
    }

    for row in rows.iter_mut() {
        if let Some(object) = row.as_object_mut() {
            for key in keys {
                object.remove(&format!("{}{}", LOCATION_KEY_PREFIX, key));
            }
        }
    }

    Some(format!("/{}?{}", table, conditions.join("&")))
}

/// Percent-encode everything a query-string value may not carry literally.
fn urlencode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(*byte as char)
            }
            other => encoded.push_str(&format!("%{:02X}", other)),
        }
    }
    encoded
}

/// Whether this request must carry a body.
///
/// Insert, update and upsert all write values that can only come from one.
/// A delete names its rows in the query string, and a function call may take
/// no arguments at all.
fn needs_payload(api_request: &ApiRequest) -> bool {
    use postrust_core::api_request::{Action, DbAction, Mutation};

    matches!(
        &api_request.action,
        Action::Db(DbAction::RelationMut {
            mutation: Mutation::Create | Mutation::Update | Mutation::SingleUpsert,
            ..
        })
    )
}

/// The `Authorization` header a request carries, as authentication reads it.
///
/// A value that is not visible ASCII is no header at all: it cannot be a
/// bearer token, and it is answered as a request that sent none.
pub fn authorization(headers: &http::HeaderMap) -> Option<&str> {
    headers
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
}

/// A request's headers as `postrust_auth` takes them. Bytes, so that one
/// cookie that is not ASCII does not take the rest of its header with it.
pub fn header_pairs(headers: &http::HeaderMap) -> Vec<(&str, &[u8])> {
    headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_bytes()))
        .collect()
}

/// Who a request is, from the token it carries: in `Authorization`, or where
/// a Hasura JWT secret says.
///
/// The one place a request is authenticated: REST calls this, and so does a
/// host's own route that wants its caller to be who REST would say it is --
/// the server's `User` extractor. Through the token cache where one is
/// configured, the anonymous role when no token is sent, and a failure
/// classified as PostgREST classifies it, for [`error_response`] to answer.
///
/// Keys fetched from a JWKS URL may need fetching first: the one await in
/// authenticating, and one that awaits nothing for a token whose key is
/// already held. See `postrust_auth::jwks`.
///
/// The `auth` span is at debug, beneath the request's own span at info: with
/// the default filter it is never created, and a disabled span is a check of
/// a cached flag. Its fields are evaluated only when something is listening.
/// `jwt.cache` says whether the token cache answered: `hit`, `miss`, or
/// `bypassed` for a request with no token to look up. Absent where no cache
/// is configured. The cache counts the same outcomes for a metric; see
/// `JwtCache::stats`.
pub async fn authenticate<S: State>(
    state: &S,
    headers: &http::HeaderMap,
) -> Result<postrust_auth::AuthResult, postrust_core::Error> {
    let pairs = header_pairs(headers);
    postrust_auth::ensure_keys_for(&pairs, state.jwt_config()).await;
    let auth_span = debug_span!("auth", role = Empty, "jwt.cache" = Empty);
    let auth_result = auth_span
        .in_scope(|| match state.jwt_cache() {
            Some(cache) => {
                let (result, outcome) =
                    cache.authenticate_request_with_outcome(&pairs, state.jwt_config());
                auth_span.record("jwt.cache", outcome.as_str());
                result
            }
            None => postrust_auth::authenticate_request(&pairs, state.jwt_config()),
        })
        .map_err(auth_failure)?;
    auth_span.record("role", auth_result.role.as_str());
    Ok(auth_result)
}

/// [`jwt_error`], for the refusals it has no variant for. A token that
/// verified and claims the wrong thing is PGRST303, as any such token is, and
/// one that is not a token this server takes is PGRST301.
fn auth_failure(failure: postrust_auth::AuthFailure) -> postrust_core::Error {
    use postrust_auth::AuthFailure;

    match failure {
        AuthFailure::Jwt(error) => jwt_error(error),
        AuthFailure::HasuraClaims(error) => postrust_core::Error::JwtClaim(error.message),
        AuthFailure::TokenType | AuthFailure::UnmappedRole => {
            postrust_core::Error::JwtClaim(failure.to_string())
        }
        other => postrust_core::Error::InvalidJwt(other.to_string()),
    }
}

/// Classify a JWT failure the way PostgREST reports it.
///
/// A token that could not be read at all and one that was read and found
/// wanting are different answers to the client: the first says the credential
/// is unusable, the second says what about it was unacceptable. PostgREST
/// gives them different codes, and clients branch on them.
fn jwt_error(error: postrust_auth::JwtError) -> postrust_core::Error {
    use postrust_auth::JwtError;

    match error {
        JwtError::NoIdentity => postrust_core::Error::MissingAuth,
        JwtError::SecretMissing => postrust_core::Error::JwtSecretMissing,
        // Read, and found wanting: the token itself is intact, and what it
        // claims is what was not accepted.
        JwtError::Claim(fault) => postrust_core::Error::JwtClaim(fault.to_string()),
        JwtError::InvalidSignature => {
            postrust_core::Error::InvalidJwt("JWT cryptographic operation failed".into())
        }
        JwtError::InvalidHeaderFormat => {
            postrust_core::Error::InvalidJwt("Unsupported token type".into())
        }
        JwtError::NoSuitableKey => postrust_core::Error::NoSuitableJwtKey,
    }
}

/// Execute an action plan.
///
/// Returns the transaction it ran in, still open, for the caller to commit
/// once the response is known to be one it can send. `None` where there is
/// nothing to commit: no statement ran, or a read already committed.
async fn execute_plan<'s, S: State>(
    state: &'s S,
    api_request: &ApiRequest,
    plan: &ActionPlan,
    auth: &postrust_auth::AuthResult,
    added_join_columns: &[String],
) -> Result<(QueryResult, Option<<S::Db as Db>::Tx<'s>>), postrust_core::Error> {
    match plan {
        ActionPlan::Db(db_plan) => {
            // A media type the schema renders itself replaces the whole
            // response body: the aggregate is applied over the rows the
            // request selected, so it sees exactly what would otherwise have
            // been serialised as JSON.
            let media_handler = {
                let schema_cache = state.schema_cache().await;
                read_target(api_request, Some(db_plan), &schema_cache).and_then(|qi| {
                    api_request.accept_media_types.iter().find_map(|media| {
                        schema_cache
                            .media_handler(
                                &api_request.schema,
                                media.content_type(),
                                &qi,
                                has_default_select(&api_request.query_params.select),
                            )
                            .map(|(handler, resolved)| {
                                (
                                    resolved.to_string(),
                                    format!(
                                        "{}.{}",
                                        postrust_sql::escape_ident(&handler.aggregate.schema),
                                        postrust_sql::escape_ident(&handler.aggregate.name)
                                    ),
                                    // Applied to the table's own row, not to
                                    // the derived one, whenever the derived
                                    // row would be a worse description of it.
                                    // A handler naming a table needs the row
                                    // type by name; one taking `anyelement`
                                    // needs the columns to still *be* what
                                    // they are -- a handler calling
                                    // `ST_AsGeoJSON` cannot find a geometry in
                                    // a row whose geometry this side already
                                    // rendered to jsonb. Only where the
                                    // request did not reshape the rows, since
                                    // then the two are the same rows.
                                    handler.table.is_some()
                                        || has_default_select(&api_request.query_params.select),
                                    handler.base_type.clone(),
                                )
                            })
                    })
                })
            };

            // Content negotiation. A media type is rendered by a builtin, by a
            // handler the schema declared, or by the function's own return
            // type -- and a request that names only types nothing here can
            // render has not been answered by serving it JSON under a
            // `Content-Type` it never asked for. PostgREST refuses it, naming
            // everything that was asked for.
            if media_handler.is_none()
                && declared_media_type(db_plan, api_request).is_none()
                && !api_request
                    .accept_media_types
                    .iter()
                    .any(renders_without_a_handler)
            {
                return Err(postrust_core::Error::InvalidMediaType(
                    api_request
                        .accept_media_types
                        .iter()
                        .map(postrust_core::api_request::MediaType::to_mime)
                        .collect::<Vec<_>>()
                        .join(", "),
                ));
            }

            // The type the response will be rendered as: the first of the
            // accepted types something here renders. Decided once, here, and
            // handed to the response -- a list led by a type nothing renders
            // (`text/unknowntype, text/csv`) is answered as the CSV the check
            // above found, not as whatever happened to come first.
            let negotiated_media = api_request
                .accept_media_types
                .iter()
                .find(|media| renders_without_a_handler(media))
                .cloned();

            // `Prefer: resolution` is reported only for an insert that has
            // something to conflict on: the table's primary key, or the
            // columns `?on_conflict=` named. Without either the preference was
            // ignored and is not claimed (PostgREST's `responsePreferences`).
            let resolution_applies = match db_plan {
                DbActionPlan::MutateRead {
                    mutate: postrust_core::plan::MutatePlan::Insert { pk_cols, .. },
                    ..
                } => !pk_cols.is_empty() || api_request.query_params.on_conflict.is_some(),
                _ => false,
            };

            // Carry the parent's whole row out of the inner query when a
            // computed relationship needs it as an argument. It has to be
            // taken here, where the real table is still in scope: a bare
            // reference to the table yields its composite type, whereas the
            // derived table it becomes one level up yields a `record`.
            let needs_parent_row = added_join_columns.iter().any(|c| c == PARENT_ROW_COLUMN)
                || matches!(&media_handler, Some((_, _, true, _)));
            let db_plan = &if needs_parent_row {
                let mut adjusted = db_plan.clone();
                // A function's result is a relation too, so the row is
                // reachable there by exactly the same means -- which is what
                // makes a computed relationship work on
                // `/rpc/getallvideogames` and not only on a table.
                //
                // Named after the table it returns, not after the function.
                // The builder aliases the call to that table (`FROM
                // test.getallvideogames() AS videogames`), because a computed
                // *column* has to be able to name the row it is a function of.
                // Naming the function here instead asks for a relation that is
                // no longer in scope, and the request that used to work --
                // `?select=name,designer:computed_designers(name)` -- answers
                // `column "getallvideogames" does not exist`.
                let (tree, relation) = match &mut adjusted {
                    DbActionPlan::Read(tree) => {
                        let relation = tree.root.from.name.clone();
                        (Some(tree), relation)
                    }
                    DbActionPlan::Call { read, .. } => {
                        let relation = read
                            .as_ref()
                            .map(|tree| tree.root.from.name.clone())
                            .unwrap_or_default();
                        (read.as_mut(), relation)
                    }
                    // The row is taken inside the statement, by `RETURNING`,
                    // and read back off the CTE as an ordinary column -- so
                    // unlike the two above there is no relation to name here,
                    // and the read tree selects the column rather than a row.
                    DbActionPlan::MutateRead { mutate, read } => {
                        let returning = match mutate {
                            postrust_core::plan::MutatePlan::Insert { returning, .. }
                            | postrust_core::plan::MutatePlan::Update { returning, .. }
                            | postrust_core::plan::MutatePlan::Delete { returning, .. } => {
                                returning
                            }
                        };
                        // A mutation that returns no body has no read tree,
                        // and nothing to embed into either.
                        if read.is_some() && !returning.iter().any(|c| c == PARENT_ROW_COLUMN) {
                            returning.push(PARENT_ROW_COLUMN.to_string());
                        }
                        if let Some(read) = read.as_mut() {
                            if !read.root.select.iter().any(|field| {
                                field.alias.as_deref() == Some(PARENT_ROW_COLUMN)
                                    || field.field.name == PARENT_ROW_COLUMN
                            }) {
                                read.root.select.push(
                                    postrust_core::plan::CoercibleSelectField::simple(
                                        PARENT_ROW_COLUMN,
                                        "",
                                    ),
                                );
                            }
                        }
                        (None, String::new())
                    }
                };

                if let Some(tree) = tree {
                    // An empty select means every column; naming the row would
                    // otherwise replace them rather than join them. One that
                    // names embeds alone is not empty, though no column is left
                    // of it here.
                    if tree.root.select.is_empty() && api_request.query_params.select.is_empty() {
                        tree.root
                            .select
                            .push(postrust_core::plan::CoercibleSelectField::simple("*", ""));
                    }

                    let mut field =
                        postrust_core::plan::CoercibleField::simple(relation, String::new());
                    field.full_row = true;
                    tree.root
                        .select
                        .push(postrust_core::plan::CoercibleSelectField {
                            field,
                            aggregate: None,
                            aggregate_cast: None,
                            cast: None,
                            alias: Some(PARENT_ROW_COLUMN.to_string()),
                            native: false,
                            carries_order: false,
                        });
                }
                adjusted
            } else {
                db_plan.clone()
            };

            // The `Location` of a created row is built from its primary key,
            // which the client may not have selected. The columns are added
            // under names of our own so they cannot collide with anything the
            // request asked for, and are taken back out of the response once
            // the header is built.
            //
            // Only for `Prefer: return=headers-only`, which is the request
            // that has no other way to learn where the row went. A client
            // given the row back can read the key out of it, and PostgREST
            // sends no `Location` there -- so neither does this. Deciding it
            // here also means the key columns are never added to a select
            // that had no use for them.
            let location_keys: Vec<String> = match db_plan {
                DbActionPlan::MutateRead {
                    mutate: postrust_core::plan::MutatePlan::Insert { pk_cols, .. },
                    ..
                } if !is_upsert(api_request) && wants_location(api_request) => pk_cols.clone(),
                _ => Vec::new(),
            };
            // Whether the write created a row or merged into an existing one.
            // The statement is the only place that can say, so the answer is
            // carried out of it as a column and taken back out of the response.
            let reports_inserted = matches!(
                db_plan,
                DbActionPlan::MutateRead {
                    mutate: postrust_core::plan::MutatePlan::Insert {
                        on_conflict: Some(_),
                        reports_inserted: true,
                        ..
                    },
                    ..
                }
            );

            let db_plan = &if location_keys.is_empty() && !reports_inserted {
                db_plan.clone()
            } else {
                let mut adjusted = db_plan.clone();
                if let DbActionPlan::MutateRead {
                    read: Some(tree), ..
                } = &mut adjusted
                {
                    for key in &location_keys {
                        tree.root.select.push(
                            postrust_core::plan::CoercibleSelectField::with_alias(
                                key,
                                "",
                                &format!("{}{}", LOCATION_KEY_PREFIX, key),
                            ),
                        );
                    }
                    if reports_inserted {
                        tree.root
                            .select
                            .push(postrust_core::plan::CoercibleSelectField::simple(
                                postrust_core::query::INSERTED_COLUMN,
                                "boolean",
                            ));
                    }
                }
                adjusted
            };

            // CSV has no types to carry a value in, only text, and the text
            // PostgREST writes is PostgreSQL's own: `t`, `{x,y}`, `12.50`.
            // So the query leaves every column in its own type, and is wrapped
            // below in one that writes them out -- see `write_as_text`.
            let as_csv = negotiated_media == Some(postrust_core::api_request::MediaType::TextCsv)
                && media_handler.is_none()
                && declared_media_type(db_plan, api_request).is_none()
                && (!is_mutation(db_plan) || wants_representation(api_request));
            let mut db_plan = db_plan.clone();
            if let (true, Some(tree)) = (selects_embeds(api_request), read_tree_mut(&mut db_plan)) {
                one_of_each_name(&mut tree.root.select);
            }
            let csv_columns = match as_csv {
                true => native_columns(&mut db_plan),
                false => None,
            };
            let wants_geojson = media_handler.is_none()
                && !as_csv
                && api_request
                    .accept_media_types
                    .iter()
                    .any(|m| matches!(m, postrust_core::api_request::MediaType::GeoJson));

            // In compatibility mode PostgreSQL writes a plain read's rows as
            // JSON, as PostgREST has it do, each column in its own type.
            // Nothing here looks into them, and to decode every value and
            // write it again takes longer than most queries do.
            let by_database = state.config().compat_mode
                && state.config().db_pre_request.is_none()
                && media_handler.is_none()
                && !wants_geojson;
            let written = match &mut db_plan {
                DbActionPlan::Read(tree) if by_database => {
                    let written = written_by_database(api_request, negotiated_media.as_ref());
                    if written.is_some() {
                        tree.root.select.iter_mut().for_each(|f| f.native = true);
                    }
                    written
                }
                _ => None,
            };
            let db_plan = &db_plan;

            // Build SQL
            let query = postrust_core::query::build_query(&ActionPlan::Db(db_plan.clone()))?;

            if !query.has_main() {
                return Ok((QueryResult::default(), None));
            }

            let (mut sql, params) = query.build_main();

            // A `Prefer: count` needs the same query without its page: the
            // total is what the filters match, not what this page returned.
            // LIMIT and OFFSET render as literals, so dropping them leaves the
            // placeholders and their numbering untouched and the count query
            // can be bound with the very same parameters.
            let mut count_sql = match api_request.preferences.count {
                Some(_) => unpaged_sql(db_plan)?,
                None => None,
            };

            // Embed related resources in the same query.
            //
            // Each relation becomes a correlated subselect in the SELECT list,
            // so PostgreSQL builds the nested JSON while it already has the
            // parent row -- one round trip for the whole tree instead of one per
            // relation per level, and no grouping or attaching in this process.
            //
            // Parent columns stay ordinary typed columns, so they are converted
            // to JSON by the same code as a request without embeds and a NUMERIC
            // or timestamp renders identically either way.
            let mut embed_filters = EmbedFilters {
                filters: &api_request.query_params.filters,
                orders: &api_request.query_params.order,
                ranges: &api_request.query_params.ranges,
                logic: &api_request.query_params.logic,
                params: Vec::new(),
                base: params.len(),
                max_rows: api_request.max_rows,
                alias_counter: 0,
                // A schema-declared handler produces the whole body from
                // these rows, so each column reaches the client as *text* --
                // and that is the one place the cast is observable. Keyed on
                // whether there is a handler at all, not on which row shape it
                // wants: `{"id":1}` against PostgREST's `{"id": 1}` is the
                // difference either way.
                rendering: match &media_handler {
                    Some(_) => postrust_core::EmbedRendering::Normalised,
                    None => postrust_core::EmbedRendering::Verbatim,
                },
                spread_as_text: csv_columns.is_some(),
            };

            // The single-query form cannot express a spread, whose columns have
            // to land in the parent object rather than under a key of their
            // own. One anywhere in the tree sends the whole request down the
            // two-query path, which can: taking the single-query path for the
            // plain relations would embed those and drop the spread, since the
            // two-query path only runs when the first produced nothing.
            let embed_parent = {
                let schema_cache = state.schema_cache().await;
                read_target(api_request, Some(db_plan), &schema_cache)
            };
            // A write that answers without its rows has nothing to embed into.
            let has_rows = !matches!(db_plan, DbActionPlan::MutateRead { read: None, .. });
            let embed_level = match embed_parent.clone() {
                Some(parent_qi)
                    if has_rows
                        && api_request.query_params.select.iter().any(|item| {
                            matches!(
                                item,
                                postrust_core::api_request::SelectItem::Relation { .. }
                                    | postrust_core::api_request::SelectItem::SpreadRelation { .. }
                            )
                        }) =>
                {
                    let schema_cache = state.schema_cache().await;
                    // A computed relationship takes the parent's row, which
                    // now reaches here on every path: a read names the table,
                    // and a mutation returns the row out of the statement
                    // where it still has the table's type rather than the
                    // CTE's anonymous one.
                    let parent_row = PARENT_ROW_COLUMN_REF;
                    build_embed_expressions(
                        &schema_cache,
                        &parent_qi,
                        "src",
                        parent_row,
                        &api_request.query_params.select,
                        &mut embed_filters,
                        &[],
                        &[],
                    )?
                }
                _ => EmbedLevel::default(),
            };
            let mut embed_level = embed_level;

            // Which rows the embeds leave: `!inner`, and a filter on whether one
            // matched.
            let predicates = embed_predicates(
                &embed_level,
                &api_request.query_params,
                is_mutation(db_plan),
            )?;

            // Whether an embed decides which rows there are, or in what order.
            // The page can only be taken after that, so the order and the range
            // move out to where the embeds are, whether the rows are a table's,
            // a function's or a write's. A term that names no embed of the
            // request is refused on the way.
            let order = read_tree(db_plan).map_or(&[][..], |tree| &tree.root.order);
            let by_embed = order.iter().any(|term| term.relation.is_some());
            let outside = by_embed || (!predicates.is_empty() && read_tree(db_plan).is_some());
            if let (true, Some(parent_qi)) = (outside, &embed_parent) {
                let schema_cache = state.schema_cache().await;
                embed_level.orders = build_embed_orders(
                    &schema_cache,
                    parent_qi,
                    order,
                    &api_request.query_params.select,
                    &mut embed_filters,
                )?;
            }

            // Filter parameters are appended in the order the predicates were
            // renumbered, so placeholder N in the wrapped SQL lines up with
            // params[N - 1].
            let mut params = params;
            let own_params = params.len();
            params.extend(embed_filters.params);

            // Built whenever there were relations at all, not only when they
            // produced expressions: `clients!inner()` contributes no column
            // but does narrow the parent, and its predicate binds parameters
            // that have already been appended -- left unapplied, the query is
            // sent with more parameters than it uses.
            if embed_level.saw_relations {
                // `!inner` removes parent rows, so it has to be applied before
                // the page is taken. Left where it is, the inner query's
                // LIMIT would run first and the join would then trim an
                // already-truncated page -- a request for one row could come
                // back empty. So the inner query is rebuilt unpaged and the
                // range moves out to the wrapper, after the join.
                //
                // The order moves with it. A filter out here may be answered
                // by a join, which keeps no order of what it reads. What the
                // rows are ordered by comes along as columns, since it need
                // not be among those that were selected.
                //
                // Rebuilding is safe for parameter numbering: LIMIT, OFFSET and
                // ORDER BY bind nothing, so dropping them leaves the
                // placeholders and their count untouched.
                let mut page = None;
                if outside {
                    let mut unpaged = db_plan.clone();
                    if let Some(tree) = read_tree_mut(&mut unpaged) {
                        page = Some(std::mem::take(&mut tree.root.range));
                        let order = std::mem::take(&mut tree.root.order);
                        tree.root.select.extend(order_columns(order));
                    }
                    sql = postrust_core::query::build_query(&ActionPlan::Db(unpaged))?
                        .build_main()
                        .0;
                }

                // Without the columns that are only there for the embeds. A
                // media handler that takes the table's row is given one of them.
                let row_for_handler = matches!(&media_handler, Some((_, _, true, _)));
                let mut projection = match read_tree(db_plan) {
                    Some(tree) => projected_names(&tree.root.select, row_for_handler),
                    None => String::from("src.*"),
                };
                for (field_name, expression) in &embed_level.expressions {
                    if !projection.is_empty() {
                        projection.push_str(", ");
                    }
                    projection.push_str(expression);
                    projection.push_str(" AS ");
                    projection.push_str(&postrust_sql::escape_ident(field_name));
                }
                // A data-modifying `WITH` has to stay at the top level:
                // PostgreSQL refuses one nested inside a subquery, which is
                // where wrapping the whole statement would put it. The clause
                // is lifted out and put back in front of the wrapper.
                let inner_sql = std::mem::take(&mut sql);
                let (with_clause, inner_sql) = split_leading_cte(&inner_sql);
                sql = format!(
                    "{}SELECT {} FROM ({}) AS src",
                    with_clause, projection, inner_sql
                );

                if !predicates.is_empty() {
                    sql.push_str(" WHERE ");
                    sql.push_str(&predicates.join(" AND "));
                }

                if !embed_level.orders.is_empty() {
                    sql.push_str(" ORDER BY ");
                    sql.push_str(&embed_level.orders.join(", "));
                }

                // `!inner` and `?rel=is.null` decide which parent rows survive,
                // so the count has to be taken after them -- the same wrapper,
                // over the unpaged query.
                count_sql = count_sql.map(|base| {
                    let (with_clause, base) = split_leading_cte(&base);
                    let mut counted = format!(
                        "{}SELECT {} FROM ({}) AS src",
                        with_clause, projection, base
                    );
                    if !predicates.is_empty() {
                        counted.push_str(" WHERE ");
                        counted.push_str(&predicates.join(" AND "));
                    }
                    counted
                });

                if let Some(range) = page {
                    if let Some(limit) = range.limit {
                        sql.push_str(&format!(" LIMIT {}", limit));
                    }
                    if range.offset > 0 {
                        sql.push_str(&format!(" OFFSET {}", range.offset));
                    }
                }
            }

            // `application/geo+json` has a rendering of its own even where no
            // schema declares one: a FeatureCollection whose geometry is the
            // table's geometry column and whose properties are the rest. A
            // schema-declared handler overrides it, which is why this only
            // runs when none matched.
            //
            // Asking for GeoJSON from rows that carry no geometry is an error
            // rather than a plain JSON body: the client asked for features,
            // and a list of objects with no geometry is not features.
            let geojson_column = if wants_geojson {
                let schema_cache = state.schema_cache().await;
                // Of a function, the table whose rows it returns, and not one
                // that only has its name.
                let table = match &api_request.action {
                    postrust_core::api_request::Action::Db(
                        postrust_core::api_request::DbAction::Routine { qi, .. },
                    ) => postrust_core::plan::called_table(api_request, qi, &schema_cache),
                    _ => read_target(api_request, Some(db_plan), &schema_cache)
                        .and_then(|qi| schema_cache.get_table(&qi)),
                };
                match table {
                    Some(table) => match geometry_key(table, &api_request.query_params.select) {
                        Some(column) => Some(column),
                        None => return Err(postrust_core::Error::MissingGeometryColumn),
                    },
                    // Nothing this side can name a geometry column on -- a
                    // scalar function, say. Left to the database, which is
                    // where the answer was coming from anyway.
                    None => None,
                }
            } else {
                None
            };

            if let Some((media_type, aggregate, over_row, _)) = &media_handler {
                // The aggregate takes the table's own row type. A derived
                // table yields `record`, which will not cast to it, so where
                // the handler names a table the aggregate is applied to the
                // column carrying the real row -- the same column a computed
                // relationship reads. A handler taking `anyelement` has no
                // such requirement and takes the derived row directly.
                let argument = if *over_row {
                    format!(
                        "pgrst_media.{}",
                        postrust_sql::escape_ident(PARENT_ROW_COLUMN)
                    )
                } else {
                    "pgrst_media".to_string()
                };
                // `count(*)` alongside the handler: both are aggregates over
                // the same set, and the rendered body is one value that has
                // forgotten how many rows went into it. `Content-Range`
                // describes the row set rather than the rendering, so the
                // count has to be carried out of the same statement -- asking
                // again afterwards would be a second snapshot.
                let (with_clause, inner) = split_leading_cte(&sql);
                sql = format!(
                    "{}SELECT {}({})::text AS pgrst_body, count(*) AS {} \
                     FROM ({}) pgrst_media",
                    with_clause, aggregate, argument, MEDIA_ROW_COUNT_COLUMN, inner
                );
                debug!("Rendering {} via {}", media_type, aggregate);
            }

            if let Some(columns) = csv_columns {
                sql = write_as_text(&sql, &columns, &embed_level.expressions);
            }

            if written.is_some() {
                // `.*`, since a column may be called what the rows are.
                sql = format!(
                    "SELECT coalesce(json_agg(pgrst_rows.*), '[]')::text AS pgrst_body, \
                     count(*) AS {MEDIA_ROW_COUNT_COLUMN} FROM ({sql}) pgrst_rows"
                );
            }

            // A driver finds a prepared statement again by its text. What an
            // embed was asked is bound even where the embed is not part of the
            // statement, `clients()&clients.id=eq.1`, and the text is then that
            // of a request with fewer parameters. So it says how many it has.
            if params.len() > own_params {
                let bound = format!(" /* {} parameters */", params.len());
                sql.push_str(&bound);
                count_sql = count_sql.map(|sql| sql + &bound);
            }

            // Onto the `db.query` span this runs in; see `db_span`.
            if state.config().otel_db_statement {
                tracing::Span::current().record("db.query.text", sql.as_str());
            }
            debug!("Executing SQL: {}", sql);
            debug!("With {} parameters", params.len());

            // Everything for this request runs in one transaction, embedding
            // included, which also means a parent row and its children come
            // from one snapshot rather than from two separate reads.
            let mut tx = begin_as_caller(state, api_request, auth).await?;

            // A rendered media type is a single value, not a row set: the
            // aggregate already produced the entire body.
            if let Some((media_type, base_type)) = media_handler
                .as_ref()
                .map(|(m, _, _, base)| (m.clone(), base.clone()))
                .or_else(|| declared_media_type(db_plan, api_request))
            {
                let raw = tx
                    .fetch_raw(&sql, &params, MEDIA_ROW_COUNT_COLUMN)
                    .await
                    .map_err(query_failed)?;

                // The value's type is a domain this side has no mapping for,
                // so it arrives as PostgreSQL's text rendering of it. For
                // anything text-like that rendering *is* the value; for a
                // `bytea` it is `\x` and hex, which describes the bytes
                // rather than being them.
                let mut body = raw
                    .first
                    .map(|bytes| raw_column(bytes, &base_type))
                    .unwrap_or_default();

                // PostgREST reads a handler's value as raw bytes in binary
                // format, and a `jsonb` in binary format begins with a version
                // byte -- which it forwards to the client. Its own suite
                // records the result and marks it: "TODO SOH (start of
                // heading) is being added to results".
                //
                // It is a bug, and the byte makes the body invalid JSON, so it
                // is not something to do by default. Compatibility mode is
                // where this server sets out to be PostgREST rather than to be
                // right, and a client written against PostgREST's bytes gets
                // PostgREST's bytes.
                if state.config().compat_mode && base_type == "jsonb" {
                    body.insert(0, 0x01);
                }

                // A rendered body is still a window on a result set, and
                // PostgREST reports one. The row count comes from the
                // aggregate's own statement where a handler rendered the rows;
                // where the value is a function's media-type domain there was
                // no aggregate, and the rows in hand are the answer.
                let rendered_rows = match media_handler.is_some() {
                    true => raw.count.unwrap_or_default(),
                    false => raw.rows as i64,
                };
                let total = match (&api_request.preferences.count, &count_sql) {
                    (Some(preference), Some(count_sql)) => {
                        resolve_count(
                            &mut tx,
                            preference,
                            count_sql,
                            &params,
                            api_request.max_rows,
                            state.config().otel_db_statement,
                        )
                        .await?
                    }
                    _ => None,
                };
                let content_range = postrust_response::ContentRange::from_pagination(
                    top_level_offset(api_request),
                    rendered_rows,
                    total,
                );

                // What the handler (or the function) set for the response:
                // PostgREST reads the settings after every statement, and a
                // handler is exactly where a `Content-Type` of its own is
                // chosen. One more statement on the same transaction, and
                // only on this path -- a handler is the one thing that can
                // set them here.
                let settings = tx.fetch_values(RESPONSE_SETTINGS, &[]).await?;
                let (guc_headers, guc_status) = response_overrides(settings)?;

                return Ok((
                    QueryResult {
                        status: guc_status.unwrap_or(StatusCode::OK),
                        raw_body: Some((media_type, body)),
                        content_range: Some(content_range),
                        guc_headers,
                        resolution_applies,
                        compat_mode: state.config().compat_mode,
                        ..QueryResult::default()
                    },
                    Some(tx),
                ));
            }

            if let Some(written) = written {
                // As below, a read with nothing after it commits with its query.
                let (raw, total, tx) = match (&api_request.preferences.count, &count_sql) {
                    (Some(preference), Some(count_sql)) => {
                        let raw = tx
                            .fetch_raw(&sql, &params, MEDIA_ROW_COUNT_COLUMN)
                            .await
                            .map_err(query_failed)?;
                        let total = resolve_count(
                            &mut tx,
                            preference,
                            count_sql,
                            &params,
                            api_request.max_rows,
                            state.config().otel_db_statement,
                        )
                        .await?;
                        (raw, total, Some(tx))
                    }
                    _ => {
                        let raw = tx
                            .fetch_raw_and_commit(&sql, &params, MEDIA_ROW_COUNT_COLUMN)
                            .await
                            .map_err(query_failed)?;
                        (raw, None, None)
                    }
                };
                let rows = raw.count.unwrap_or_default();
                let offset = top_level_offset(api_request);
                let content_range =
                    postrust_response::ContentRange::from_pagination(offset, rows, total);
                if content_range.status() == StatusCode::RANGE_NOT_SATISFIABLE {
                    return Ok((past_the_end(Some(content_range), offset, total), tx));
                }
                let result = QueryResult {
                    status: content_range.status(),
                    raw_body: Some(written.body(raw.first.unwrap_or_default(), rows)?),
                    content_range: Some(content_range),
                    media_type: negotiated_media,
                    resolution_applies,
                    compat_mode: state.config().compat_mode,
                    ..QueryResult::default()
                };
                return Ok((result, tx));
            }

            // Embeds already came back with the parent query when the SELECT
            // list carried relations. The second-query path remains for
            // anything the single-query form did not handle -- and only
            // where there are relations to fetch, since the statements after
            // the query can go with it when there is nothing in between.
            let two_query_parent = {
                let schema_cache = state.schema_cache().await;
                read_target(api_request, Some(db_plan), &schema_cache)
            }
            .filter(|_| {
                has_rows
                    && !embed_level.saw_relations
                    && api_request.query_params.select.iter().any(|item| {
                        matches!(
                            item,
                            postrust_core::api_request::SelectItem::Relation { .. }
                                | postrust_core::api_request::SelectItem::SpreadRelation { .. }
                        )
                    })
            });

            // A function can set the response's status and headers, and only
            // it knows whether it did -- so the settings are read back after
            // it has run, on the same transaction. That is a call, a mutation
            // (through a trigger), or any request at all where a pre-request
            // function runs first: PostgREST honours what it sets on a plain
            // read too, a `Cache-Control` say.
            let reads_response_settings = is_mutation(db_plan)
                || matches!(db_plan, DbActionPlan::Call { .. })
                || state.config().db_pre_request.is_some();
            let counts = api_request.preferences.count.is_some() && count_sql.is_some();

            // The query, and with it whatever can go in the same flight. A
            // read with nothing after it commits there and then: committing
            // a read-only transaction changes nothing, so no later refusal
            // needs it open -- and one that reads its settings back reads
            // them in that flight too. A call or a write reads its settings
            // back in the same flight, unless embeds have to be fetched in
            // between.
            let ends_with_the_query =
                is_read_only(api_request) && !counts && two_query_parent.is_none();
            let (mut json_rows, response_settings, mut tx) =
                if ends_with_the_query && !reads_response_settings {
                    let rows = tx
                        .fetch_json_and_commit(&sql, &params)
                        .await
                        .map_err(query_failed)?;
                    (rows, None, None)
                } else if ends_with_the_query {
                    let (rows, settings) = tx
                        .fetch_json_then_and_commit(&sql, &params, RESPONSE_SETTINGS)
                        .await
                        .map_err(query_failed)?;
                    (rows, Some(settings), None)
                } else if reads_response_settings && two_query_parent.is_none() {
                    let (rows, settings) = tx
                        .fetch_json_then(&sql, &params, RESPONSE_SETTINGS)
                        .await
                        .map_err(query_failed)?;
                    (rows, Some(settings), Some(tx))
                } else {
                    let rows = tx.fetch_json(&sql, &params).await.map_err(query_failed)?;
                    (rows, None, Some(tx))
                };

            if let (Some(parent_qi), Some(tx)) = (two_query_parent, tx.as_mut()) {
                embed_relations(
                    state,
                    tx,
                    &parent_qi,
                    &api_request.query_params.select,
                    &mut json_rows,
                    api_request.max_rows,
                )
                .await?;
            }

            let (guc_headers, guc_status) =
                match (reads_response_settings, response_settings, tx.as_mut()) {
                    (false, _, _) => (None, None),
                    (true, settings, tx) => {
                        let settings = match (settings, tx) {
                            (Some(settings), _) => settings,
                            (None, Some(tx)) => tx.fetch_values(RESPONSE_SETTINGS, &[]).await?,
                            (None, None) => {
                                return Err(postrust_core::Error::Internal(
                                    "the response settings were not read".into(),
                                ))
                            }
                        };
                        response_overrides(settings)?
                    }
                };

            // The count runs on the same transaction and so under the same
            // snapshot as the page it describes.
            let total = match (&api_request.preferences.count, &count_sql, tx.as_mut()) {
                (Some(preference), Some(count_sql), Some(tx)) => {
                    resolve_count(
                        tx,
                        preference,
                        count_sql,
                        &params,
                        api_request.max_rows,
                        state.config().otel_db_statement,
                    )
                    .await?
                }
                _ => None,
            };

            // A spread's columns belong to the object above it.
            let spread_columns: std::collections::HashMap<String, Vec<String>> =
                embed_level.spread_columns.iter().cloned().collect();
            for row in json_rows.iter_mut() {
                flatten_spreads(row, &spread_columns);
            }

            // In compatibility mode, or with `PGRST_RPC_UNWRAP` on its own,
            // reshape RPC responses to match PostgREST: un-nest the
            // function-name-keyed column and return a bare value for
            // non-set-returning functions.
            let (mut json_rows, singular) = if state.config().unwrap_rpc_results() {
                if let ActionPlan::Db(DbActionPlan::Call { call, .. }) = plan {
                    unwrap_rpc_rows(json_rows, call)
                } else {
                    (json_rows, false)
                }
            } else {
                (json_rows, false)
            };

            // A function returning `void` has no result to report. PostgREST
            // answers 204 rather than a body of `null`, which is the honest
            // shape for something that returns nothing.
            let returns_void = matches!(
                db_plan,
                DbActionPlan::Call { call, .. } if call.returns_void
            );

            // `Prefer: max-affected` guards against a filter that turned out
            // to match more than the client meant. Nothing has been committed
            // yet, so refusing here undoes the whole statement.
            if let (Some(limit), postrust_core::api_request::PreferHandling::Strict) = (
                api_request.preferences.max_affected,
                &api_request.preferences.handling,
            ) {
                let affected = json_rows.len() as i64;
                let writes = is_mutation(db_plan) || matches!(db_plan, DbActionPlan::Call { .. });
                if writes && affected > limit {
                    return Err(postrust_core::Error::MaxAffectedExceeded(affected));
                }
            }

            // Any row this statement created rather than merged into. Read
            // before the column is taken back out of the response.
            let created_a_row = reports_inserted
                && json_rows.iter().any(|row| {
                    row.get(postrust_core::query::INSERTED_COLUMN)
                        == Some(&serde_json::Value::Bool(true))
                });
            if reports_inserted {
                for row in json_rows.iter_mut() {
                    if let Some(object) = row.as_object_mut() {
                        object.remove(postrust_core::query::INSERTED_COLUMN);
                    }
                }
            }

            // A `PUT` writes the row its URL names, and exactly that row. The
            // filters were applied to the body, so a body naming some other
            // row wrote nothing -- and one naming several wrote several. Both
            // are the same mistake, and PostgreSQL cannot report it because
            // neither is a database error.
            if is_upsert(api_request) && json_rows.len() != 1 {
                return Err(postrust_core::Error::PutMatchingPk);
            }

            // The created row's own address, taken from its key and then
            // removed from the body -- the client asked for a `?select=`, not
            // for the key.
            let location = build_location(api_request, &mut json_rows, &location_keys);

            // A mutation returns the affected rows only when the caller asked
            // for them; otherwise the body is empty whatever the status.
            let omit_body = is_mutation(db_plan) && !wants_representation(api_request);
            // Taken before the rows are dropped: how many a write touched is
            // still the answer to `Content-Range` and to a request for a
            // single object.
            let affected = json_rows.len();
            let rows = if omit_body { Vec::new() } else { json_rows };

            // `application/geo+json` is a rendering of these same rows, done
            // here rather than in SQL so that everything a mutation reports
            // has already happened to them: the status derived, the location
            // taken from the key, the bookkeeping columns removed. Built in
            // SQL it saw the row as the statement left it, and leaked
            // `pgrst_inserted` into a feature's properties.
            let geojson_body = geojson_column
                .as_ref()
                .filter(|_| !omit_body)
                .map(|column| {
                    (
                        "application/geo+json".to_string(),
                        feature_collection(&rows, column),
                    )
                });

            // PostgREST reports the returned window on every successful data
            // response -- reads, mutations and RPC alike, but not on errors or
            // OPTIONS. Without an exact count the total is unknown, which
            // renders as `*` and keeps the status at 200.
            // The window starts where the request asked it to, and `offset`
            // overrides the `Range` header exactly as it does when the plan
            // resolves the range -- otherwise the reported window says 0 for a
            // request that plainly skipped rows.
            let offset = top_level_offset(api_request);

            // What a mutation reports is not a window on a result set. An
            // insert or a delete reports no window at all -- `*` -- because
            // the rows it wrote are not a page of anything; an update reports
            // how many it changed; and an upsert reports nothing, the client
            // having named the row itself. PostgREST draws exactly these
            // lines, and a client reading the header expects them.
            use postrust_core::api_request::Mutation;
            //
            // The total a write reports is how many rows it affected, when the
            // caller asked for a count at all: `exact` and `estimated` do
            // (PostgREST's `shouldCount`), `planned` does not. It is never
            // counted by a second statement -- the write's own rows are the
            // answer.
            let total = match (mutation_kind(api_request), &api_request.preferences.count) {
                (
                    Some(_),
                    Some(
                        postrust_core::api_request::PreferCount::Exact
                        | postrust_core::api_request::PreferCount::Estimated,
                    ),
                ) => Some(affected as i64),
                _ => total,
            };
            let content_range = match mutation_kind(api_request) {
                Some(Mutation::SingleUpsert) => None,
                Some(Mutation::Create) | Some(Mutation::Delete) => {
                    Some(postrust_response::ContentRange::new(1, 0, total))
                }
                Some(Mutation::Update) => Some(postrust_response::ContentRange::new(
                    0,
                    affected as i64 - 1,
                    total,
                )),
                None => Some(postrust_response::ContentRange::from_pagination(
                    offset,
                    rows.len() as i64,
                    total,
                )),
            };

            // An offset past the end of the result is a range the server
            // cannot satisfy, and saying how many rows there actually are is
            // what lets the client correct it. Only reachable with a count
            // preference: without one the total is unknown and there is
            // nothing to be past the end of.
            if content_range
                .as_ref()
                .is_some_and(|range| range.status() == StatusCode::RANGE_NOT_SATISFIABLE)
                && mutation_kind(api_request).is_none()
            {
                // Answered as a response, not as an error: PostgREST builds the
                // 416 like any other read, so it carries the `Content-Range`
                // (`*/total`) and the `Preference-Applied` of the count that
                // found the offset out of bounds. The caller swaps in the
                // error body.
                return Ok((past_the_end(content_range, offset, total), tx));
            }

            let result = QueryResult {
                // A status the function set outright wins: it knows things
                // about the outcome that the request's shape cannot say.
                status: match (guc_status, returns_void) {
                    (Some(status), _) => status,
                    (None, true) => StatusCode::NO_CONTENT,
                    (None, false) => mutation_status(
                        db_plan,
                        api_request,
                        created_a_row,
                        reports_inserted,
                        affected == 0,
                    )
                    .unwrap_or_else(|| {
                        content_range
                            .as_ref()
                            .map(postrust_response::ContentRange::status)
                            .unwrap_or(StatusCode::OK)
                    }),
                },
                rows,
                singular,
                omit_body: omit_body || returns_void,
                affected,
                location,
                content_range,
                guc_headers,
                raw_body: geojson_body,
                media_type: negotiated_media,
                resolution_applies,
                compat_mode: state.config().compat_mode,
                ..Default::default()
            };
            // Committed by the caller, once the response is known to be one
            // it can send: refusals still to come undo the write.
            Ok((result, tx))
        }
        ActionPlan::Info(info_plan) => {
            use postrust_core::plan::InfoPlan;

            // Return appropriate metadata based on the info type
            let response_data = match info_plan {
                InfoPlan::OpenApiSpec => {
                    if let Some(document) = describe_schema(state, api_request, auth).await? {
                        return Ok((document, None));
                    }
                    // Return basic server info for root endpoint
                    serde_json::json!({
                        "name": "postrust",
                        "version": env!("CARGO_PKG_VERSION"),
                        "description": "PostgREST-compatible REST API for PostgreSQL"
                    })
                }
                InfoPlan::RelationInfo(qi) => {
                    serde_json::json!({
                        "schema": qi.schema,
                        "name": qi.name,
                        "type": "relation"
                    })
                }
                InfoPlan::RoutineInfo(qi) => {
                    serde_json::json!({
                        "schema": qi.schema,
                        "name": qi.name,
                        "type": "routine"
                    })
                }
            };

            Ok((
                QueryResult {
                    status: StatusCode::OK,
                    rows: vec![response_data],
                    ..Default::default()
                },
                None,
            ))
        }
    }
}

/// The OpenAPI document, where the request is one for it.
///
/// Only where `openapi_root` is on, since the document tells whoever asks what
/// the schema holds. Then it is any `GET` of the root in compatibility mode, as
/// in PostgREST, and by default one that asks for it by its media type. The
/// root otherwise answers with a few words about this server.
async fn describe_schema<S: State>(
    state: &S,
    api_request: &ApiRequest,
    auth: &postrust_auth::AuthResult,
) -> Result<Option<QueryResult>, postrust_core::Error> {
    use postrust_core::api_request::{Action, DbAction, MediaType};

    let config = state.config();
    let accepted = &api_request.accept_media_types;
    if !matches!(api_request.action, Action::Db(DbAction::SchemaRead { .. }))
        || !(config.compat_mode || (config.openapi_root && accepted.contains(&MediaType::OpenApi)))
    {
        return Ok(None);
    }
    if config.openapi_root && config.openapi_mode == postrust_core::OpenApiMode::Disabled {
        return Err(postrust_core::Error::RootMetadataDisabled);
    }
    // PostgREST's `inspectPlan` produces the document as OpenAPI, JSON or
    // anything, and refuses the rest. Whichever it was, it is labelled as what
    // it is. Compatibility mode refuses the same with no document to serve.
    if !accepted.is_empty()
        && !accepted.iter().any(|media| {
            matches!(
                media,
                MediaType::OpenApi | MediaType::ApplicationJson | MediaType::Any
            )
        })
    {
        return Err(postrust_core::Error::InvalidMediaType(
            accepted
                .iter()
                .map(MediaType::to_mime)
                .collect::<Vec<_>>()
                .join(", "),
        ));
    }
    if !config.openapi_root {
        return Ok(None);
    }

    let schema = &api_request.schema;
    let span = debug_span!(
        "db.query",
        "db.system" = "postgresql",
        "db.operation.name" = "select",
        "db.query.text" = Empty,
    );
    if config.otel_db_statement {
        span.record("db.query.text", crate::openapi::statements());
    }
    let (described, tx) = async {
        let mut tx = begin_as_caller(state, api_request, auth).await?;
        let described = Description::fetch(&mut tx, config, schema)
            .await
            .map_err(query_failed)?;
        Ok::<_, postrust_core::Error>((described, tx))
    }
    .instrument(span)
    .await?;
    // Done with here, so that no connection waits for the document.
    tx.commit()
        .instrument(commit_span())
        .await
        .map_err(query_failed)?;

    let schema_cache = state.schema_cache().await;
    let document = described.document(config, &schema_cache, schema, state.base_path());
    let result = QueryResult {
        status: StatusCode::OK,
        raw_body: Some((
            MediaType::OpenApi.content_type().to_string(),
            document.into_bytes(),
        )),
        ..Default::default()
    };
    Ok(Some(result))
}

/// Begin a transaction and make it the caller's.
async fn begin_as_caller<'s, S: State>(
    state: &'s S,
    api_request: &ApiRequest,
    auth: &postrust_auth::AuthResult,
) -> Result<<S::Db as Db>::Tx<'s>, postrust_core::Error> {
    // `SET LOCAL ROLE` and `set_config(..., true)` are scoped to a
    // transaction. Sent on a bare pooled connection they apply to their own
    // implicit single-statement transaction and are gone before the next
    // statement runs, so the query executed as the pool's login role with no
    // JWT claims set -- row-level security and role grants were not being
    // applied at all. PostgreSQL says so in its log: "SET LOCAL can only be
    // used in transaction blocks".
    //
    // A connection that cannot be had is logged here, at error, because
    // nothing later will: the query's own logging never runs. It is the pool
    // running dry -- every connection busy for longer than `db_pool_timeout`
    // -- or the database out of reach, and either is the operator's to fix,
    // not the client's. The client is told only that the service is
    // unavailable; the line carries the cause, and the request's `request_id`
    // and `trace_id` with it.
    //
    // The function's own settings go on after the role's, so they win. Read
    // before the transaction begins, so that no connection waits for the cache.
    let own_settings = match &api_request.action {
        postrust_core::api_request::Action::Db(postrust_core::api_request::DbAction::Routine {
            ..
        }) => {
            postrust_core::plan::called_settings(api_request, &*state.schema_cache().await).to_vec()
        }
        _ => Vec::new(),
    };

    // Timed for the pool's wait metric when a host is measuring it; see
    // `crate::observe`. A failure is timed too: a wait that ended in
    // `db_pool_timeout` is the one most worth seeing.
    let begin_timer = crate::observe::begin_timer();
    let begun = state.db().begin().await;
    crate::observe::transaction_begun(begin_timer);
    let mut tx = begun.map_err(|e| {
        error!("Could not begin a transaction: {}", e);
        postrust_core::Error::ConnectionPool(e.to_string())
    })?;

    // Make the transaction the caller's: its isolation level, read-only for a
    // read, the role and every setting a policy or function reads back, and
    // `db_pre_request`. See `Session` for each, and for the order they have to
    // go in.
    //
    // They are queued rather than run: they go out with the query, in one
    // flight where the driver can pipeline, and a failure among them is the
    // query's.
    let mut session =
        postrust_core::Session::new(state.config(), auth.role.clone(), auth.claim_settings());
    for (name, value) in own_settings {
        session = match name.as_str() {
            // `read uncommitted`, the one level without a name here, is
            // `read committed` in PostgreSQL.
            "default_transaction_isolation" => session.isolation(Some(
                postrust_core::config::IsolationLevel::parse_config(&value)
                    .unwrap_or(postrust_core::config::IsolationLevel::ReadCommitted),
            )),
            _ => session.setting(name, value),
        };
    }
    session
        .schema(api_request.schema.clone())
        .request(api_request.method.clone(), api_request.path.clone())
        .headers(&api_request.headers)
        .cookies(&api_request.cookies)
        .trace_id(api_request.trace_id.map(|t| t.to_string()))
        .timezone(api_request.preferences.timezone.clone())
        .read_only(is_read_only(api_request))
        .apply(&mut tx);
    Ok(tx)
}

/// The error a failed query is answered with, once it has been logged.
///
/// A logged failure names the driver's account of it, which says more than the
/// response is allowed to. Only faults are logged at error level; see
/// [`query_error_log`].
fn query_failed(e: postrust_core::db::DbError) -> postrust_core::Error {
    match query_error_log(&e) {
        QueryErrorLog::RefusedBefore => debug!("Refused before the query: {}", e),
        QueryErrorLog::Refused(status) => debug!("Query refused with {}: {}", status.as_u16(), e),
        QueryErrorLog::Fault => error!("Query error: {}", e),
    }
    postrust_core::Error::from(e)
}

/// How a failed query is logged.
#[derive(Debug, PartialEq, Eq)]
enum QueryErrorLog {
    /// A queued statement refused the request: a pre-request function raising
    /// to say no. Debug.
    RefusedBefore,
    /// The schema answering the request on purpose, with a 4xx: a function
    /// raising a `PT` status or `PGRST`, a constraint, a value that is not of
    /// its column's type. Debug.
    Refused(http::StatusCode),
    /// Everything else, and every connection failure. Error.
    Fault,
}

/// Which of [`QueryErrorLog`] a failed query is.
///
/// A log line at error level for every refusal buries the failures that are
/// faults: a schema that answers "not found" by raising `PT404` produced one
/// for each such request, with nothing to tell it from a broken query.
///
/// Decided by SQLSTATE, not by the status the response carries. Many faults
/// are answered with a 4xx too -- SQL the planner got wrong (`42601`,
/// `42703`), a table the schema cache still lists after it was dropped
/// (`42P01`), a missing grant (`42501`), a bare `RAISE EXCEPTION` (`P0001`) or
/// a division by zero in a function -- and each of those needs someone to
/// look at it. Only the classes that are the request meeting a rule the
/// schema states are refusals.
fn query_error_log(e: &postrust_core::db::DbError) -> QueryErrorLog {
    if e.is_connection() {
        return QueryErrorLog::Fault;
    }
    if e.was_queued() {
        return QueryErrorLog::RefusedBefore;
    }
    let Some(database) = e.as_database() else {
        return QueryErrorLog::Fault;
    };
    let status = database.status_code();
    let code = database.code.as_str();
    let refusal = match code {
        // Raised on purpose to answer with a status.
        "PGRST" => true,
        _ if code.starts_with("PT") => true,
        // Integrity constraints: a duplicate key, a check, a foreign key.
        _ if code.starts_with("23") => true,
        // Data exceptions on what the client sent: a value that is not an
        // integer, a date out of range, a string too long. Not division by
        // zero, which is a function's arithmetic rather than its input.
        "22012" => false,
        _ if code.starts_with("22") => status == http::StatusCode::BAD_REQUEST,
        // A write in the read-only transaction a GET runs in, or one the
        // view cannot take: the method was the client's choice.
        "25006" => true,
        _ if database.is_unwritable_view() => true,
        _ => false,
    };
    match refusal && status.is_client_error() {
        true => QueryErrorLog::Refused(status),
        false => QueryErrorLog::Fault,
    }
}

/// What the function set for the response: its headers and its status, from
/// the rows [`RESPONSE_SETTINGS`] returned, and checked.
fn response_overrides(
    settings: Vec<Vec<serde_json::Value>>,
) -> Result<(Option<String>, Option<StatusCode>), postrust_core::Error> {
    let row = first_row(settings)?;
    // Empty is absent. Once any transaction on this
    // connection has defined a custom setting, PostgreSQL
    // keeps the name for the rest of the session and
    // reports it as `''` rather than null -- so a request
    // that set nothing would otherwise inherit "the empty
    // headers" from whichever request last set some.
    let setting = |index: usize| {
        row.get(index)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string)
    };
    let (guc_headers, guc_status) = (setting(0), setting(1));

    // Both are the function's own words, so both are checked before
    // they reach the response: a malformed one is a fault in the
    // schema, and saying so is more use than a header the client
    // cannot see or a status it cannot explain.
    //
    // That includes each name and value being one HTTP can carry. The
    // response is only built after the commit, and a header it cannot
    // hold -- a newline in a value, a space in a name -- failed there,
    // where it was too late to undo the function's writes.
    if let Some(headers) = &guc_headers {
        let sendable = postrust_response::parse_guc_headers(headers).is_some_and(|headers| {
            headers.iter().all(|(name, value)| {
                http::HeaderName::try_from(name.as_str()).is_ok()
                    && http::HeaderValue::try_from(value.as_str()).is_ok()
            })
        });
        if !sendable {
            return Err(postrust_core::Error::InvalidGucHeaders);
        }
    }
    let guc_status = match guc_status {
        None => None,
        Some(status) => Some(
            status
                .trim()
                .parse::<u16>()
                .ok()
                .and_then(|code| StatusCode::from_u16(code).ok())
                .ok_or(postrust_core::Error::InvalidGucStatus)?,
        ),
    };

    Ok((guc_headers, guc_status))
}

/// A function's response settings, read back after it ran.
const RESPONSE_SETTINGS: &str = "SELECT current_setting('response.headers', true), \
                                 current_setting('response.status', true)";

/// What the resource this request names allows, or why it cannot say.
///
/// The path is resolved by the same parser the handler uses rather than by
/// splitting on `/` here, so a percent-encoded table name, an `Accept-Profile`
/// naming another schema, and the `/rpc/` prefix all mean what they mean
/// everywhere else.
pub async fn allow<S: State>(
    state: &S,
    probe: http::Request<bytes::Bytes>,
) -> Result<String, postrust_core::Error> {
    use postrust_core::api_request::Action;

    let api_request = parse_request(
        &probe,
        state.default_schema(),
        state.schemas(),
        state.config().db_max_rows,
    )?;

    let schema_cache = state.schema_cache().await;
    match &api_request.action {
        Action::RelationInfo(qi) => Ok(schema_cache.require_table(qi)?.allow()),
        Action::RoutineInfo { qi, .. } => Ok(routine_allow(schema_cache.get_routines(qi))),
        // The schema description, which is read and nothing else.
        _ => Ok("OPTIONS,GET,HEAD".to_string()),
    }
}

/// The methods a function answers, for the `Allow` of an OPTIONS.
///
/// A volatile function may change data, so it is reachable only by POST. One
/// that cannot can also be read, and is offered under GET and HEAD as well.
/// An overloaded name is readable when any of its overloads is.
fn routine_allow(routines: Option<&Vec<postrust_core::schema_cache::Routine>>) -> String {
    let readable = routines.is_some_and(|routines| {
        routines.iter().any(|routine| {
            !matches!(
                routine.volatility,
                postrust_core::schema_cache::FuncVolatility::Volatile
            )
        })
    });

    match readable {
        true => "OPTIONS,GET,HEAD,POST".to_string(),
        false => "OPTIONS,POST".to_string(),
    }
}

/// Reshape RPC rows for PostgREST-compatibility mode.
///
/// `SELECT * FROM func(...)` names its single output column after the function
/// (for scalar/`json` returns), which serializes to rows like
/// `[{"func": <value>}]`. PostgREST instead returns the bare value. This
/// un-nests that wrapper column and reports whether the result should be
/// rendered as a single (un-arrayed) value — i.e. when the function is not
/// set-returning.
///
/// The decision is driven by the plan's return-type metadata: composite and
/// `record` returns (`RETURNS TABLE`, row types) have real output columns and
/// are never un-nested, even when a single column happens to share the
/// function's name (e.g. `CREATE FUNCTION foo() RETURNS TABLE(foo int)`).
fn unwrap_rpc_rows(
    rows: Vec<serde_json::Value>,
    call: &CallPlan,
) -> (Vec<serde_json::Value>, bool) {
    let singular = !call.returns_set;

    if call.returns_composite {
        return (rows, singular);
    }

    let fname = call.function.name.as_str();
    let unwrapped = rows
        .into_iter()
        .map(|row| match row {
            serde_json::Value::Object(ref map) if map.len() == 1 && map.contains_key(fname) => {
                map.get(fname).cloned().unwrap_or(serde_json::Value::Null)
            }
            other => other,
        })
        .collect();

    (unwrapped, singular)
}

/// A column of the main query, for [`write_as_text`].
struct CsvColumn {
    name: String,
    /// The cast the request asked of it.
    cast: Option<String>,
    /// Whether it is [`postrust_core::query::INSERTED_COLUMN`], which is read
    /// by this process and not written.
    is_inserted: bool,
}

/// Have the plan select every column in its own type, for [`write_as_text`] to
/// write out, and say which columns those are, in order.
///
/// A column this process cannot decode is otherwise selected as JSON, whose
/// text is not the value's. The casts are taken out here, since [`write_as_text`]
/// applies them.
///
/// `None` where the columns are not known before the query runs, as with a
/// function returning a `record`. Those rows are written from their JSON.
fn native_columns(plan: &mut DbActionPlan) -> Option<Vec<CsvColumn>> {
    let tree = match plan {
        DbActionPlan::Read(tree) => tree,
        DbActionPlan::MutateRead { read, .. } => read.as_mut()?,
        DbActionPlan::Call {
            read: Some(tree), ..
        } => tree,
        DbActionPlan::Call { call, read: None } => {
            let known = !call.returns_composite
                && call.return_type.as_deref().is_some_and(|t| t != "record");
            if !known {
                return None;
            }
            call.return_type = None;
            return Some(vec![CsvColumn {
                name: call.function.name.clone(),
                cast: None,
                is_inserted: false,
            }]);
        }
    };

    let select = &mut tree.root.select;
    if select.is_empty() || select.iter().any(|field| field.field.name == "*") {
        return None;
    }
    let columns = select.iter_mut().filter_map(|field| {
        field.native = true;
        // What `Prefer: timezone` renders a `timestamptz` with. Its text is
        // in the session's zone too.
        if field.field.transform.as_deref() == Some("to_jsonb") {
            field.field.transform = None;
        }
        // Inside an aggregate the cast is part of what is computed. The one on
        // its result is not.
        let cast = match &field.aggregate {
            None => field.cast.take(),
            Some(_) => field.aggregate_cast.take(),
        };
        // The wrapper that joins the embeds has dropped what is only for them.
        (!is_for_embeds(field)).then(|| CsvColumn {
            name: postrust_core::query::QueryBuilder::output_name(field),
            cast,
            is_inserted: field.field.name == postrust_core::query::INSERTED_COLUMN,
        })
    });
    Some(columns.collect())
}

/// A value as its type writes it, which is what PostgREST's CSV holds.
///
/// That is not always the cast to `text`: `true::text` is `true` where a
/// boolean writes `t`, a `char(4)` loses its padding, and an `inet` gains a
/// netmask. `format` uses the type's own output, but turns a null into empty
/// text, so a null is kept apart. `IS DISTINCT FROM` because `IS NULL` is true
/// of a composite whose fields are all null.
fn as_text(value: &str) -> String {
    format!("CASE WHEN {value} IS DISTINCT FROM NULL THEN pg_catalog.format('%s', {value}) END")
}

/// Wrap the main query in one that writes its columns as PostgreSQL's text.
///
/// The columns are taken by position, since a request may select the same name
/// twice. The embeds come after the query's own columns and stay JSON, which
/// is what they are in PostgREST's CSV too.
///
/// `OFFSET 0` keeps PostgreSQL from merging the two queries. Merged, a column
/// that is an expression is worked out for each mention of it, and [`as_text`]
/// has two: a computed column would be called twice for every row.
fn write_as_text(sql: &str, columns: &[CsvColumn], embeds: &[(String, String)]) -> String {
    let mut projection = Vec::new();
    for (index, column) in columns.iter().enumerate() {
        let value = match &column.cast {
            _ if column.is_inserted => format!("c{index}"),
            Some(cast) => as_text(&format!("c{index}::{cast}")),
            None => as_text(&format!("c{index}")),
        };
        let name = postrust_sql::escape_ident(&column.name);
        projection.push(format!("{value} AS {name}"));
    }
    for (index, (name, _)) in embeds.iter().enumerate() {
        let name = postrust_sql::escape_ident(name);
        projection.push(format!("c{} AS {name}", columns.len() + index));
    }
    let names: Vec<String> = (0..columns.len() + embeds.len())
        .map(|index| format!("c{index}"))
        .collect();
    // Embeds without a column may be all that was asked for.
    let names = match names.is_empty() {
        true => String::new(),
        false => format!("({})", names.join(", ")),
    };

    let (with_clause, inner) = split_leading_cte(sql);
    format!(
        "{with_clause}SELECT {} FROM (SELECT * FROM ({inner}) AS pgrst_rows OFFSET 0) \
         AS pgrst_csv{names}",
        projection.join(", "),
    )
}

/// Whether a column is selected for the embeds alone: one they are joined on, or
/// the whole row, which a computed relationship takes.
fn is_for_embeds(field: &postrust_core::plan::CoercibleSelectField) -> bool {
    let joins = |alias: &String| *alias == postrust_core::embed::join_name(&field.field.name);
    field.field.full_row
        || field.field.name == PARENT_ROW_COLUMN
        || field.alias.as_ref().is_some_and(joins)
}

/// The columns of the parent's query that were asked for, by name, for the
/// wrapper that joins the embeds. `with_row` keeps the whole row as well.
fn projected_names(select: &[postrust_core::plan::CoercibleSelectField], with_row: bool) -> String {
    if select.iter().any(|field| field.field.name == "*") {
        return "src.*".to_string();
    }
    let name = postrust_core::query::QueryBuilder::output_name;
    let columns = select
        .iter()
        .filter(|field| !is_for_embeds(field) || (with_row && name(field) == PARENT_ROW_COLUMN))
        .map(|field| format!("src.{}", postrust_sql::escape_ident(&name(field))));
    columns.collect::<Vec<_>>().join(", ")
}

/// Leave one column of each name, in the place of the first and with the value
/// of the last, which is what a JSON object keeps of them. Around an embed they
/// are told apart by name, of which PostgreSQL reads 63 bytes.
fn one_of_each_name(select: &mut Vec<postrust_core::plan::CoercibleSelectField>) {
    let mut kept: Vec<(String, postrust_core::plan::CoercibleSelectField)> = Vec::new();
    for field in std::mem::take(select) {
        let name = postrust_core::query::QueryBuilder::output_name(&field);
        let same = |other: &str| other.bytes().take(63).eq(name.bytes().take(63));
        match kept.iter_mut().find(|(other, _)| same(other)) {
            Some(first) => first.1 = field,
            None => kept.push((name, field)),
        }
    }
    select.extend(kept.into_iter().map(|(_, field)| field));
}

/// Whether the request embeds anything into its rows.
fn selects_embeds(api_request: &ApiRequest) -> bool {
    use postrust_core::api_request::SelectItem;
    let select = &api_request.query_params.select;
    select
        .iter()
        .any(|item| !matches!(item, SelectItem::Field { .. }))
}

/// The part of a plan that says which rows come back, and how.
fn read_tree(plan: &DbActionPlan) -> Option<&postrust_core::plan::ReadPlanTree> {
    match plan {
        DbActionPlan::Read(tree) => Some(tree),
        DbActionPlan::Call { read, .. } | DbActionPlan::MutateRead { read, .. } => read.as_ref(),
    }
}

/// The same, to change it.
fn read_tree_mut(plan: &mut DbActionPlan) -> Option<&mut postrust_core::plan::ReadPlanTree> {
    match plan {
        DbActionPlan::Read(tree) => Some(tree),
        DbActionPlan::Call { read, .. } | DbActionPlan::MutateRead { read, .. } => read.as_mut(),
    }
}

/// How PostgreSQL writes the rows of a read.
enum Written {
    Array,
    /// The one row there has to be, or `null` for none where that is allowed.
    Object {
        nullable: bool,
    },
}

impl Written {
    /// The response's type and body, of the array PostgreSQL wrote.
    fn body(&self, array: Vec<u8>, rows: i64) -> Result<(String, Vec<u8>), postrust_core::Error> {
        let nullable = match self {
            Written::Array => return Ok(("application/json".to_string(), array)),
            Written::Object { nullable } => *nullable,
        };
        let object = match rows {
            1 => array[1..array.len() - 1].to_vec(),
            0 if nullable => b"null".to_vec(),
            _ => {
                return Err(postrust_core::Error::NotSingular {
                    rows: rows as usize,
                })
            }
        };
        Ok(("application/vnd.pgrst.object+json".to_string(), object))
    }
}

/// What a read past the last row is answered with. The caller adds the body of
/// the error.
fn past_the_end(
    content_range: Option<postrust_response::ContentRange>,
    offset: i64,
    total: Option<i64>,
) -> QueryResult {
    QueryResult {
        status: StatusCode::RANGE_NOT_SATISFIABLE,
        omit_body: true,
        content_range,
        unsatisfiable: Some(format!(
            "An offset of {} was requested, but there are only {} rows.",
            offset,
            total.unwrap_or(0)
        )),
        ..Default::default()
    }
}

/// How PostgreSQL can write the rows of a read, if they are to be sent as they
/// come. The columns of a spread are put in place here, and nulls are
/// left out here, so neither can be.
fn written_by_database(
    api_request: &ApiRequest,
    media: Option<&postrust_core::api_request::MediaType>,
) -> Option<Written> {
    use postrust_core::api_request::{MediaType, SelectItem};

    fn spreads(select: &[SelectItem]) -> bool {
        select.iter().any(|item| match item {
            SelectItem::Field { .. } => false,
            SelectItem::Relation { select, .. } => spreads(select),
            SelectItem::SpreadRelation { .. } => true,
        })
    }
    if spreads(&api_request.query_params.select) {
        return None;
    }
    match media? {
        MediaType::ApplicationJson
        | MediaType::Any
        | MediaType::ArrayJson { strip_nulls: false } => Some(Written::Array),
        MediaType::SingularJson {
            nullable,
            strip_nulls: false,
        } => Some(Written::Object {
            nullable: *nullable,
        }),
        _ => None,
    }
}

/// The table a read targets, if the request is a read.
fn read_target(
    api_request: &postrust_core::api_request::ApiRequest,
    db_plan: Option<&DbActionPlan>,
    schema_cache: &postrust_core::SchemaCache,
) -> Option<postrust_core::api_request::QualifiedIdentifier> {
    use postrust_core::api_request::{Action, DbAction};

    match &api_request.action {
        Action::Db(DbAction::RelationRead { qi, .. }) => Some(qi.clone()),
        // The rows a mutation affected are rows of that table, so `?select=`
        // reaches through them to related resources exactly as it does on a
        // read -- `DELETE /tasks?select=name,project:projects(id)` says what
        // was deleted and what it belonged to.
        Action::Db(DbAction::RelationMut { qi, .. }) => Some(qi.clone()),
        // A function returning a table's rows embeds, and renders, exactly as
        // that table does.
        //
        // Which table that is was settled when the overload was chosen: a
        // name may carry several signatures returning different things. It
        // also knows the answer for a return type this side cannot read
        // off the name at all, such as a domain over a table.
        Action::Db(DbAction::Routine { qi, .. }) => match db_plan {
            Some(DbActionPlan::Call { read, .. }) => {
                read.as_ref().map(|tree| tree.root.from.clone())
            }
            _ => postrust_core::plan::called_table(api_request, qi, schema_cache)
                .map(|table| table.qualified_identifier()),
        },
        _ => None,
    }
}

/// The conditions that embeds put on the parent's rows, for the wrapper around
/// the parent's query, where they are in scope.
///
/// A write has found its rows by its filters, all of which are about columns,
/// so of one only `!inner` is left to apply to the answer.
fn embed_predicates(
    level: &EmbedLevel,
    query: &postrust_core::api_request::QueryParams,
    writes: bool,
) -> Result<Vec<String>, postrust_core::Error> {
    let mut predicates = level.inner_joins.clone();
    if writes {
        return Ok(predicates);
    }
    let embeds = postrust_core::api_request::embedded_names(&query.select);
    for filter in &query.filters_root {
        if filter.tests_embed(&embeds) {
            predicates.extend(embed_test(filter, &level.filterable));
        }
    }

    // What a tree asks of columns the query within has answered, each in a
    // column of its own; see `ReadPlan::conditions`.
    let mut answered = 0;
    for (path, tree) in &query.logic {
        if !path.is_empty() || !tree.tests_embed(&embeds) {
            continue;
        }
        predicates.push(embed_logic_predicate(
            tree,
            &embeds,
            &level.filterable,
            &mut |_| {
                let name = format!("{}{answered}", postrust_core::query::CONDITION_PREFIX);
                answered += 1;
                Ok(format!("src.{}", postrust_sql::escape_ident(&name)))
            },
        )?);
    }

    Ok(predicates)
}

/// A filter on whether an embed matched, `?clients=is.null`, as a predicate.
///
/// Not about the embed's expression: a to-many one is `[]` and never null. Of
/// `filterable` it takes the existence test, whose negation `is.null` asks for.
fn embed_test(
    filter: &postrust_core::api_request::Filter,
    filterable: &[(String, String)],
) -> Option<String> {
    let (_, exists) = filterable
        .iter()
        .find(|(name, _)| name == &filter.field.name)?;
    Some(match filter.op_expr.negated {
        true => exists.clone(),
        false => format!("NOT {exists}"),
    })
}

/// An `?or=` or `?and=` that asks after embedded resources, as a predicate.
///
/// Its other leaves are about columns, which `column` renders in the order they
/// are written.
fn embed_logic_predicate(
    tree: &postrust_core::api_request::LogicTree,
    embeds: &[String],
    filterable: &[(String, String)],
    column: &mut dyn FnMut(
        &postrust_core::api_request::Filter,
    ) -> Result<String, postrust_core::Error>,
) -> Result<String, postrust_core::Error> {
    use postrust_core::api_request::{LogicOperator, LogicTree};

    match tree {
        LogicTree::Expr {
            negated,
            op,
            children,
        } => {
            let rendered = children
                .iter()
                .map(|child| embed_logic_predicate(child, embeds, filterable, column))
                .collect::<Result<Vec<String>, _>>()?;
            let joined = rendered.join(match op {
                LogicOperator::And => " AND ",
                LogicOperator::Or => " OR ",
            });
            Ok(match negated {
                true => format!("NOT ({joined})"),
                false => format!("({joined})"),
            })
        }
        LogicTree::Stmt(filter) if filter.tests_embed(embeds) => embed_test(filter, filterable)
            .ok_or_else(|| postrust_core::Error::NotAnEmbeddedResource(filter.field.name.clone())),
        LogicTree::Stmt(filter) => column(filter),
    }
}

/// Round a geometry's numbers to nine decimal places.
///
/// Not cosmetic: nine is what `ST_AsGeoJSON` emits by default, and a geometry
/// read through the type's own rendering carries every digit the double has.
/// Nine decimal places of latitude is under a tenth of a millimetre, so the
/// digits past it describe floating-point representation rather than any
/// place on the earth.
fn round_coordinates(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Array(items) => items.iter_mut().for_each(round_coordinates),
        serde_json::Value::Object(fields) => fields.values_mut().for_each(round_coordinates),
        serde_json::Value::Number(number) => {
            let Some(float) = number.as_f64() else { return };
            if float.fract() == 0.0 {
                return;
            }
            // Through the decimal text rather than by arithmetic: scaling by a
            // power of ten and rounding back reintroduces exactly the digits
            // this is meant to drop.
            if let Ok(rounded) = format!("{float:.9}").parse::<f64>() {
                if let Some(rounded) = serde_json::Number::from_f64(rounded) {
                    *number = rounded;
                }
            }
        }
        _ => {}
    }
}

/// Where the response's window starts.
///
/// The same resolution the plan itself used, asked again rather than restated:
/// the JSON path and the rendered-media path both report a `Content-Range`,
/// and a `Content-Range` that disagrees with the rows underneath it is worse
/// than none at all.
fn top_level_offset(api_request: &ApiRequest) -> i64 {
    postrust_core::plan::resolve_top_level_range(api_request).offset
}

/// The first column of a row, as the bytes the client should receive.
///
/// A media type the schema declared is carried by a domain, and a domain is a
/// type this side has no decoder for -- so the value arrives as PostgreSQL's
/// own text rendering. For text, xml or json that rendering is the value. For
/// `bytea` it is `\x` followed by hex, which is a description of the bytes
/// and not the bytes, so it is decoded back.
fn raw_column(bytes: Vec<u8>, base_type: &str) -> Vec<u8> {
    if base_type != "bytea" {
        return bytes;
    }
    // Text or binary, depending on whether this connection asked for a format
    // it could name -- so the `\x` rendering is decoded where it appears and
    // the bytes are passed through where they do not.
    let Some(hex) = bytes.strip_prefix(b"\\x") else {
        return bytes;
    };
    hex.chunks(2)
        .map(|pair| {
            let digits = std::str::from_utf8(pair).ok()?;
            u8::from_str_radix(digits, 16).ok()
        })
        .collect::<Option<Vec<u8>>>()
        .unwrap_or(bytes)
}

/// Whether the selection is the one a table has when none was asked for.
///
/// A handler declared for a table renders the table's own rows, so it applies
/// only where the request did not reshape them. `?select=*` is that shape
/// written out; `?select=id` and any embed are not.
fn has_default_select(select: &[postrust_core::api_request::SelectItem]) -> bool {
    use postrust_core::api_request::SelectItem;

    match select {
        [] => true,
        [SelectItem::Field { field, alias, .. }] => field.name == "*" && alias.is_none(),
        _ => false,
    }
}

/// Whether this server renders the type itself, with nothing declared for it.
// `application/openapi+json` is deliberately absent: only the root produces it
// (PostgREST's `inspectPlan`), so on a table or a function it is a type nothing
// can render, and is refused like any other.
fn renders_without_a_handler(media: &postrust_core::api_request::MediaType) -> bool {
    use postrust_core::api_request::MediaType;

    matches!(
        media,
        MediaType::ApplicationJson
            | MediaType::Any
            | MediaType::TextCsv
            | MediaType::GeoJson
            | MediaType::SingularJson { .. }
            | MediaType::ArrayJson { .. }
    )
}

/// Render rows as a GeoJSON `FeatureCollection`.
///
/// The geometry arrives already rendered: a user-defined type is rendered by
/// the database, and what PostGIS renders a geometry as is GeoJSON -- with a
/// `crs` key, which a feature's geometry does not carry. Everything else on
/// the row is the feature's properties, the geometry excepted, since a
/// feature's geometry is not also one of its properties.
fn feature_collection(rows: &[serde_json::Value], column: &str) -> Vec<u8> {
    let features: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| {
            let mut properties = row.clone();
            let geometry = properties
                .as_object_mut()
                .and_then(|fields| fields.remove(column))
                .map(|mut geometry| {
                    if let Some(fields) = geometry.as_object_mut() {
                        fields.remove("crs");
                    }
                    round_coordinates(&mut geometry);
                    geometry
                })
                .unwrap_or(serde_json::Value::Null);
            serde_json::json!({
                "type": "Feature",
                "geometry": geometry,
                "properties": properties,
            })
        })
        .collect();
    serde_json::to_vec(&serde_json::json!({
        "type": "FeatureCollection",
        "features": features,
    }))
    .unwrap_or_default()
}

/// The key under which a GeoJSON feature's geometry is read.
///
/// A table may carry more than one geometry column, and `?select=` is what
/// says which of them the request is about: `select=id,name,range_area` asks
/// for a collection of areas, not for whichever geometry the catalogue
/// happens to list first. The name wanted is the one the response uses, so an
/// aliased column is found under its alias -- which is also the key that has
/// to come back out of `properties`, since a feature's geometry is not also
/// one of its properties.
///
/// `None` means the rows carry no geometry at all, which is not a GeoJSON
/// response with something missing from it but a request that cannot be
/// answered.
fn geometry_key(
    table: &postrust_core::schema_cache::Table,
    select: &[postrust_core::api_request::SelectItem],
) -> Option<String> {
    use postrust_core::api_request::SelectItem;

    let is_geometry = |name: &str| {
        table
            .get_column(name)
            .is_some_and(|c| matches!(c.nominal_type.as_str(), "geometry" | "geography"))
    };

    // `*` and a named column can both appear in one selection, and a column
    // named outright is the one meant even so: `select=*,range_area` is a
    // request about areas.
    let mut selects_every_column = select.is_empty();
    for item in select {
        if let SelectItem::Field { field, alias, .. } = item {
            if field.name == "*" {
                selects_every_column = true;
            } else if is_geometry(&field.name) {
                return Some(alias.clone().unwrap_or_else(|| field.name.clone()));
            }
        }
    }

    if !selects_every_column {
        return None;
    }
    table
        .columns
        .values()
        .find(|c| matches!(c.nominal_type.as_str(), "geometry" | "geography"))
        .map(|c| c.name.clone())
}

/// Whether any part of the selection, at any depth, asks for an aggregate.
fn selects_an_aggregate(api_request: &ApiRequest) -> bool {
    use postrust_core::api_request::SelectItem;

    fn walk(items: &[SelectItem]) -> bool {
        items.iter().any(|item| match item {
            SelectItem::Field { aggregate, .. } => aggregate.is_some(),
            SelectItem::Relation { select, .. } => walk(select),
            SelectItem::SpreadRelation { select, .. } => walk(select),
        })
    }

    walk(&api_request.query_params.select)
}

/// Whether this request is a read, and so may run read-only.
///
/// It is the method that decides, not the plan: calling a function is a read
/// over GET and a write over POST, and the same function may be either. Asking
/// the plan instead would class every call as a read and refuse the writes a
/// POST is entitled to make.
fn is_read_only(api_request: &ApiRequest) -> bool {
    use postrust_core::api_request::{Action, DbAction, InvokeMethod};

    match &api_request.action {
        Action::Db(DbAction::RelationRead { .. }) | Action::Db(DbAction::SchemaRead { .. }) => true,
        Action::Db(DbAction::Routine { invoke_method, .. }) => {
            matches!(invoke_method, InvokeMethod::InvRead { .. })
        }
        Action::Db(DbAction::RelationMut { .. }) => false,
        // Metadata only; nothing is executed against the database.
        Action::RelationInfo(_) | Action::RoutineInfo { .. } | Action::SchemaInfo => true,
    }
}

/// The plan's SQL without its page and its order, for counting what the filters
/// match. The order may be one of an embed's columns, which it does not have.
///
/// Only reads and calls are counted. A mutation's `Content-Range` reports the
/// rows it affected, which is the result set itself.
fn unpaged_sql(
    db_plan: &postrust_core::plan::DbActionPlan,
) -> Result<Option<String>, postrust_core::Error> {
    use postrust_core::plan::{ActionPlan, DbActionPlan};

    let unpaged = match db_plan {
        DbActionPlan::Read(tree) => {
            let mut tree = tree.clone();
            tree.root.range = Default::default();
            tree.root.order.clear();
            DbActionPlan::Read(tree)
        }
        DbActionPlan::Call { call, read } => {
            let read = read.as_ref().map(|tree| {
                let mut tree = tree.clone();
                tree.root.range = Default::default();
                tree.root.order.clear();
                tree
            });
            DbActionPlan::Call {
                call: call.clone(),
                read,
            }
        }
        DbActionPlan::MutateRead { .. } => return Ok(None),
    };

    let query = postrust_core::query::build_query(&ActionPlan::Db(unpaged))?;
    Ok(query.has_main().then(|| query.build_main().0))
}

/// The total the `Prefer: count` asked for, or `None` when it asked for none.
///
/// `exact` counts the rows the filters match. `planned` asks the query planner
/// what it expects without running anything, which is cheap on a large table
/// and correspondingly rough. `estimated` is the planner's guess only where it
/// matters: below the server's row ceiling the exact count is already paid for,
/// so it is used, and above it the larger of the two is reported -- an estimate
/// that came in under a count we have actually taken would be plainly wrong.
async fn resolve_count<T: Tx>(
    tx: &mut T,
    preference: &postrust_core::api_request::PreferCount,
    count_sql: &str,
    params: &[postrust_sql::SqlParam],
    max_rows: Option<i64>,
    record_statement: bool,
) -> Result<Option<i64>, postrust_core::Error> {
    use postrust_core::api_request::PreferCount;

    let text = record_statement;
    match preference {
        PreferCount::Exact => exact_count(tx, count_sql, params, text).await,
        PreferCount::Planned => planned_count(tx, count_sql, params, text).await,
        PreferCount::Estimated => match (exact_count(tx, count_sql, params, text).await?, max_rows)
        {
            (Some(exact), Some(ceiling)) if exact <= ceiling => Ok(Some(exact)),
            (Some(exact), _) => {
                let planned = planned_count(tx, count_sql, params, text).await?;
                Ok(Some(exact.max(planned.unwrap_or(exact))))
            }
            (None, _) => planned_count(tx, count_sql, params, text).await,
        },
    }
}

/// The number of rows the filters match.
///
/// `record_statement` is `otel_db_statement`: whether the statement goes on
/// its span as `db.query.text`, as the main one does on `db.query`.
async fn exact_count<T: Tx>(
    tx: &mut T,
    count_sql: &str,
    params: &[postrust_sql::SqlParam],
    record_statement: bool,
) -> Result<Option<i64>, postrust_core::Error> {
    let sql = format!("SELECT count(*) FROM ({}) AS pgrst_count", count_sql);
    let span = count_span("count");
    if record_statement {
        span.record("db.query.text", sql.as_str());
    }
    let row = first_row(tx.fetch_values(&sql, params).instrument(span).await?)?;
    Ok(row.first().and_then(serde_json::Value::as_i64))
}

/// The number of rows the query planner expects, without running the query.
async fn planned_count<T: Tx>(
    tx: &mut T,
    count_sql: &str,
    params: &[postrust_sql::SqlParam],
    record_statement: bool,
) -> Result<Option<i64>, postrust_core::Error> {
    let sql = format!("EXPLAIN (FORMAT JSON) {}", count_sql);
    let span = count_span("explain");
    if record_statement {
        span.record("db.query.text", sql.as_str());
    }
    let plan = first_row(tx.fetch_values(&sql, params).instrument(span).await?)?
        .into_iter()
        .next()
        .unwrap_or(serde_json::Value::Null);
    Ok(plan
        .get(0)
        .and_then(|node| node.get("Plan"))
        .and_then(|node| node.get("Plan Rows"))
        .and_then(serde_json::Value::as_i64))
}

/// Whether this plan changes data.
fn is_mutation(db_plan: &postrust_core::plan::DbActionPlan) -> bool {
    matches!(
        db_plan,
        postrust_core::plan::DbActionPlan::MutateRead { .. }
    )
}

/// Whether the caller asked for the affected rows back.
fn wants_representation(api_request: &ApiRequest) -> bool {
    matches!(
        api_request.preferences.representation,
        postrust_core::api_request::PreferRepresentation::Full
    )
}

/// Whether a created row's address is worth reporting.
///
/// `Prefer: return=headers-only` asks for exactly that and nothing else, and
/// is the only request PostgREST answers with a `Location`. A caller taking
/// the row back reads the key out of the body; a caller wanting neither asked
/// for a minimal response and gets one.
fn wants_location(api_request: &ApiRequest) -> bool {
    matches!(
        api_request.preferences.representation,
        postrust_core::api_request::PreferRepresentation::HeadersOnly
    )
}

/// The status PostgREST gives a successful mutation, or `None` for anything
/// that isn't one.
///
/// An insert reports 201 Created. An update or delete reports 204 No Content
/// unless the caller asked for the rows back, in which case there is content
/// to report and it is a plain 200.
fn mutation_status(
    db_plan: &postrust_core::plan::DbActionPlan,
    api_request: &ApiRequest,
    created_a_row: bool,
    // Whether the statement was in a position to say. A write with no conflict
    // clause could only have created rows, and one on a relation that will not
    // give up `xmax` cannot tell either way -- in both cases there is nothing
    // to report but the creation.
    could_have_merged: bool,
    // The statement wrote no row at all. A merge that wrote nothing created
    // nothing, however little the relation can say about its keys: a view
    // with no key of its own gets no conflict clause, and `[]` is the whole
    // of what PostgREST's counter (unset, so 200) reports for it.
    wrote_nothing: bool,
) -> Option<StatusCode> {
    use postrust_core::api_request::PreferResolution;
    use postrust_core::plan::{DbActionPlan, MutatePlan};

    let DbActionPlan::MutateRead { mutate, .. } = db_plan else {
        return None;
    };

    let merging = matches!(
        api_request.preferences.resolution,
        Some(PreferResolution::MergeDuplicates)
    );

    Some(match mutate {
        // A `PUT` names the row it is writing, so from the client's side
        // nothing was discovered by the response -- it reports the outcome
        // only where it asked to see the row.
        MutatePlan::Insert { .. } if is_upsert(api_request) => {
            match (
                wants_representation(api_request),
                created_a_row || !could_have_merged,
            ) {
                (false, _) => StatusCode::NO_CONTENT,
                (true, true) => StatusCode::CREATED,
                (true, false) => StatusCode::OK,
            }
        }
        // A `POST` that merged into every row it touched created nothing, and
        // 201 would be a promise that something new is at the `Location`.
        MutatePlan::Insert { .. }
            if merging && ((could_have_merged && !created_a_row) || wrote_nothing) =>
        {
            StatusCode::OK
        }
        MutatePlan::Insert { .. } => StatusCode::CREATED,
        _ => match wants_representation(api_request) {
            true => StatusCode::OK,
            false => StatusCode::NO_CONTENT,
        },
    })
}

/// Ensure every embedded relation's join column is selected on the parent.
///
/// Returns the columns that were added purely to make the join possible, so
/// they can be removed from the response afterwards. An empty select list means
/// "all columns", in which case nothing needs adding.
fn add_embed_join_columns(
    api_request: &mut postrust_core::api_request::ApiRequest,
    schema_cache: &postrust_core::SchemaCache,
) -> Result<Vec<String>, postrust_core::Error> {
    use postrust_core::api_request::{Field, SelectItem};

    let Some(parent_qi) = read_target(api_request, None, schema_cache) else {
        return Ok(Vec::new());
    };

    // The relation itself is looked up first, as PostgREST does: a table the
    // schema cache does not hold is "not found" (PGRST205) whatever the
    // select embeds, and the planner says so. Resolving the embeds here would
    // report a missing relationship (PGRST200) of a table that is not there --
    // a partition, say, which is not in the cache though its parent is.
    if matches!(
        api_request.action,
        postrust_core::api_request::Action::Db(
            postrust_core::api_request::DbAction::RelationRead { .. }
                | postrust_core::api_request::DbAction::RelationMut { .. }
        )
    ) && schema_cache.get_table(&parent_qi).is_none()
    {
        return Ok(Vec::new());
    }

    let select = &api_request.query_params.select;
    if select.is_empty() {
        return Ok(Vec::new());
    }

    // One is added whatever else is selected, under a name of its own. The
    // client's column of that name may be another one renamed, or the same one
    // cast or rendered as JSON; see `EmbedPlan::carried`.
    let mut added = Vec::new();

    for item in select.clone() {
        // A spread joins on a parent column exactly as a plain embed does, so
        // it needs that column selected just the same. Without it the parent
        // row has no key to match children against and every spread column
        // comes back null.
        let (relation, hint) = match &item {
            SelectItem::Relation { relation, hint, .. } => (relation, hint),
            SelectItem::SpreadRelation { relation, hint, .. } => (relation, hint),
            SelectItem::Field { .. } => continue,
        };

        let rel = schema_cache
            .find_relationship(&parent_qi, relation, hint.as_deref(), &parent_qi.schema)?
            .ok_or_else(|| {
                schema_cache.relationship_not_found(
                    &parent_qi,
                    relation,
                    hint.as_deref(),
                    &parent_qi.schema,
                )
            })?;

        let plan = postrust_core::embed::EmbedPlan::resolve(rel, schema_cache)?;

        // A computed relationship joins on nothing -- the parent row is the
        // function's argument. That row has to be carried out of the inner
        // query, which is a column of its own rather than a join key. After a
        // mutation it is carried out of the statement itself, by `RETURNING`,
        // because that is the last place the row still has the table's type.
        if plan.function.is_some() {
            if !added.iter().any(|c| c == PARENT_ROW_COLUMN) {
                added.push(PARENT_ROW_COLUMN.to_string());
            }
            continue;
        }

        // Every column the join is on, not just the first: a foreign key over
        // several columns correlates on all of them, and one left unselected
        // is a column the correlation cannot see.
        // A many-to-many hop correlates the junction on the parent's side of
        // every junction key column -- `users_tasks(user_id, task_id)` needs
        // both, not just the first.
        let join_columns: Vec<String> = match (&plan.junction, plan.columns.is_empty()) {
            (Some(junction), _) => junction
                .parent_columns
                .iter()
                .map(|(local, _)| local.clone())
                .collect(),
            (None, true) => vec![plan.local_column.clone()],
            (None, false) => plan
                .columns
                .iter()
                .map(|(local, _)| local.clone())
                .collect(),
        };

        for column in join_columns {
            let name = postrust_core::embed::join_name(&column);
            if !added.contains(&name) {
                api_request.query_params.select.push(SelectItem::Field {
                    field: Field::simple(&column),
                    aggregate: None,
                    aggregate_cast: None,
                    cast: None,
                    alias: Some(name.clone()),
                });
                added.push(name);
            }
        }
    }

    Ok(added)
}

/// Build the SELECT-list expressions that embed relations in one query.
///
/// Returns one `(field_name, expression)` per requested relation. Each
/// expression is a correlated subselect yielding JSON, so the whole tree comes
/// back from the parent query rather than from a query per relation per level.
///
/// `alias_counter` hands out a distinct alias per level, so a self-referential
/// relationship stays unambiguous.
/// Filters addressed at embedded resources, and the parameters they bind.
///
/// The embed expressions are assembled as SQL text and wrapped around a main
/// query that already owns `$1..$n`, so any placeholder introduced here has to
/// be renumbered past that point and its value appended in the same order.
struct EmbedFilters<'a> {
    /// Every path-scoped filter on the request, e.g. `(["clients"], id=eq.1)`.
    filters: &'a [(
        postrust_core::api_request::EmbedPath,
        postrust_core::api_request::Filter,
    )],
    /// Values bound by the predicates built so far, in placeholder order.
    params: Vec<postrust_sql::SqlParam>,
    /// How many parameters the main query already uses.
    base: usize,
    /// Ordering asked of each embedded resource, by path.
    orders: &'a [(
        postrust_core::api_request::EmbedPath,
        Vec<postrust_core::api_request::OrderTerm>,
    )],
    /// Ranges asked of each embedded resource, by dotted path.
    ranges: &'a std::collections::HashMap<String, postrust_core::api_request::Range>,
    /// `and=`/`or=` groups asked of each embedded resource, by path.
    logic: &'a [(
        postrust_core::api_request::EmbedPath,
        postrust_core::api_request::LogicTree,
    )],
    /// Row cap applied to each embedded resource.
    max_rows: Option<i64>,
    /// Source of unique subquery aliases across the whole embed tree.
    alias_counter: usize,
    /// How an embedded resource is rendered.
    ///
    /// `Verbatim` everywhere except under a media handler that stringifies the
    /// whole row: there each column is rendered as *text*, and a `json` column
    /// renders exactly as written where PostgREST's `jsonb` one renders
    /// normalised. See [`postrust_core::EmbedRendering`].
    rendering: postrust_core::EmbedRendering,
    /// Whether the columns of a spread are written as text, for CSV, where
    /// they become columns of the parent's row. Off inside anything that stays
    /// JSON: a plain embed, or a to-many spread, which gives arrays.
    spread_as_text: bool,
}

/// Renumber the placeholders in `sql` so they start after `offset`.
///
/// Scans rather than string-replaces: a naive replacement of `$1` would also
/// corrupt the `$1` inside `$10`.
fn shift_placeholders(sql: &str, offset: usize) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.char_indices().peekable();

    // Inside a quoted literal or identifier a `$` is text: a `like` operand
    // is written into the statement rather than bound, and `'%$1'` is a
    // pattern, not a placeholder. A doubled quote closes and reopens, so the
    // toggle needs no special case for it.
    let mut quote: Option<char> = None;

    while let Some((i, ch)) = chars.next() {
        if let Some(open) = quote {
            out.push(ch);
            if ch == open {
                quote = None;
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            out.push(ch);
            continue;
        }
        if ch != '$' {
            out.push(ch);
            continue;
        }
        let start = i + 1;
        let mut end = start;
        while let Some((j, d)) = chars.peek() {
            if d.is_ascii_digit() {
                end = j + d.len_utf8();
                chars.next();
            } else {
                break;
            }
        }
        match sql[start..end].parse::<usize>() {
            Ok(n) => out.push_str(&format!("${}", n + offset)),
            Err(_) => out.push('$'),
        }
    }

    out
}

impl EmbedFilters<'_> {
    /// A fresh alias, unique across the embed tree.
    fn next_alias(&mut self) -> String {
        self.alias_counter += 1;
        format!("e{}", self.alias_counter)
    }

    /// The `WHERE` fragment for one embedded resource, or `None` if unfiltered.
    /// The row window an embedded resource was asked for.
    ///
    /// The server's own cap still applies, so an embed cannot be asked for
    /// more rows than the server is willing to return.
    fn range_for(&self, path: &[String], names: &[String]) -> (Option<i64>, i64) {
        let range = self
            .ranges
            .get(&path.join("."))
            .or_else(|| self.ranges.get(&names.join(".")));
        let requested = range.and_then(|r| r.limit);
        let offset = range.map(|r| r.offset).unwrap_or(0);
        let limit = match (requested, self.max_rows) {
            (Some(limit), Some(cap)) => Some(limit.min(cap)),
            (Some(limit), None) => Some(limit),
            (None, cap) => cap,
        };
        (limit, offset)
    }

    /// The predicates for `?child.grandchild=is.null` and
    /// `?child.or=(a.not.is.null,name.eq.x)`: filters at this embed's path that
    /// ask after embeds of it. `filterable` is what the embed's own level
    /// recorded, so these are built once that level exists.
    fn embed_null_predicates(
        &mut self,
        path: &[String],
        names: &[String],
        embeds: &[String],
        filterable: &[(String, String)],
        child_qi: &postrust_core::api_request::QualifiedIdentifier,
        schema_cache: &postrust_core::SchemaCache,
    ) -> Result<Vec<String>, postrust_core::Error> {
        let addresses = |candidate: &[String]| candidate == path || candidate == names;
        let mut predicates = Vec::new();

        for (_, filter) in self.filters.iter().filter(|(p, _)| addresses(p)) {
            if filter.tests_embed(embeds) {
                predicates.extend(embed_test(filter, filterable));
            }
        }
        let logic = self.logic;
        for (_, tree) in logic.iter().filter(|(p, _)| addresses(p)) {
            if tree.tests_embed(embeds) {
                predicates.push(embed_logic_predicate(
                    tree,
                    embeds,
                    filterable,
                    &mut |filter| self.column_predicate(filter, child_qi, schema_cache),
                )?);
            }
        }
        Ok(predicates)
    }

    /// One filter on a column of an embedded resource, with what it binds.
    fn column_predicate(
        &mut self,
        filter: &postrust_core::api_request::Filter,
        child_qi: &postrust_core::api_request::QualifiedIdentifier,
        schema_cache: &postrust_core::SchemaCache,
    ) -> Result<String, postrust_core::Error> {
        // Inside the child's subselect an unqualified name binds to the
        // child, but only because the child has that column: an unknown
        // name would resolve outward to the correlated parent and filter
        // the wrong table silently. Refuse instead.
        let column = schema_cache
            .get_table(child_qi)
            .and_then(|t| t.columns.get(&filter.field.name))
            .ok_or_else(|| {
                postrust_core::Error::ColumnNotFound(format!(
                    "{}.{}",
                    child_qi.name, filter.field.name
                ))
            })?;

        // The column's own spelling of a value, where its schema declared
        // one: the same parser a filter at the top level reads it with.
        let frag = postrust_core::query::QueryBuilder::filter_sql_with(
            filter,
            column.filter_type(),
            schema_cache.representation("text", column.representation_type()),
        )?;
        let sql = shift_placeholders(frag.sql(), self.base + self.params.len());
        self.params.extend(frag.params().iter().cloned());
        Ok(sql)
    }

    fn predicate_for(
        &mut self,
        path: &[String],
        names: &[String],
        child_qi: &postrust_core::api_request::QualifiedIdentifier,
        embeds: &[String],
        schema_cache: &postrust_core::SchemaCache,
    ) -> Result<Option<String>, postrust_core::Error> {
        let addresses = |candidate: &[String]| candidate == path || candidate == names;

        // What names an embed of this resource, rather than one of its
        // columns, is an existence test that can only be built once the embed
        // is in scope: see `embed_null_predicates`.
        let matching: Vec<_> = self
            .filters
            .iter()
            .filter(|(filter_path, _)| addresses(filter_path))
            .map(|(_, filter)| filter.clone())
            .filter(|filter| !filter.tests_embed(embeds))
            .collect();

        let matching_logic: Vec<_> = self
            .logic
            .iter()
            .filter(|(logic_path, _)| addresses(logic_path))
            .filter(|(_, tree)| !tree.tests_embed(embeds))
            .map(|(_, tree)| tree.clone())
            .collect();

        if matching.is_empty() && matching_logic.is_empty() {
            return Ok(None);
        }

        let table = schema_cache.get_table(child_qi);
        let mut parts = Vec::with_capacity(matching.len());

        for filter in &matching {
            parts.push(self.column_predicate(filter, child_qi, schema_cache)?);
        }

        for tree in matching_logic {
            // A name the child does not have would bind outward to the
            // correlated parent and filter the wrong table, exactly as a plain
            // filter would, so the tree is checked before it is rendered.
            let mut unknown = None;
            check_logic_columns(&tree, table, &mut unknown);
            if let Some(name) = unknown {
                return Err(postrust_core::Error::ColumnNotFound(format!(
                    "{}.{}",
                    child_qi.name, name
                )));
            }

            let resolver = |name: &str| -> String {
                table
                    .and_then(|t| t.get_column(name))
                    .map(|c| c.filter_type().to_string())
                    .unwrap_or_else(|| "text".to_string())
            };
            let parser = |name: &str| -> Option<String> {
                table
                    .and_then(|t| t.get_column(name))
                    .and_then(|c| schema_cache.representation("text", c.representation_type()))
                    .map(str::to_string)
            };
            let frag = postrust_core::query::QueryBuilder::logic_sql_with(&tree, resolver, parser)?;
            parts.push(shift_placeholders(
                frag.sql(),
                self.base + self.params.len(),
            ));
            self.params.extend(frag.params().iter().cloned());
        }

        Ok(Some(format!("({})", parts.join(" AND "))))
    }
}

/// Record the first column a logic tree names that the table does not have.
fn check_logic_columns(
    tree: &postrust_core::api_request::LogicTree,
    table: Option<&postrust_core::schema_cache::Table>,
    unknown: &mut Option<String>,
) {
    use postrust_core::api_request::LogicTree;

    match tree {
        LogicTree::Expr { children, .. } => {
            for child in children {
                check_logic_columns(child, table, unknown);
            }
        }
        LogicTree::Stmt(filter) => {
            if unknown.is_none()
                && table
                    .map(|t| t.get_column(&filter.field.name).is_none())
                    .unwrap_or(true)
            {
                *unknown = Some(filter.field.name.clone());
            }
        }
    }
}

/// One level of the embed tree.
#[derive(Default)]
struct EmbedLevel {
    /// `(response key, SQL expression)` for each relation at this level.
    expressions: Vec<(String, String)>,
    /// `EXISTS` predicates from `!inner` on these relations. They reference
    /// the alias of the level *above*, so the caller applies them.
    inner_joins: Vec<String>,
    /// `ORDER BY` expressions for terms naming an embedded resource.
    orders: Vec<String>,
    /// Each embed under the name the client used for it, with its
    /// expression. A spread's response key is internal, so this is what a
    /// filter naming the embed -- `?clients=is.null` -- is matched against.
    filterable: Vec<(String, String)>,
    /// For each spread, the keys it contributes to its parent.
    ///
    /// Needed because a spread that matched nothing still carries them --
    /// as nulls, or as empty arrays for a to-many -- and by then there is no
    /// row to read the names off.
    spread_columns: Vec<(String, Vec<String>)>,
    /// Whether this level had any relation to embed at all.
    ///
    /// Distinct from having produced an expression: `clients()` is a relation
    /// that deliberately contributes nothing, and the fallback path must not
    /// take an absent expression for a relation the single-query form could
    /// not handle.
    saw_relations: bool,
}

/// A column of an embedded resource, as the request asked for it.
///
/// An aggregate in an embed is not worked out, and what comes with one is left
/// out as well: the column is answered as it is.
fn child_field(
    table: Option<&postrust_core::schema_cache::Table>,
    field: &postrust_core::api_request::Field,
    alias: &Option<String>,
    cast: &Option<String>,
    aggregate: &Option<postrust_core::api_request::AggregateFunction>,
) -> postrust_core::plan::CoercibleSelectField {
    let pg_type = table
        .and_then(|table| table.get_column(&field.name))
        .map_or("", |column| column.data_type.as_str());
    let (field, cast) = match aggregate {
        Some(_) => (
            postrust_core::plan::CoercibleField::simple(&field.name, pg_type),
            None,
        ),
        None => (
            postrust_core::plan::CoercibleField::from_field(field, pg_type),
            cast.clone(),
        ),
    };
    postrust_core::plan::CoercibleSelectField {
        field,
        aggregate: None,
        aggregate_cast: None,
        cast,
        alias: alias.clone(),
        native: false,
        carries_order: false,
    }
}

/// The keys a spread's selection contributes to the object above it.
///
/// `*` names every column of the related table, an alias renames the column it
/// precedes, and a nested spread contributes its own keys, having already been
/// flattened into this one.
fn spread_output_names(
    schema_cache: &postrust_core::SchemaCache,
    child_qi: &postrust_core::api_request::QualifiedIdentifier,
    select: &[postrust_core::api_request::SelectItem],
) -> Vec<String> {
    use postrust_core::api_request::SelectItem;

    let mut names = Vec::new();
    for item in select {
        match item {
            SelectItem::Field { field, .. } if field.name == "*" => {
                if let Some(table) = schema_cache.get_table(child_qi) {
                    names.extend(table.columns.keys().cloned());
                }
            }
            SelectItem::Field {
                field,
                alias,
                aggregate,
                ..
            } => {
                let selected = child_field(None, field, alias, &None, aggregate);
                names.push(postrust_core::query::QueryBuilder::output_name(&selected));
            }
            SelectItem::Relation {
                relation, alias, ..
            } => names.push(alias.clone().unwrap_or_else(|| relation.clone())),
            SelectItem::SpreadRelation {
                relation, select, ..
            } => {
                if let Some(rel) = schema_cache
                    .find_relationship(child_qi, relation, None, &child_qi.schema)
                    .ok()
                    .flatten()
                {
                    let target = rel.foreign_table().clone();
                    names.extend(spread_output_names(schema_cache, &target, select));
                }
            }
        }
    }
    names
}

/// Dissolve spread embeds into the objects that contain them.
///
/// A spread arrives as an ordinary JSON column under a reserved name. This
/// walks the response and, wherever it finds one, moves its columns up into
/// the surrounding object and drops the name.
///
/// Known by the names in `columns`, and not by how they begin: a column of the
/// client's may begin the same.
///
/// It recurses first, so a spread nested inside another is already flattened
/// by the time its parent is -- which is what carries a grandchild's columns
/// all the way up.
///
/// Spreading a to-many gives each column an array of that column's values
/// across the matched rows, rather than an array of objects.
fn flatten_spreads(
    value: &mut serde_json::Value,
    columns: &std::collections::HashMap<String, Vec<String>>,
) {
    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                flatten_spreads(item, columns);
            }
        }
        serde_json::Value::Object(object) => {
            for (_, child) in object.iter_mut() {
                flatten_spreads(child, columns);
            }

            let spread_keys: Vec<String> = object
                .keys()
                .filter(|key| columns.contains_key(*key))
                .cloned()
                .collect();

            for key in spread_keys {
                let Some(spread) = object.remove(&key) else {
                    continue;
                };
                let names = columns.get(&key).cloned().unwrap_or_default();
                match spread {
                    serde_json::Value::Object(columns) => {
                        for (name, column) in columns {
                            object.insert(name, column);
                        }
                    }
                    // A to-many: one array per column rather than an array of
                    // objects, so the rows are transposed. With no rows the
                    // columns are still named, each holding an empty array.
                    serde_json::Value::Array(rows) => {
                        for name in names {
                            let column = rows
                                .iter()
                                .map(|row| {
                                    row.get(&name).cloned().unwrap_or(serde_json::Value::Null)
                                })
                                .collect();
                            object.insert(name, serde_json::Value::Array(column));
                        }
                    }
                    // The relationship matched nothing. The keys are still
                    // the client's to expect, so they are there, holding null.
                    _ => {
                        for name in names {
                            object.insert(name, serde_json::Value::Null);
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

/// The relation an embed names, found by the name the response uses.
fn embedded_by_name<'a>(
    select: &'a [postrust_core::api_request::SelectItem],
    name: &str,
) -> Option<(&'a str, Option<&'a str>)> {
    use postrust_core::api_request::SelectItem;

    select.iter().find_map(|item| match item {
        SelectItem::Relation {
            relation,
            alias,
            hint,
            ..
        } if alias.as_deref().unwrap_or(relation) == name => {
            Some((relation.as_str(), hint.as_deref()))
        }
        // A spread has no alias -- nothing is being named -- so it answers to
        // the relation's own name.
        SelectItem::SpreadRelation { relation, hint, .. } if relation == name => {
            Some((relation.as_str(), hint.as_deref()))
        }
        _ => None,
    })
}

/// Build the `ORDER BY` expressions for terms naming an embedded resource.
///
/// `order=clients(name)` orders by a column the parent does not have, so each
/// term becomes a scalar subselect fetched per parent row -- the same shape as
/// the embed itself, reduced to one column.
fn build_embed_orders(
    schema_cache: &postrust_core::SchemaCache,
    parent_qi: &postrust_core::api_request::QualifiedIdentifier,
    order: &[postrust_core::plan::CoercibleOrderTerm],
    select: &[postrust_core::api_request::SelectItem],
    ctx: &mut EmbedFilters<'_>,
) -> Result<Vec<String>, postrust_core::Error> {
    let mut orders = Vec::new();

    for (position, term) in order.iter().enumerate() {
        let Some(relation) = &term.relation else {
            // The parent's own, which `order_columns` carries out here.
            let column = postrust_sql::escape_ident(&format!(
                "{}{position}",
                postrust_core::query::ORDER_PREFIX
            ));
            orders.push(with_direction(format!("src.{column}"), term));
            continue;
        };

        // `order=` names a resource this request embedded, by the name the
        // response gives it -- so `pros:projects(*)` is ordered on as `pros`,
        // and the table it came from is what the relationship is looked up
        // by. A name the selection does not carry is not an embedded resource
        // here, whether or not the schema has a table by that name.
        let embedded = embedded_by_name(select, relation)
            .ok_or_else(|| postrust_core::Error::NotAnEmbeddedResource(relation.clone()))?;

        let rel = schema_cache
            .find_relationship(parent_qi, embedded.0, embedded.1, &parent_qi.schema)?
            .ok_or_else(|| {
                schema_cache.relationship_not_found(
                    parent_qi,
                    embedded.0,
                    embedded.1,
                    &parent_qi.schema,
                )
            })?;

        // A resource that yields many rows per parent has no single value to
        // order on, so there is nothing the request could mean.
        if !rel.is_to_one() {
            return Err(postrust_core::Error::RelatedOrderNotPossible {
                origin: parent_qi.name.clone(),
                relation: relation.clone(),
            });
        }

        // Always over the query that carries them: a nested embed is ordered by
        // `embed_order_sql`.
        let plan = postrust_core::embed::EmbedPlan::resolve(rel, schema_cache)?.carried();

        let child_alias = ctx.next_alias();

        // The column belongs to the related table, so its type has to be read
        // from there. Resolved against the parent it would be unknown, and an
        // unknown type is one this process asks the database to render -- for
        // a `jsonb` column that would wrap it in `to_jsonb` and then reach
        // into the wrapper.
        let child_qi = postrust_core::api_request::QualifiedIdentifier::new(
            &plan.foreign_schema,
            &plan.foreign_table,
        );
        let mut field = term.field.clone();
        field.to_json = !field.json_path.is_empty()
            && !schema_cache
                .get_table(&child_qi)
                .and_then(|table| table.get_column(&field.name))
                .is_some_and(|column| matches!(column.data_type.as_str(), "json" | "jsonb"));

        let column =
            postrust_core::query::QueryBuilder::qualified_column_sql(Some(&child_alias), &field);
        let expression = plan.order_expression("src", PARENT_ROW_COLUMN_REF, &child_alias, &column);
        orders.push(with_direction(expression, term));
    }

    Ok(orders)
}

/// An `ORDER BY` expression with the direction and the place of nulls that
/// `term` asks for.
fn with_direction(
    mut expression: String,
    term: &postrust_core::plan::CoercibleOrderTerm,
) -> String {
    use postrust_core::api_request::{OrderDirection, OrderNulls};

    match term.direction {
        Some(OrderDirection::Desc) => expression.push_str(" DESC"),
        Some(OrderDirection::Asc) => expression.push_str(" ASC"),
        None => {}
    }
    match term.nulls {
        Some(OrderNulls::First) => expression.push_str(" NULLS FIRST"),
        Some(OrderNulls::Last) => expression.push_str(" NULLS LAST"),
        None => {}
    }
    expression
}

/// The parent's own terms of the order as columns of its query, for the wrapper
/// around it to order by.
fn order_columns(
    order: Vec<postrust_core::plan::CoercibleOrderTerm>,
) -> impl Iterator<Item = postrust_core::plan::CoercibleSelectField> {
    order
        .into_iter()
        .enumerate()
        .filter(|(_, term)| term.relation.is_none())
        .map(
            |(position, term)| postrust_core::plan::CoercibleSelectField {
                field: term.field,
                aggregate: None,
                aggregate_cast: None,
                cast: None,
                alias: Some(format!("{}{position}", postrust_core::query::ORDER_PREFIX)),
                native: false,
                carries_order: true,
            },
        )
}

/// The relationship an `order=relation(column)` term names, ready to order by.
///
/// Resolving it is the same work whether the term sits at the top level or
/// inside an embed, and it is the same mistake to skip: a relation term
/// rendered as a bare column name orders by a column of the wrong table --
/// silently, where the parent happens to have a column of that name, and with
/// `column "cost" does not exist` where it does not.
fn related_order_target(
    schema_cache: &postrust_core::SchemaCache,
    parent_qi: &postrust_core::api_request::QualifiedIdentifier,
    select: &[postrust_core::api_request::SelectItem],
    relation: &str,
    ctx: &mut EmbedFilters<'_>,
) -> Result<
    (
        postrust_core::embed::EmbedPlan,
        String,
        postrust_core::api_request::QualifiedIdentifier,
    ),
    postrust_core::Error,
> {
    // `order=` names a resource this request embedded, by the name the
    // response gives it -- so `pros:projects(*)` is ordered on as `pros`, and
    // the table it came from is what the relationship is looked up by. A name
    // the selection does not carry is not an embedded resource here, whether
    // or not the schema has a table by that name.
    let embedded = embedded_by_name(select, relation)
        .ok_or_else(|| postrust_core::Error::NotAnEmbeddedResource(relation.to_string()))?;

    let rel = schema_cache
        .find_relationship(parent_qi, embedded.0, embedded.1, &parent_qi.schema)?
        .ok_or_else(|| {
            schema_cache.relationship_not_found(
                parent_qi,
                embedded.0,
                embedded.1,
                &parent_qi.schema,
            )
        })?;

    // A resource that yields many rows per parent has no single value to order
    // on, so there is nothing the request could mean.
    if !rel.is_to_one() {
        return Err(postrust_core::Error::RelatedOrderNotPossible {
            origin: parent_qi.name.clone(),
            relation: relation.to_string(),
        });
    }

    let plan = postrust_core::embed::EmbedPlan::resolve(rel, schema_cache)?;
    let child_alias = ctx.next_alias();
    let child_qi = postrust_core::api_request::QualifiedIdentifier::new(
        &plan.foreign_schema,
        &plan.foreign_table,
    );

    Ok((plan, child_alias, child_qi))
}

/// The `ORDER BY` an embedded resource was asked for, if any.
///
/// `clients.order=name.desc` orders the rows inside the embed, which is a
/// property of the child's own subselect rather than of the parent.
/// `tasks.order=projects(id).desc` orders them by a column of a table the
/// child embeds in turn -- so it is resolved against the child, and rendered
/// as the same correlated subselect the top level uses.
#[allow(clippy::too_many_arguments)] // each names one part of where the embed sits
fn embed_order_sql(
    schema_cache: &postrust_core::SchemaCache,
    child_qi: &postrust_core::api_request::QualifiedIdentifier,
    child_select: &[postrust_core::api_request::SelectItem],
    child_alias: &str,
    ctx: &mut EmbedFilters<'_>,
    path: &[String],
    names: &[String],
) -> Result<Option<String>, postrust_core::Error> {
    use postrust_core::api_request::{OrderDirection, OrderNulls, OrderTerm};

    let terms: Vec<OrderTerm> = ctx
        .orders
        .iter()
        .filter(|(p, _)| p.as_slice() == path || p.as_slice() == names)
        .flat_map(|(_, terms)| terms.iter().cloned())
        .collect();

    if terms.is_empty() {
        return Ok(None);
    }

    let mut rendered = Vec::with_capacity(terms.len());
    for term in &terms {
        let (field, direction, nulls) = match term {
            OrderTerm::Field {
                field,
                direction,
                nulls,
            }
            | OrderTerm::Relation {
                field,
                direction,
                nulls,
                ..
            } => (field, direction, nulls),
        };

        let mut sql = match term {
            OrderTerm::Field { .. } => {
                // Qualified with the child's alias and carrying the term's
                // JSON path: `order=data->>x` orders by what the path reaches,
                // not by the column that holds it.
                let pg_type = schema_cache
                    .get_table(child_qi)
                    .and_then(|table| table.get_column(&field.name))
                    .map(|column| column.data_type.clone())
                    .unwrap_or_default();
                let coercible = postrust_core::plan::CoercibleField::from_field(field, &pg_type);
                postrust_core::query::QueryBuilder::qualified_column_sql(
                    Some(child_alias),
                    &coercible,
                )
            }
            OrderTerm::Relation { relation, .. } => {
                let (plan, grandchild_alias, grandchild_qi) =
                    related_order_target(schema_cache, child_qi, child_select, relation, ctx)?;

                // The column belongs to the related table, so its type is read
                // from there rather than from the child.
                let pg_type = schema_cache
                    .get_table(&grandchild_qi)
                    .and_then(|table| table.get_column(&field.name))
                    .map(|column| column.data_type.clone())
                    .unwrap_or_default();
                let coercible = postrust_core::plan::CoercibleField::from_field(field, &pg_type);
                let column = postrust_core::query::QueryBuilder::qualified_column_sql(
                    Some(&grandchild_alias),
                    &coercible,
                );

                // The child is a real table alias at this level, so its alias
                // is also the expression for its whole row.
                plan.order_expression(child_alias, child_alias, &grandchild_alias, &column)
            }
        };

        match direction {
            Some(OrderDirection::Desc) => sql.push_str(" DESC"),
            Some(OrderDirection::Asc) => sql.push_str(" ASC"),
            None => {}
        }
        match nulls {
            Some(OrderNulls::First) => sql.push_str(" NULLS FIRST"),
            Some(OrderNulls::Last) => sql.push_str(" NULLS LAST"),
            None => {}
        }

        rendered.push(sql);
    }

    Ok(Some(rendered.join(", ")))
}

#[allow(clippy::too_many_arguments)] // each names one part of where the embed sits
fn build_embed_expressions(
    schema_cache: &postrust_core::SchemaCache,
    parent_qi: &postrust_core::api_request::QualifiedIdentifier,
    parent_alias: &str,
    // The SQL expression yielding the parent's whole row, which a computed
    // relationship takes as its argument. At a nested level the parent is a
    // real table alias and so is the row; at the top level the parent is a
    // derived table, whose alias is a `record` rather than the table's own
    // composite type, so a column carrying the row is passed instead.
    parent_row: &str,
    select: &[postrust_core::api_request::SelectItem],
    ctx: &mut EmbedFilters<'_>,
    path: &[String],
    // The same path spelled with each relation's own name rather than the
    // alias the request gave it.
    names: &[String],
) -> Result<EmbedLevel, postrust_core::Error> {
    use postrust_core::api_request::SelectItem;

    let mut level = EmbedLevel::default();

    for item in select {
        // A spread is embedded exactly like a plain relation. The two differ
        // only in where the child's columns end up, and that is settled once
        // the rows are JSON -- so here the spread is marked by the name its
        // expression is given, and flattened afterwards.
        let (relation, alias, child_select, join_type, hint, is_spread) = match item {
            SelectItem::Relation {
                relation,
                alias,
                select,
                join_type,
                hint,
            } => (relation, alias.clone(), select, join_type, hint, false),
            SelectItem::SpreadRelation {
                relation,
                select,
                join_type,
                hint,
            } => (relation, None, select, join_type, hint, true),
            SelectItem::Field { .. } => continue,
        };

        level.saw_relations = true;

        let rel = schema_cache
            .find_relationship(parent_qi, relation, hint.as_deref(), &parent_qi.schema)?
            .ok_or_else(|| {
                schema_cache.relationship_not_found(
                    parent_qi,
                    relation,
                    hint.as_deref(),
                    &parent_qi.schema,
                )
            })?;
        let mut plan = postrust_core::embed::EmbedPlan::resolve(rel, schema_cache)?;
        // At the top the parent is a query, and further down a table.
        if path.is_empty() {
            plan = plan.carried();
        }

        // No row to pass: the caller said the parent's is not expressible
        // here, and a computed relationship is a function of it.
        if plan.function.is_some() && parent_row.is_empty() {
            continue;
        }

        let child_alias = ctx.next_alias();
        let child_qi = postrust_core::api_request::QualifiedIdentifier::new(
            &plan.foreign_schema,
            &plan.foreign_table,
        );

        // Filters are addressed by the name the client used, which may be
        // either the alias or the relation itself: `c:clients(*)&c.id=eq.1`
        // and `the_tasks:tasks(*)&tasks.id=eq.1` both name the same embed.
        let mut child_path = path.to_vec();
        child_path.push(alias.clone().unwrap_or_else(|| relation.clone()));
        let mut child_names = names.to_vec();
        child_names.push(relation.clone());
        let child_embeds = postrust_core::api_request::embedded_names(child_select);
        let child_where = ctx.predicate_for(
            &child_path,
            &child_names,
            &child_qi,
            &child_embeds,
            schema_cache,
        )?;

        // Deeper relations first: they become part of this level's SELECT list.
        let child_row = postrust_sql::escape_ident(&child_alias);
        let parent_as_text = ctx.spread_as_text;
        ctx.spread_as_text = parent_as_text && is_spread && !plan.is_list;
        let nested = build_embed_expressions(
            schema_cache,
            &child_qi,
            &child_alias,
            &child_row,
            child_select,
            ctx,
            &child_path,
            &child_names,
        )?;
        let is_text = std::mem::replace(&mut ctx.spread_as_text, parent_as_text);
        let written = |value: String| match is_text {
            true => as_text(&value),
            false => value,
        };

        // A nested `!inner` is written against this child's alias, which is
        // only in scope inside this child's own subselect -- so it narrows the
        // child here rather than travelling up to the top-level wrapper. So
        // does a filter on whether a nested embed matched, which needs that
        // embed in scope too.
        let mut narrowing = nested.inner_joins.clone();
        narrowing.extend(ctx.embed_null_predicates(
            &child_path,
            &child_names,
            &child_embeds,
            &nested.filterable,
            &child_qi,
            schema_cache,
        )?);
        let child_where = match (child_where, narrowing.is_empty()) {
            (existing, true) => existing,
            (Some(existing), false) => {
                Some(format!("{} AND {}", existing, narrowing.join(" AND ")))
            }
            (None, false) => Some(narrowing.join(" AND ")),
        };

        // `!inner` on this relation restricts the parent rows. It is emitted
        // against `parent_alias`, so it belongs to the caller's level; reusing
        // the same predicate string lets both places share placeholders.
        // The child keeps the same alias it has in the embed subselect. The
        // two are sibling scopes, never nested, so there is no collision --
        // and any nested predicate folded into `child_where` already names
        // that alias, so it has to be the one in scope here too.
        if matches!(join_type, Some(postrust_core::api_request::JoinType::Inner)) {
            level.inner_joins.push(plan.inner_join_predicate(
                parent_alias,
                parent_row,
                &child_alias,
                child_where.as_deref(),
            ));
        }

        level.spread_columns.extend(nested.spread_columns);
        let nested_expressions = nested.expressions;

        let child_table =
            schema_cache.get_table(&postrust_core::api_request::QualifiedIdentifier::new(
                &plan.foreign_schema,
                &plan.foreign_table,
            ));

        // The child's own columns. Empty means every column, which is what a
        // relation with no explicit selection asks for.
        let mut parts: Vec<String> = Vec::new();
        let mut project_everything = child_select.is_empty();
        for nested_item in child_select {
            match nested_item {
                SelectItem::Field { field, .. } if field.name == "*" => {
                    project_everything = true;
                }
                // A bare `count` that is no column of the child is written
                // against the child's alias, as PostgREST writes every column
                // (`"projects"."count"`). PostgreSQL reads `relation.name` as
                // `name(relation)` when there is no such column, so this is
                // `count(<row>)`: the embed's rows counted, `[{"count": 2}]`,
                // and not gated by db-aggregates-enabled. A real column of
                // that name is left alone and wins, as it does at the root.
                SelectItem::Field {
                    field,
                    alias,
                    cast,
                    aggregate: None,
                    ..
                } if field.name == "count"
                    && field.json_path.is_empty()
                    && child_table
                        .as_ref()
                        .is_some_and(|table| table.get_column("count").is_none()) =>
                {
                    let mut count =
                        format!("{}.\"count\"", postrust_sql::escape_ident(&child_alias));
                    if let Some(cast) = cast {
                        count.push_str(&format!("::{cast}"));
                    }
                    parts.push(format!(
                        "{} AS {}",
                        written(count),
                        postrust_sql::escape_ident(alias.as_deref().unwrap_or("count"))
                    ));
                }
                SelectItem::Field {
                    field,
                    alias,
                    cast,
                    aggregate,
                    ..
                } => {
                    let selected = child_field(child_table, field, alias, cast, aggregate);
                    let column = postrust_core::query::QueryBuilder::column_sql(&selected.field);
                    // A schema that declared how one of its domains is written
                    // on the wire meant it wherever the value appears, and an
                    // embedded row is the same value in a different place. A
                    // cast is applied to that, as at the root.
                    let rendered = match selected.field.json_path.is_empty() {
                        false => column,
                        true => child_table
                            .as_ref()
                            .and_then(|table| table.get_column(&field.name))
                            .and_then(|c| {
                                schema_cache.representation(c.representation_type(), "json")
                            })
                            .map(|function| format!("{function}({column})"))
                            .unwrap_or(column),
                    };
                    let rendered = match &selected.cast {
                        Some(cast) => format!("({rendered})::{cast}"),
                        None => rendered,
                    };
                    let name = postrust_core::query::QueryBuilder::output_name(&selected);
                    parts.push(format!(
                        "{} AS {}",
                        written(rendered),
                        postrust_sql::escape_ident(&name)
                    ));
                }
                // Handled as an expression, not a column.
                SelectItem::Relation { .. } | SelectItem::SpreadRelation { .. } => {}
            }
        }
        if project_everything {
            parts.clear();
            // `*` is every column, and a column whose schema declared how it
            // is written on the wire is written that way wherever it appears
            // -- so with any such column the star is spelled out, each one
            // through its own function. So it is where each is written as
            // text. Otherwise it stays `alias.*`.
            let alias = postrust_sql::escape_ident(&child_alias);
            let rendered: Vec<(String, Option<&str>)> = child_table
                .map(|table| {
                    table
                        .columns
                        .iter()
                        .map(|(name, column)| {
                            (
                                name.clone(),
                                schema_cache.representation(column.representation_type(), "json"),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            let spelled_out = is_text || rendered.iter().any(|(_, function)| function.is_some());
            if spelled_out && !rendered.is_empty() {
                for (name, function) in rendered {
                    let name = postrust_sql::escape_ident(&name);
                    let column = format!("{alias}.{name}");
                    let value = match function {
                        Some(function) => format!("{function}({column})"),
                        None => column,
                    };
                    parts.push(format!("{} AS {name}", written(value)));
                }
            } else {
                parts.push(format!("{}.*", alias));
            }
        }
        for (field_name, expression) in nested_expressions {
            parts.push(format!(
                "{} AS {}",
                expression,
                postrust_sql::escape_ident(&field_name)
            ));
        }

        let inner_select = parts.join(", ");
        let child_order = embed_order_sql(
            schema_cache,
            &child_qi,
            child_select,
            &child_alias,
            ctx,
            &child_path,
            &child_names,
        )?;
        let (child_limit, child_offset) = ctx.range_for(&child_path, &child_names);
        let expression = plan.embed_expression(
            parent_alias,
            parent_row,
            &child_alias,
            &inner_select,
            child_limit,
            child_offset,
            child_where.as_deref(),
            child_order.as_deref(),
            // Positionally, with the parent row and nothing else: this surface
            // has no session to supply and no place to write an argument.
            None,
            ctx.rendering,
        )?;

        // Under the name the client used, whatever the response key is: a
        // filter naming the embed is written against that name.
        //
        // What it records is an existence test, not the expression. Asking
        // whether a to-many embed is null would never be true -- it renders as
        // `[]`, never as null -- and "did this match anything" is the question
        // either way.
        level.filterable.push((
            alias.clone().unwrap_or_else(|| relation.clone()),
            plan.inner_join_predicate(
                parent_alias,
                parent_row,
                &child_alias,
                child_where.as_deref(),
            ),
        ));

        if is_spread {
            let names = spread_output_names(schema_cache, &child_qi, child_select);
            if names.is_empty() {
                // `...clients()` spreads no columns, so there is nothing to
                // fetch and nothing to merge.
                continue;
            }
            level
                .spread_columns
                .push((format!("{}{}", SPREAD_KEY_PREFIX, child_alias), names));
        }

        let key = match is_spread {
            // A name nothing can collide with, since the object it names is
            // dissolved into its parent before anyone sees it.
            true => format!("{}{}", SPREAD_KEY_PREFIX, child_alias),
            false => alias.clone().unwrap_or_else(|| relation.clone()),
        };

        // `clients()` asks for none of the related resource's columns. It is
        // written to narrow the parent -- with `!inner`, or with a filter on
        // the embed -- and the resource itself is not part of the answer, so
        // it gets no key at all rather than an empty object. The test is
        // recursive: an embed whose only content is such an embed contributes
        // nothing either.
        if !yields_columns(child_select) {
            continue;
        }

        level.expressions.push((key, expression));
    }

    Ok(level)
}

/// The media type a function's own return type declares, where the client
/// asked for it.
///
/// A function returning a domain named `text/plain` returns text, and the
/// value is the whole response. It is still only returned that way to a client
/// that asked: the same value serialised as JSON is a perfectly good answer to
/// a request that did not.
fn declared_media_type(
    db_plan: &DbActionPlan,
    api_request: &postrust_core::api_request::ApiRequest,
) -> Option<(String, String)> {
    let DbActionPlan::Call { call, .. } = db_plan else {
        return None;
    };
    let declared = call.media_type.as_deref()?;
    let base = call.media_base_type.clone().unwrap_or_default();
    // A function declaring `*/*` says it will render whatever was asked for,
    // so every request is one it answers -- and what it answers with is bytes,
    // which on the wire is called `application/octet-stream`.
    if declared == "*/*" {
        return Some(("application/octet-stream".to_string(), base));
    }
    api_request
        .accept_media_types
        .iter()
        .any(|accepted| accepted.content_type() == declared)
        .then(|| (declared.to_string(), base))
}

/// Whether a selection produces any keys in the response.
///
/// A relation contributes only what its own selection does, so `tasks()` and
/// `tasks(projects())` are alike empty, while `tasks(name)` is not.
fn yields_columns(select: &[postrust_core::api_request::SelectItem]) -> bool {
    use postrust_core::api_request::SelectItem;

    select.iter().any(|item| match item {
        SelectItem::Field { .. } => true,
        SelectItem::Relation { select, .. } | SelectItem::SpreadRelation { select, .. } => {
            yields_columns(select)
        }
    })
}

/// Attach the relations requested in `select` onto `rows`.
///
/// One query per relation per level: the parents' join keys are collected and
/// passed as a single array, so embedding across a page of parents does not
/// become a query per row. Recurses for nested embeds.
///
/// The schema cache is taken for each relation while its query is planned, and
/// let go before the query runs. A reload waits for every guard to go, and
/// every request after it waits for the reload: a guard held across a query
/// holds them all up for as long as the query takes.
async fn embed_relations<S: State, T: Tx>(
    state: &S,
    conn: &mut T,
    parent_qi: &postrust_core::api_request::QualifiedIdentifier,
    select: &[postrust_core::api_request::SelectItem],
    rows: &mut [serde_json::Value],
    max_rows: Option<i64>,
) -> Result<(), postrust_core::Error> {
    use postrust_core::api_request::SelectItem;

    if rows.is_empty() {
        return Ok(());
    }

    for item in select {
        // A spread embed is fetched exactly like a plain one -- the two
        // differ only in where the child's columns end up, which is
        // settled once the rows are in hand.
        let (relation, alias, nested, is_spread, hint) = match item {
            SelectItem::Relation {
                relation,
                alias,
                select: nested,
                hint,
                ..
            } => (relation, alias.clone(), nested, false, hint),
            SelectItem::SpreadRelation {
                relation,
                select: nested,
                hint,
                ..
            } => (relation, None, nested, true, hint),
            SelectItem::Field { .. } => continue,
        };

        let guard = state.schema_cache().await;
        let schema_cache: &postrust_core::SchemaCache = &guard;
        let rel = schema_cache
            .find_relationship(parent_qi, relation, hint.as_deref(), &parent_qi.schema)?
            .ok_or_else(|| {
                schema_cache.relationship_not_found(
                    parent_qi,
                    relation,
                    hint.as_deref(),
                    &parent_qi.schema,
                )
            })?;

        let plan = postrust_core::embed::EmbedPlan::resolve(rel, schema_cache)?;
        let keys = postrust_core::embed::parent_keys(rows, &plan.local_column);

        // Which of the child's columns the query needs to return.
        //
        // A column that was not asked for still costs a heap read, JSON
        // serialisation in PostgreSQL, socket bytes and a parse before
        // being discarded, so the projection is worked out before the query
        // rather than filtered afterwards.
        //
        // A nested embed joins on a column of the child row, so that column
        // has to survive the projection even when the client did not ask
        // for it. A spread relation falls back to every column: its shape
        // is decided further down and is not a plain projection.
        let child_qi = postrust_core::api_request::QualifiedIdentifier::new(
            &plan.foreign_schema,
            &plan.foreign_table,
        );

        let mut child_columns: Vec<String> = Vec::new();
        let mut project_everything = nested.is_empty();
        for nested_item in nested {
            match nested_item {
                SelectItem::Field { field, .. } => child_columns.push(field.name.clone()),
                SelectItem::Relation { relation, .. } => {
                    match schema_cache
                        .find_relationship(&child_qi, relation, None, &child_qi.schema)
                        .ok()
                        .flatten()
                    {
                        Some(nested_rel) => {
                            let nested_plan =
                                postrust_core::embed::EmbedPlan::resolve(nested_rel, schema_cache)?;
                            child_columns.push(nested_plan.local_column);
                        }
                        // Leave it to the recursive call to report the
                        // unknown relation, rather than failing here with
                        // less context.
                        None => project_everything = true,
                    }
                }
                SelectItem::SpreadRelation { .. } => project_everything = true,
            }
        }
        if project_everything {
            child_columns.clear();
        }
        drop(guard);

        let mut grouped = if keys.is_empty() {
            std::collections::HashMap::new()
        } else {
            let sql = plan.children_grouped_sql(max_rows, &child_columns)?;

            let keys = postrust_sql::SqlParam::Array(
                keys.into_iter().map(postrust_sql::SqlParam::Text).collect(),
            );
            let span = embed_span(relation, &child_qi);
            if state.config().otel_db_statement {
                span.record("db.query.text", sql.as_str());
            }
            let fetched = conn.fetch_values(&sql, &[keys]).instrument(span).await?;

            // The query returns the join key and a JSON array of that
            // key's children, so the values are read straight out of the
            // columns -- the typed row converter would wrap them under the
            // expression name.
            let pairs: Vec<(serde_json::Value, serde_json::Value)> = fetched
                .into_iter()
                .filter_map(|row| {
                    let mut columns = row.into_iter();
                    Some((columns.next()?, columns.next()?))
                })
                .collect();

            postrust_core::embed::group_from_aggregated(pairs)
        };

        // Deeper embeds, if any were asked for.
        //
        // A nested embed issues one query for every child row at this
        // level, so the rows have to be contiguous for it. They arrive
        // grouped, so they are flattened for the recursive call and put
        // back afterwards. When nothing deeper was requested this is all
        // skipped, which is the common case.
        let has_deeper_embed = nested.iter().any(|item| {
            matches!(
                item,
                SelectItem::Relation { .. } | SelectItem::SpreadRelation { .. }
            )
        });

        if has_deeper_embed {
            let mut order: Vec<(String, usize)> = Vec::with_capacity(grouped.len());
            let mut flat: Vec<serde_json::Value> = Vec::new();
            for (key, children) in grouped.drain() {
                order.push((key, children.len()));
                flat.extend(children);
            }

            // Boxed: a recursive `async fn` call has to be.
            Box::pin(embed_relations(
                state, &mut *conn, &child_qi, nested, &mut flat, max_rows,
            ))
            .await?;

            let mut rest = flat.into_iter();
            for (key, count) in order {
                grouped.insert(key, rest.by_ref().take(count).collect());
            }
        }

        // Return only the requested columns of the related resource. An
        // empty nested select means every column.
        //
        // The projection in the query covers the columns; this covers what
        // is left over, which is the join column when the client did not
        // ask for it.
        // A spread picks its own columns out when it merges them, and does
        // it by the child's own column names, so pruning here would only
        // get in the way.
        let requested: Option<std::collections::HashSet<String>> = if nested.is_empty() || is_spread
        {
            None
        } else {
            Some(
                nested
                    .iter()
                    .flat_map(|nested_item| match nested_item {
                        SelectItem::Field { field, alias, .. } => {
                            vec![alias.clone().unwrap_or_else(|| field.name.clone())]
                        }
                        SelectItem::Relation {
                            relation, alias, ..
                        } => vec![alias.clone().unwrap_or_else(|| relation.clone())],
                        // A spread one level down has already merged
                        // its columns into these rows, so they are
                        // part of what was asked for.
                        SelectItem::SpreadRelation { select, .. } => select
                            .iter()
                            .filter_map(|column| match column {
                                SelectItem::Field { field, .. } => Some(field.name.clone()),
                                _ => None,
                            })
                            .collect(),
                    })
                    .collect(),
            )
        };

        if let Some(requested) = requested {
            for group in grouped.values_mut() {
                for child in group.iter_mut() {
                    if let Some(object) = child.as_object_mut() {
                        object.retain(|key, _| requested.contains(key));
                    }
                }
            }
        }
        if is_spread {
            // The child rows carry the table's own column names, so a
            // column is read by its real name and written under its alias.
            let spread_columns: Vec<(String, String)> = nested
                .iter()
                .filter_map(|nested_item| match nested_item {
                    SelectItem::Field { field, alias, .. } => Some((
                        field.name.clone(),
                        alias.clone().unwrap_or_else(|| field.name.clone()),
                    )),
                    _ => None,
                })
                .collect();
            for row in rows.iter_mut() {
                postrust_core::embed::spread_into_parent(row, &plan, &grouped, &spread_columns);
            }
        } else {
            let field_name = alias.clone().unwrap_or_else(|| relation.clone());
            for row in rows.iter_mut() {
                postrust_core::embed::attach_to_parent(row, &field_name, &plan, &grouped);
            }
        }
    }

    Ok(())
}

/// The first row of a statement that always returns one, as `fetch_one`
/// would have read it.
fn first_row(
    rows: Vec<Vec<serde_json::Value>>,
) -> Result<Vec<serde_json::Value>, postrust_core::Error> {
    rows.into_iter().next().ok_or_else(|| {
        postrust_core::Error::Internal(
            "no rows returned by a query that expected to return at least one row".into(),
        )
    })
}

/// Build an HTTP response from our response type.
fn build_response(response: PgrstResponse) -> Response<Bytes> {
    let mut builder = Response::builder().status(response.status);

    for (key, value) in &response.headers {
        builder = builder.header(key, value);
    }

    // Every header has been checked by now, so this should not fail. If it
    // does, an empty 200 would tell the client its request succeeded with
    // nothing to say; a 500 and a log line at least say that something broke.
    builder.body(response.body).unwrap_or_else(|e| {
        error!("Could not build the response: {}", e);
        error_response(postrust_core::Error::Internal(e.to_string()), false)
    })
}

/// Build an error response.
///
/// In production mode (PGRST_DEBUG=false or unset), sensitive error details
/// are hidden to prevent information leakage.
/// Build the response for a failed request.
///
/// `verbatim_db_errors` passes a database failure through as PostgreSQL
/// reported it -- its SQLSTATE, message, detail and hint -- which is what
/// PostgREST does and what a client written against PostgREST branches on.
/// [`AppConfig::verbatim_db_error`](postrust_core::AppConfig::verbatim_db_error)
/// decides it: off unless compatibility mode is on or the SQLSTATE is one
/// `PGRST_DB_ERRORS_VERBATIM` lists, because those fields mostly describe the
/// schema rather than the request: a constraint's name, a column that was not
/// selected, the text of a failing query. Everything else is reported the
/// same either way.
pub fn error_response(error: postrust_core::Error, verbatim_db_errors: bool) -> Response<Bytes> {
    error_response_with(error, verbatim_db_errors, false, None)
}

/// Build the response for a failed request as `config` says database errors
/// are answered: compatibility mode, `PGRST_DB_ERRORS_VERBATIM` and
/// `PGRST_DB_ERROR_STATUS` all decided here, so a caller holding the
/// configuration cannot leave one out.
///
/// Answers as for an anonymous request, which is what a host that does not
/// know who asked should say; see [`error_response_as`] for one that does.
pub fn error_response_for(
    config: &postrust_core::AppConfig,
    error: postrust_core::Error,
) -> Response<Bytes> {
    error_response_as(config, error, false)
}

/// [`error_response_for`], for a request known to be authenticated or not.
///
/// A missing grant (`42501`) is 401, with a `WWW-Authenticate` challenge, to
/// an anonymous request and 403, with none, to an authenticated one, as in
/// PostgREST. `authenticated` is whether the request runs as a role other than
/// the configured anonymous one; see
/// [`AppConfig::is_authenticated_role`](postrust_core::AppConfig::is_authenticated_role).
///
/// The status of a database error is, in order: what the schema raised with
/// `sqlstate 'PGRST'` or `PT<nnn>`, which is an explicit request; what
/// [`AppConfig::db_error_status`](postrust_core::AppConfig::db_error_status)
/// says, which is `PGRST_DB_ERROR_STATUS` and then the default for `P0002`;
/// and the built-in table, with the missing-grant split above.
pub fn error_response_as(
    config: &postrust_core::AppConfig,
    error: postrust_core::Error,
    authenticated: bool,
) -> Response<Bytes> {
    let verbatim_db_errors = config.verbatim_db_error(&error);
    let mapped = match &error {
        postrust_core::Error::Database(db) => config.db_error_status(db),
        _ => None,
    };
    error_response_with(error, verbatim_db_errors, authenticated, mapped)
}

/// `mapped` is the status the configuration gives this error, which takes the
/// place of the built-in table's.
fn error_response_with(
    error: postrust_core::Error,
    verbatim_db_errors: bool,
    authenticated: bool,
    mapped: Option<StatusCode>,
) -> Response<Bytes> {
    // Taken before the body is built, so that the `WWW-Authenticate` header
    // below follows the status the client is actually sent: a 401 mapped away
    // loses its challenge, and a status mapped to 401 gains one.
    let status = mapped.unwrap_or_else(|| error.status_code_as(authenticated));

    // Check if debug mode is enabled
    let debug_mode = std::env::var("PGRST_DEBUG")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);

    // A function that raised `sqlstate 'PGRST'` supplied the whole response:
    // its status, its headers and its body. Nothing here is the API layer's to
    // decide, including whether to sanitise it -- the schema wrote it.
    if let postrust_core::Error::Database(db) = &error {
        match db.raised_response() {
            Some(Ok(raised)) => {
                let mut builder = Response::builder().status(status);
                // PostgREST sends `application/json` and then the raised
                // headers after it, so a raised `Content-Type` is a second
                // one. That is kept for a body it built, which is its own
                // behaviour. A body the schema wrote is the schema's to
                // describe, and two types for it would be no answer at all,
                // so there a raised `Content-Type` replaces the default.
                let own_type = raised.body_supplied
                    && raised
                        .headers
                        .iter()
                        .any(|(name, _)| name.eq_ignore_ascii_case("content-type"));
                if !own_type {
                    builder = builder.header("content-type", "application/json");
                }
                for (name, value) in &raised.headers {
                    builder = builder.header(name, value);
                }
                return builder
                    .body(Bytes::from(
                        serde_json::to_vec(&raised.body).unwrap_or_default(),
                    ))
                    .unwrap_or_else(|_| Response::new(Bytes::new()));
            }
            // The schema meant to write a response and wrote something else.
            // Reported as the fault it is, and reported the same way whether
            // or not database errors are passed through, since this one is
            // about the schema's own text rather than about the request.
            Some(Err(fault)) => {
                return error_response(
                    postrust_core::Error::RaiseNotUnderstood(fault),
                    verbatim_db_errors,
                )
            }
            None => {}
        }
    }

    let body = if debug_mode {
        // Full error details in debug mode
        serde_json::to_vec(&error.to_json()).unwrap_or_default()
    } else if let (true, postrust_core::Error::Database(db)) = (verbatim_db_errors, &error) {
        serde_json::to_vec(&serde_json::json!({
            "code": db.code,
            "message": db.message,
            "details": db.details,
            "hint": db.hint,
        }))
        .unwrap_or_default()
    } else {
        // Sanitized error in production
        let sanitized = serde_json::json!({
            "code": error.code(),
            "message": sanitize_error_message(&error),
            "details": error.details(),
            // A hint says how to correct the request. It is carried by the
            // error itself, so it never has to reach for anything the
            // sanitised message deliberately left out.
            "hint": error.hint(),
        });
        serde_json::to_vec(&sanitized).unwrap_or_default()
    };

    let mut builder = Response::builder()
        .status(status)
        .header("content-type", "application/json");

    // A 401 has to say what would satisfy it, or a client has no way to know
    // it should be sending a token at all. Where a token *was* sent and was
    // not accepted, the challenge says which -- `invalid_token` with the
    // reason, so a client can tell "your key is wrong" from "your clock is"
    // without parsing the body.
    if status == StatusCode::UNAUTHORIZED {
        let challenge = match &error {
            postrust_core::Error::InvalidJwt(_)
            | postrust_core::Error::NoSuitableJwtKey
            | postrust_core::Error::JwtClaim(_) => format!(
                "Bearer error=\"invalid_token\", error_description=\"{}\"",
                error
            ),
            _ => "Bearer".to_string(),
        };
        builder = builder.header("www-authenticate", challenge);
    }

    builder
        .body(Bytes::from(body))
        .unwrap_or_else(|_| Response::new(Bytes::new()))
}

/// Sanitize error messages for production.
fn sanitize_error_message(error: &postrust_core::Error) -> String {
    use postrust_core::Error;

    // A schema-cache miss names what the client asked for, and the client
    // already knows that -- it is what it sent. Saying so is what makes the
    // difference between "Resource not found" and a message the client can act
    // on, and it discloses nothing it did not supply. What stays sanitised is
    // the database's own account of a failure, which is about the schema
    // rather than about the request.
    match error {
        Error::TableNotFound { name, .. } | Error::NotFound(name) => {
            return format!("Could not find the table '{}' in the schema cache", name)
        }
        Error::FunctionNotFound {
            name,
            params,
            single_param,
            ..
        } => {
            // A body that is one value carries no argument names, so there is
            // no argument list to report -- naming the function is the whole
            // of what was looked for.
            let looked_for =
                match postrust_core::error::names_only_one_param(single_param.as_deref()) {
                    true => name.clone(),
                    false => postrust_core::error::function_signature(name, params),
                };
            return format!(
                "Could not find the function {} in the schema cache",
                looked_for
            );
        }
        Error::UnacceptableSchema { requested, .. } => {
            return format!("Invalid schema: {}", requested)
        }
        // Names only the view the client addressed and the operation it asked
        // for, which is what it has to change.
        Error::Database(db) if db.is_unwritable_view() => return db.message.clone(),
        // The candidate list is the whole point of the message: it names the
        // signatures that could not be told apart.
        Error::AmbiguousFunction { .. } | Error::AmbiguousRelationship { .. } => {
            // The candidates are the whole point of these messages: they name
            // what could not be told apart.
            return error.to_string();
        }
        _ => {}
    }

    (match error {
        Error::ColumnNotFound(_) => "Column not found",
        // The column is the client's own word and the relation is the one it
        // addressed, so naming both says nothing it did not send.
        Error::UnknownColumn { .. } => return error.to_string(),
        // Each of these says only what the request itself said: the resource
        // it named, the preference it sent, the shape it asked for. Repeating
        // that back tells the client nothing it did not already know, and is
        // the difference between a message it can act on and one it cannot.
        Error::RelationshipNotFound { .. }
        | Error::NotAnEmbeddedResource(_)
        | Error::RelatedOrderNotPossible { .. }
        | Error::InvalidPreferences(_)
        | Error::NotSingular { .. }
        | Error::InvalidRange(_)
        | Error::InvalidBody(_)
        | Error::UnsupportedMethod(_)
        | Error::InvalidRpcMethod(_)
        | Error::InvalidPutFilters
        | Error::PutLimitNotAllowed
        | Error::PutMatchingPk
        | Error::MaxAffectedExceeded(_)
        | Error::MaxAffectedRpcViolation
        | Error::InvalidGucHeaders
        | Error::InvalidGucStatus
        | Error::InvalidMediaType(_)
        // Says only that the rows the request asked for carry no geometry,
        // which is about the request's own shape and is what the client has
        // to change.
        | Error::MissingGeometryColumn
        // Quotes the client's own URL back at it, and names the grammar the
        // API publishes. Neither is the schema's.
        | Error::UnparsableQuery { .. }
        // Says nothing about the schema beyond that one RAISE is malformed,
        // which is what the author has to fix.
        | Error::RaiseNotUnderstood(_)
        | Error::InvalidResourcePath
        | Error::RootMetadataDisabled => return error.to_string(),
        Error::InvalidPath(_) => "Invalid request path",
        // What the token failed on is the client's own token, so naming it
        // costs nothing and is the only way it can tell a bad signature from
        // an expired one.
        Error::InvalidJwt(_)
        | Error::NoSuitableJwtKey
        | Error::JwtClaim(_)
        | Error::MissingAuth => return error.to_string(),
        Error::InsufficientPermissions(_) => "Forbidden",

        // A fixed policy message that reveals nothing about the request or the
        // schema, so it is passed through verbatim -- and it is what PostgREST
        // says, which is what a client branching on it will be matching.
        Error::AggregatesNotAllowed => "Use of aggregate functions is not allowed",
        Error::InvalidHeader(_) | Error::InvalidQueryParam(_) => "Invalid request",
        // The token's own claim, which its holder can read: saying so tells
        // them nothing new, and "Database error" beside a 401 tells them
        // nothing at all.
        Error::Database(db) if db.is_missing_role() => {
            "The role this token names is not one the server has"
        }
        // The status says as much already. Which table or column it was
        // stays in the log: the database names one the request may not have,
        // a view's underlying table for instance.
        Error::Database(db) if db.is_missing_grant() => "Permission denied",
        Error::Database(_) => "Database error",
        Error::ConnectionPool(_) => "Service temporarily unavailable",
        Error::Internal(_) => "Internal server error",
        _ => "An error occurred",
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    /// A `$1` inside a quoted literal is text, so renumbering leaves it be.
    #[test]
    fn placeholders_in_literals_are_not_renumbered() {
        use super::shift_placeholders;
        assert_eq!(
            shift_placeholders("a = $1 AND b ~~ '%$1' AND \"c$2\" = $2", 3),
            "a = $4 AND b ~~ '%$1' AND \"c$2\" = $5"
        );
        assert_eq!(
            shift_placeholders("x ~~ 'it''s $1' AND y = $1", 1),
            "x ~~ 'it''s $1' AND y = $2"
        );
    }

    use super::{query_error_log, QueryErrorLog};
    use http::StatusCode;

    fn database(code: &str) -> postrust_core::db::DbError {
        reported(code, "message")
    }

    fn reported(code: &str, message: &str) -> postrust_core::db::DbError {
        postrust_core::db::DbError::database(
            "driver message",
            postrust_core::error::DatabaseError {
                code: code.into(),
                message: message.into(),
                details: None,
                hint: None,
                constraint: None,
                table: None,
                column: None,
            },
        )
    }

    /// Every host answers through `error_response_for`, so this is where
    /// `PGRST_DB_ERRORS_VERBATIM` is held to: a listed SQLSTATE in its own
    /// words, any other sanitised.
    #[test]
    fn error_response_for_passes_through_only_listed_sqlstates() {
        let body = |config: &postrust_core::AppConfig, code: &str| {
            let error = postrust_core::Error::from(reported(code, "the covered area is required"));
            let response = super::error_response_for(config, error);
            serde_json::from_slice::<serde_json::Value>(response.body()).unwrap()
        };
        let mut config = postrust_core::AppConfig::default();
        config.db_errors_verbatim = vec!["P0001".to_string()];

        let listed = body(&config, "P0001");
        assert_eq!(listed["code"], "P0001");
        assert_eq!(listed["message"], "the covered area is required");
        let unlisted = body(&config, "23505");
        assert_eq!(unlisted["message"], "Database error");
        assert_ne!(unlisted["code"], "23505");
        let default = body(&postrust_core::AppConfig::default(), "P0001");
        assert_eq!(default["message"], "Database error");
    }

    /// A missing grant is told apart from a fault of the server's, and comes
    /// with the one thing a caller can do about it; what the database said is
    /// still not repeated.
    #[test]
    fn a_missing_grant_says_so_and_how_to_ask_for_less() {
        let error =
            postrust_core::Error::from(reported("42501", "permission denied for table notes"));
        let response = super::error_response_for(&postrust_core::AppConfig::default(), error);
        let body: serde_json::Value = serde_json::from_slice(response.body()).unwrap();
        assert_eq!(body["message"], "Permission denied");
        assert!(body["hint"].as_str().unwrap().contains("select"), "{body}");
        assert!(!body.to_string().contains("notes"), "{body}");

        // The same SQLSTATE for a row a policy turned away, or a function the
        // role may not call: still a refusal, and not one that asking for
        // fewer columns gets past.
        for message in [
            "new row violates row-level security policy for table \"notes\"",
            "permission denied for function publish",
            "permission denied for schema app",
        ] {
            let error = postrust_core::Error::from(reported("42501", message));
            let response = super::error_response_for(&postrust_core::AppConfig::default(), error);
            let body: serde_json::Value = serde_json::from_slice(response.body()).unwrap();
            assert_eq!(body["message"], "Permission denied", "{message}");
            assert!(body["hint"].is_null(), "{message}: {body}");
        }
    }

    /// The status a configuration gives an error raised with `code`, and the
    /// challenge that goes with it, for an anonymous or authenticated request.
    fn answered(
        config: &postrust_core::AppConfig,
        code: &str,
        message: &str,
        details: Option<&str>,
        authenticated: bool,
    ) -> (StatusCode, bool) {
        let error = postrust_core::Error::Database(postrust_core::error::DatabaseError {
            code: code.into(),
            message: message.into(),
            details: details.map(str::to_string),
            hint: None,
            constraint: None,
            table: None,
            column: None,
        });
        let response = super::error_response_as(config, error, authenticated);
        let challenged = response.headers().contains_key("www-authenticate");
        (response.status(), challenged)
    }

    /// Outside compatibility mode `P0002` is a 404; inside it PostgREST's 500;
    /// and a mapping of the operator's own wins in both.
    #[test]
    fn no_data_found_is_a_404_by_default_and_a_500_in_compat_mode() {
        let mut config = postrust_core::AppConfig::default();
        let status = |config: &postrust_core::AppConfig| {
            answered(config, "P0002", "no data found", None, false).0
        };
        assert_eq!(status(&config), StatusCode::NOT_FOUND);

        config.compat_mode = true;
        assert_eq!(status(&config), StatusCode::INTERNAL_SERVER_ERROR);

        config.db_error_status.insert("P0002".to_string(), 410);
        assert_eq!(status(&config), StatusCode::GONE);
        config.compat_mode = false;
        config.db_error_status.insert("P0002".to_string(), 500);
        assert_eq!(status(&config), StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// What the schema asked for is not the configuration's to change, and the
    /// built-in table still answers what nothing maps.
    #[test]
    fn a_status_the_schema_raised_is_not_remapped() {
        let mut config = postrust_core::AppConfig::default();
        config.db_error_status.insert("*".to_string(), 418);
        config.db_error_status.insert("PT*".to_string(), 418);
        config.db_error_status.insert("PGRST".to_string(), 418);

        assert_eq!(
            answered(&config, "PT402", "pay", None, false).0,
            StatusCode::PAYMENT_REQUIRED
        );
        let raised = r#"{"code":"x","message":"y"}"#;
        let detail = r#"{"status":402,"headers":{}}"#;
        assert_eq!(
            answered(&config, "PGRST", raised, Some(detail), false).0,
            StatusCode::PAYMENT_REQUIRED
        );
        // Anything else is the configuration's.
        assert_eq!(
            answered(&config, "23505", "dup", None, false).0,
            StatusCode::IM_A_TEAPOT
        );
    }

    /// The challenge follows the status that is sent: mapping a missing grant
    /// away drops it, and mapping to 401 adds it.
    #[test]
    fn the_challenge_follows_the_final_status() {
        let mut config = postrust_core::AppConfig::default();
        assert_eq!(
            answered(&config, "42501", "denied", None, false),
            (StatusCode::UNAUTHORIZED, true)
        );
        assert_eq!(
            answered(&config, "42501", "denied", None, true),
            (StatusCode::FORBIDDEN, false)
        );

        config.db_error_status.insert("42501".to_string(), 404);
        assert_eq!(
            answered(&config, "42501", "denied", None, false),
            (StatusCode::NOT_FOUND, false)
        );
        config.db_error_status.insert("42501".to_string(), 401);
        assert_eq!(
            answered(&config, "42501", "denied", None, true),
            (StatusCode::UNAUTHORIZED, true)
        );
        config.db_error_status.clear();
        config.db_error_status.insert("23*".to_string(), 401);
        assert_eq!(
            answered(&config, "23505", "dup", None, false),
            (StatusCode::UNAUTHORIZED, true)
        );
    }

    #[test]
    fn what_the_schema_answers_on_purpose_is_a_refusal() {
        for (code, status) in [
            // A function answering "not found".
            ("PT404", StatusCode::NOT_FOUND),
            // A check constraint, a duplicate key.
            ("23514", StatusCode::BAD_REQUEST),
            ("23505", StatusCode::CONFLICT),
            // `id=eq.abc` on an integer column.
            ("22P02", StatusCode::BAD_REQUEST),
        ] {
            assert_eq!(
                query_error_log(&database(code)),
                QueryErrorLog::Refused(status),
                "{code}"
            );
        }
    }

    #[test]
    fn a_write_the_view_cannot_take_is_a_refusal() {
        assert_eq!(
            query_error_log(&reported("55000", "cannot update view \"j\"")),
            QueryErrorLog::Refused(StatusCode::METHOD_NOT_ALLOWED)
        );
        // The same SQLSTATE about anything else is the server's.
        assert_eq!(
            query_error_log(&reported("55000", "lock is not available")),
            QueryErrorLog::Fault
        );
    }

    #[test]
    fn faults_answered_with_a_4xx_are_still_faults() {
        for code in [
            "42601", // SQL the planner got wrong
            "42703", // likewise
            "42P01", // a dropped table the schema cache still lists
            "42501", // a missing grant
            "P0001", // a bare RAISE EXCEPTION
            "22012", // a function's arithmetic
        ] {
            assert!(
                database(code)
                    .as_database()
                    .unwrap()
                    .status_code()
                    .is_client_error(),
                "{code} is not a 4xx, so this case tests nothing"
            );
            assert_eq!(
                query_error_log(&database(code)),
                QueryErrorLog::Fault,
                "{code}"
            );
        }
    }

    #[test]
    fn server_errors_and_broken_connections_are_faults() {
        for code in ["XX000", "PT500"] {
            assert_eq!(
                query_error_log(&database(code)),
                QueryErrorLog::Fault,
                "{code}"
            );
        }
        let broken = postrust_core::db::DbError::connection("closed");
        assert_eq!(query_error_log(&broken), QueryErrorLog::Fault);
        assert_eq!(query_error_log(&broken.queued()), QueryErrorLog::Fault);
    }

    #[test]
    fn a_queued_refusal_stays_a_refusal_whatever_its_status() {
        for code in ["XX000", "PT403"] {
            assert_eq!(
                query_error_log(&database(code).queued()),
                QueryErrorLog::RefusedBefore
            );
        }
    }

    /// A data-modifying `WITH` may only appear at the top level, so anything
    /// that wraps the statement has to leave the clause where it is.
    #[test]
    fn a_leading_cte_is_lifted_off_the_statement() {
        let (clause, body) = super::split_leading_cte(
            "WITH pgrst_mutation_result AS (DELETE FROM t WHERE n = ')' RETURNING t.id) \
             SELECT \"id\" FROM \"pgrst_mutation_result\"",
        );

        assert_eq!(
            clause,
            "WITH pgrst_mutation_result AS (DELETE FROM t WHERE n = ')' RETURNING t.id) "
        );
        assert_eq!(body, "SELECT \"id\" FROM \"pgrst_mutation_result\"");
    }

    /// A plain read has no clause to lift.
    #[test]
    fn a_statement_without_a_cte_is_left_alone() {
        let sql = "SELECT \"id\" FROM \"test\".\"items\"";
        let (clause, body) = super::split_leading_cte(sql);

        assert!(clause.is_empty());
        assert_eq!(body, sql);
    }

    use super::*;
    use postrust_core::plan::CallParams;
    use postrust_core::QualifiedIdentifier;
    use serde_json::json;

    fn call_plan(name: &str, returns_set: bool) -> CallPlan {
        CallPlan {
            output_columns: Vec::new(),
            media_type: None,
            media_base_type: None,
            function: QualifiedIdentifier::new("public", name),
            params: CallParams::None,
            returns_scalar: !returns_set,
            return_type: None,
            returns_set,
            returns_composite: false,
            volatility: "Volatile".into(),
            param_types: Vec::new(),
            returns_void: false,
            variadic_params: Vec::new(),
        }
    }

    fn composite_call_plan(name: &str, returns_set: bool) -> CallPlan {
        CallPlan {
            returns_composite: true,
            returns_scalar: false,
            return_type: None,
            ..call_plan(name, returns_set)
        }
    }

    #[test]
    fn unwraps_json_return_to_bare_object() {
        // `SELECT * FROM sync(...)` on a json-returning function yields a single
        // column named after the function.
        let rows = vec![json!({"sync": {"ok": true, "count": 3}})];
        let (rows, singular) = unwrap_rpc_rows(rows, &call_plan("sync", false));
        assert!(singular, "non-set-returning function should be singular");
        assert_eq!(rows, vec![json!({"ok": true, "count": 3})]);
    }

    #[test]
    fn unwraps_scalar_return() {
        let rows = vec![json!({"add": 42})];
        let (rows, singular) = unwrap_rpc_rows(rows, &call_plan("add", false));
        assert!(singular);
        assert_eq!(rows, vec![json!(42)]);
    }

    #[test]
    fn unwraps_setof_scalar_to_array() {
        let rows = vec![json!({"gen": 1}), json!({"gen": 2})];
        let (rows, singular) = unwrap_rpc_rows(rows, &call_plan("gen", true));
        assert!(!singular, "set-returning function should not be singular");
        assert_eq!(rows, vec![json!(1), json!(2)]);
    }

    #[test]
    fn leaves_multi_column_rows_untouched() {
        // `RETURNS TABLE(...)` / composite set: rows already have real columns
        // and must not be un-nested.
        let rows = vec![json!({"id": 1, "name": "a"}), json!({"id": 2, "name": "b"})];
        let (out, singular) =
            unwrap_rpc_rows(rows.clone(), &composite_call_plan("list_users", true));
        assert!(!singular);
        assert_eq!(out, rows);
    }

    #[test]
    fn leaves_table_column_named_like_function_untouched() {
        // `CREATE FUNCTION foo() RETURNS TABLE(foo int)`: the single output
        // column legitimately shares the function's name. The composite
        // return-type metadata must prevent it from being mistaken for the
        // function-name wrapper.
        let rows = vec![json!({"foo": 1}), json!({"foo": 2})];
        let (out, singular) = unwrap_rpc_rows(rows.clone(), &composite_call_plan("foo", true));
        assert!(!singular);
        assert_eq!(out, rows);
    }

    #[test]
    fn single_composite_return_is_singular_but_not_unwrapped() {
        // A non-set function returning a row type expands to its columns;
        // nothing to un-nest, but the result still renders as a bare object.
        let rows = vec![json!({"id": 1, "name": "a"})];
        let (out, singular) =
            unwrap_rpc_rows(rows.clone(), &composite_call_plan("get_user", false));
        assert!(singular);
        assert_eq!(out, rows);
    }

    #[test]
    fn leaves_single_key_row_untouched_when_key_is_not_function_name() {
        // A single real column that happens to be the only column should not be
        // mistaken for the function-name wrapper.
        let rows = vec![json!({"id": 7})];
        let (out, _) = unwrap_rpc_rows(rows.clone(), &call_plan("get_thing", false));
        assert_eq!(out, rows);
    }
}
