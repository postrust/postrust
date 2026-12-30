//! Response formatting for Postrust.
//!
//! Handles content negotiation and response formatting for JSON, CSV, and other formats.

#![warn(missing_docs)]

mod headers;
pub use headers::parse_guc_headers;
mod json;

pub use headers::ContentRange;
// Re-exported for the crates.io consumers the name is public API for. Allowed
// here so that the re-export itself does not trip the deprecation it carries.
#[allow(deprecated)]
pub use headers::build_response_headers;
pub use json::format_json_response;

use http::{HeaderMap, HeaderValue, StatusCode};
use postrust_core::{ApiRequest, MediaType};
use serde::Serialize;

/// A formatted HTTP response.
#[derive(Clone, Debug)]
pub struct Response {
    /// HTTP status code
    pub status: StatusCode,
    /// Response headers
    pub headers: HeaderMap,
    /// Response body
    pub body: bytes::Bytes,
}

impl Response {
    /// Create a new response.
    pub fn new(status: StatusCode, body: impl Into<bytes::Bytes>) -> Self {
        Self {
            status,
            headers: HeaderMap::new(),
            body: body.into(),
        }
    }

    /// Create a JSON response.
    pub fn json<T: Serialize>(status: StatusCode, value: &T) -> Result<Self, serde_json::Error> {
        let body = serde_json::to_vec(value)?;
        let mut response = Self::new(status, body);
        response.set_content_type("application/json; charset=utf-8");
        Ok(response)
    }

    /// Create an empty response.
    pub fn empty(status: StatusCode) -> Self {
        Self::new(status, bytes::Bytes::new())
    }

    /// Set a header.
    /// Add a header without replacing one of the same name.
    ///
    /// A response may legitimately carry two `Set-Cookie`s, which `set_header`
    /// -- being a replace -- cannot express.
    pub fn append_header(&mut self, name: &str, value: &str) {
        if let (Ok(name), Ok(value)) = (
            http::header::HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            self.headers.append(name, value);
        }
    }

    /// Set a header, replacing any already present under that name.
    ///
    /// A name or value that is not valid as an HTTP header is dropped rather
    /// than reported: these are built from database output, and one bad GUC
    /// should not fail an otherwise good response.
    pub fn set_header(&mut self, name: &str, value: &str) {
        if let Ok(v) = HeaderValue::from_str(value) {
            self.headers.insert(
                http::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                v,
            );
        }
    }

    /// Set Content-Type header.
    pub fn set_content_type(&mut self, content_type: &str) {
        self.set_header("content-type", content_type);
    }

    /// Set Content-Range header.
    pub fn set_content_range(&mut self, range: &ContentRange) {
        self.set_header("content-range", &range.to_string());
    }

    /// Set Location header.
    pub fn set_location(&mut self, location: &str) {
        self.set_header("location", location);
    }
}

/// Format a query result as a response.
pub fn format_response(
    request: &ApiRequest,
    result: &QueryResult,
) -> Result<Response, FormatError> {
    let media_type = result
        .media_type
        .clone()
        .or_else(|| request.accept_media_types.first().cloned())
        .unwrap_or(MediaType::ApplicationJson);

    // A mutation the caller wanted no representation from sends no body at
    // all -- not an empty JSON array, which is what an empty row set would
    // otherwise render as. The headers still apply.
    // A media type the schema renders itself: the database produced the whole
    // payload, so there is nothing here to serialise.
    if let Some((media_type, body)) = &result.raw_body {
        let mut response = Response::new(result.status, body.clone());
        // Every media type the server names is UTF-8 except the ones that are
        // not text at all: a stream of bytes has no encoding, and one the
        // schema named itself is not this side's to characterise.
        let charset = match media_type.as_str() {
            "application/octet-stream" => "",
            already if already.contains("charset=") => "",
            text if text.starts_with("text/") || text.contains("json") => "; charset=utf-8",
            _ => "",
        };
        response.set_content_type(&format!("{}{}", media_type, charset));
        // The body being rendered by something other than this side does not
        // change what else the response has to say: where the created row is,
        // which preference was honoured, what the function set. Only the body
        // was somebody else's to write.
        add_common_headers(&mut response, request, result);
        return Ok(response);
    }

    if result.omit_body {
        // Asking for a single object is a constraint on the statement, not on
        // the payload: a caller that named one row and changed five has not
        // had its request answered, however little of it it wanted back.
        if let MediaType::SingularJson { nullable, .. } = &media_type {
            match (result.affected, nullable) {
                (1, _) | (0, true) => {}
                (0, false) => return Err(FormatError::NotFound),
                _ => return Err(FormatError::MultipleRows),
            }
        }
        let mut response = Response::new(result.status, bytes::Bytes::new());
        add_common_headers(&mut response, request, result);
        return Ok(response);
    }

    // `;nulls=stripped` asks for keys with a null value to be left out
    // entirely, rather than sent as nulls. Any other response is written from
    // the rows where they are: copying them can cost more than writing them.
    let stripped: Vec<serde_json::Value>;
    let rows = match &media_type {
        MediaType::SingularJson {
            strip_nulls: true, ..
        }
        | MediaType::ArrayJson {
            strip_nulls: true, ..
        } => {
            stripped = result.rows.iter().cloned().map(strip_nulls).collect();
            &stripped
        }
        _ => &result.rows,
    };

    match &media_type {
        MediaType::ApplicationJson => {
            let body = if result.singular {
                format_singular_or_null(rows)?
            } else {
                format_json_response(rows)?
            };
            let mut response = Response::new(result.status, body);
            response.set_content_type("application/json; charset=utf-8");
            add_common_headers(&mut response, request, result);
            Ok(response)
        }
        MediaType::TextCsv => {
            let body = format_csv_response(rows, result.compat_mode)?;
            let mut response = Response::new(result.status, body);
            response.set_content_type("text/csv; charset=utf-8");
            add_common_headers(&mut response, request, result);
            Ok(response)
        }
        MediaType::SingularJson { nullable, .. } => {
            let body = format_singular_json(rows, *nullable)?;
            let mut response = Response::new(result.status, body);
            response.set_content_type("application/vnd.pgrst.object+json; charset=utf-8");
            add_common_headers(&mut response, request, result);
            Ok(response)
        }
        other => {
            // Default to JSON (covers `*/*`, e.g. a default curl request).
            let body = if result.singular {
                format_singular_or_null(rows)?
            } else {
                format_json_response(rows)?
            };
            let mut response = Response::new(result.status, body);
            // The body is JSON either way, but a client that asked for one of
            // PostgREST's own JSON media types is told it got that: the type
            // is how it knows the shape it negotiated was honoured.
            let content_type = match other {
                // PostgREST only has a media type for the stripped array; a
                // plain `vnd.pgrst.array+json` is `application/json`
                // (`MediaType.hs`, `checkArrayNullStrip`). Compatibility mode
                // follows it; by default the client is told the type it asked
                // for was honoured.
                MediaType::ArrayJson { strip_nulls } if result.compat_mode => {
                    if *strip_nulls {
                        "application/vnd.pgrst.array+json;nulls=stripped; charset=utf-8"
                    } else {
                        "application/json; charset=utf-8"
                    }
                }
                MediaType::ArrayJson { .. } => "application/vnd.pgrst.array+json; charset=utf-8",
                MediaType::OpenApi => "application/openapi+json; charset=utf-8",
                _ => "application/json; charset=utf-8",
            };
            response.set_content_type(content_type);
            add_common_headers(&mut response, request, result);
            Ok(response)
        }
    }
}

/// Which preferences this request could honour.
pub(crate) fn preference_scope(
    request: &ApiRequest,
    resolution_applies: bool,
) -> postrust_core::api_request::preferences::PreferenceScope {
    use postrust_core::api_request::preferences::PreferenceScope;
    use postrust_core::api_request::{Action, DbAction, Mutation};

    let Action::Db(action) = &request.action else {
        return PreferenceScope::read();
    };

    match action {
        DbAction::RelationMut { mutation, .. } => PreferenceScope {
            resolution: matches!(mutation, Mutation::Create) && resolution_applies,
            representation: true,
            missing: matches!(mutation, Mutation::Create | Mutation::Update),
            max_affected: matches!(mutation, Mutation::Update | Mutation::Delete),
        },
        DbAction::Routine { .. } => PreferenceScope {
            max_affected: true,
            ..PreferenceScope::read()
        },
        _ => PreferenceScope::read(),
    }
}

/// Remove every key whose value is null, at every depth.
///
/// `Accept: application/vnd.pgrst.array+json;nulls=stripped` asks for a body
/// carrying only what a row actually has, which for a wide table with few
/// populated columns is most of the response.
fn strip_nulls(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(fields) => serde_json::Value::Object(
            fields
                .into_iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(key, value)| (key, strip_nulls(value)))
                .collect(),
        ),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(strip_nulls).collect())
        }
        other => other,
    }
}

/// Add common response headers.
fn add_common_headers(response: &mut Response, request: &ApiRequest, result: &QueryResult) {
    // Content-Range
    if let Some(range) = &result.content_range {
        response.set_content_range(range);
    }

    // Location (for POST)
    if let Some(location) = &result.location {
        response.set_location(location);
    }

    // Allow (for OPTIONS)
    if let Some(allow) = &result.allow {
        response.set_header("allow", allow);
    }

    // Preference-Applied
    if let Some(applied) = postrust_core::api_request::preferences::preference_applied(
        &request.preferences,
        preference_scope(request, result.resolution_applies),
    ) {
        response.set_header("preference-applied", &applied);
    }

    // Content-Profile
    if request.negotiated_by_profile {
        response.set_header("content-profile", &request.schema);
    }

    // A function's own headers go last, and a name it sets replaces the
    // built-in of that name (PostgREST's `addHeadersIfNotIncluded`): a
    // `Content-Type` the function chose is the one sent, not a second one
    // beside ours. Within the function's own headers a name may still repeat
    // -- two `Set-Cookie`s -- since the shape of the setting is an array
    // precisely so that it can.
    if let Some(guc) = &result.guc_headers {
        if let Some(headers) = crate::headers::parse_guc_headers(guc) {
            let mut replaced = std::collections::HashSet::new();
            for (name, value) in headers {
                if let Ok(header_name) = http::header::HeaderName::from_bytes(name.as_bytes()) {
                    if replaced.insert(header_name.clone()) {
                        response.headers.remove(&header_name);
                    }
                }
                response.append_header(&name, &value);
            }
        }
    }
}

/// Format a result as a single value (PostgREST-compatibility RPC responses).
///
/// A single row is emitted bare (not array-wrapped), no rows becomes `null`,
/// and the (unexpected) multi-row case falls back to a JSON array so no data
/// is silently dropped.
fn format_singular_or_null(rows: &[serde_json::Value]) -> Result<bytes::Bytes, FormatError> {
    match rows.len() {
        0 => Ok(bytes::Bytes::from_static(b"null")),
        1 => Ok(bytes::Bytes::from(serde_json::to_vec(&rows[0])?)),
        _ => format_json_response(rows),
    }
}

/// Format singular JSON (single object or null).
fn format_singular_json(
    rows: &[serde_json::Value],
    nullable: bool,
) -> Result<bytes::Bytes, FormatError> {
    match rows.len() {
        0 if nullable => Ok(bytes::Bytes::from_static(b"null")),
        0 => Err(FormatError::NotFound),
        1 => Ok(bytes::Bytes::from(serde_json::to_vec(&rows[0])?)),
        _ => Err(FormatError::MultipleRows),
    }
}

/// Format CSV response.
///
/// Rows that are not objects are a scalar function's results, unwrapped. They
/// have no name of their own, so the column has the one PostgREST gives it.
///
/// Every line ends in a line break. PostgREST puts one between lines alone, and
/// answers no rows with the one between an empty header and nothing.
fn format_csv_response(
    rows: &[serde_json::Value],
    compat_mode: bool,
) -> Result<bytes::Bytes, FormatError> {
    let Some(first) = rows.first() else {
        return Ok(bytes::Bytes::from_static(match compat_mode {
            true => b"\n",
            false => b"",
        }));
    };

    // Get headers from first row
    let headers: Vec<&str> = match first {
        serde_json::Value::Object(map) => map.keys().map(String::as_str).collect(),
        _ => vec!["pgrst_scalar"],
    };
    let names: Vec<String> = headers.iter().map(|name| csv_field(name)).collect();
    let mut output = names.join(",");
    output.push('\n');

    // Write rows
    for row in rows {
        let values: Vec<String> = match row {
            serde_json::Value::Object(map) => headers
                .iter()
                .map(|name| map.get(*name).map(csv_value).unwrap_or_default())
                .collect(),
            scalar => vec![csv_value(scalar)],
        };
        output.push_str(&values.join(","));
        output.push('\n');
    }
    if compat_mode {
        output.pop();
    }

    Ok(bytes::Bytes::from(output))
}

/// Render a value as a CSV field.
///
/// The engine asks PostgreSQL for each column as text, so most values are
/// strings already. What is left is an embed, which is written as its JSON
/// text, and the columns of a result the engine could not name them for.
fn csv_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => String::new(),
        serde_json::Value::Bool(true) => "t".to_string(),
        serde_json::Value::Bool(false) => "f".to_string(),
        serde_json::Value::String(text) => csv_field(text),
        other => csv_field(&other.to_string()),
    }
}

/// Quote a field that would not read back as the text it is.
///
/// That is one holding a separator, a line break or a quote, and also the two
/// spellings of null in a CSV request body: an empty field and the word NULL.
fn csv_field(text: &str) -> String {
    let reads_as_null = text.is_empty() || text == "NULL";
    if reads_as_null || text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_string()
    }
}

/// Query result for response formatting.
#[derive(Clone, Debug, Default)]
pub struct QueryResult {
    /// HTTP status code
    pub status: StatusCode,
    /// Result rows
    pub rows: Vec<serde_json::Value>,
    /// Total row count (for pagination)
    pub total_count: Option<i64>,
    /// Content range
    pub content_range: Option<ContentRange>,
    /// Location header (for POST)
    pub location: Option<String>,
    /// The methods an OPTIONS request is answering about.
    ///
    /// Only an OPTIONS sets this; every other response leaves it `None` and
    /// sends no `Allow`, since the question was not asked.
    pub allow: Option<String>,
    /// Custom headers from GUC
    pub guc_headers: Option<String>,
    /// Custom status from GUC
    pub guc_status: Option<String>,
    /// Whether to send no body at all.
    ///
    /// Set for a mutation the caller asked no representation from: the
    /// response carries headers and a status but no payload, where an empty
    /// row set would otherwise render as `[]`.
    pub omit_body: bool,
    /// How many rows the statement affected.
    ///
    /// Distinct from `rows.len()`, which is empty when no representation was
    /// asked for. How many rows a write touched is a fact about the write, and
    /// a caller that asked for exactly one object is owed an answer about it
    /// whether or not it wanted the object back.
    pub affected: usize,
    /// Whether the result should be rendered as a single (un-arrayed) value.
    ///
    /// Set for PostgREST-compatibility RPC responses where the underlying
    /// function is not set-returning: the bare object/scalar is returned
    /// instead of a one-element array.
    pub singular: bool,
    /// A body the database rendered in full, with the media type it is in.
    ///
    /// Set when the request asked for a media type the schema declares its own
    /// renderer for. The value is the whole payload, so it replaces the usual
    /// JSON rendering rather than being wrapped in it.
    pub raw_body: Option<(String, Vec<u8>)>,
    /// Set when the requested range lies past the end of the result: the
    /// message of the `PGRST103` it is answered with.
    ///
    /// The result still carries the headers such a response has
    /// (`Content-Range`, `Preference-Applied`); the caller supplies the body.
    pub unsatisfiable: Option<String>,
    /// The media type the engine negotiated for this response.
    ///
    /// The engine decides which of the accepted types it can render, and the
    /// response is formatted as that one -- not as whichever the client listed
    /// first, which may be one nothing here renders. `None` formats as the
    /// first accepted type, as before.
    pub media_type: Option<MediaType>,
    /// Whether a `Prefer: resolution` could have been honoured: the insert had
    /// a primary key or `?on_conflict=` to conflict on. Reported in
    /// `Preference-Applied` only then.
    pub resolution_applies: bool,
    /// Whether compatibility mode is on, for the places where the response
    /// follows PostgREST's media types exactly rather than naming the one the
    /// client asked for.
    pub compat_mode: bool,
}

/// Response formatting error.
#[derive(Debug, thiserror::Error)]
pub enum FormatError {
    /// The rows could not be serialised. Reported as 500: the request was
    /// answerable and this server failed to render the answer.
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    /// A singular response was asked for and no row matched.
    #[error("Resource not found")]
    NotFound,

    /// A singular response was asked for and more than one row matched, which
    /// is 406 rather than 500: the rows are fine, the requested shape is not.
    #[error("Multiple rows returned for singular response")]
    MultipleRows,
}

impl FormatError {
    /// The HTTP status this failure is answered with.
    pub fn status_code(&self) -> StatusCode {
        match self {
            Self::Json(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::MultipleRows => StatusCode::NOT_ACCEPTABLE,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn result(rows: Vec<serde_json::Value>, singular: bool) -> QueryResult {
        QueryResult {
            status: StatusCode::OK,
            rows,
            singular,
            ..Default::default()
        }
    }

    /// Every field is quoted by the same rule -- column names, arrays and
    /// objects included -- so a comma inside one does not begin another.
    #[test]
    fn csv_quotes_whatever_would_not_read_back() {
        let req = ApiRequest {
            accept_media_types: vec![MediaType::TextCsv],
            ..Default::default()
        };
        let rows = vec![
            json!({"a,b": "x,y", "c": ["p", "q"], "d": {"k": 1}, "e": 1.5, "f": true}),
            json!({"a,b": "one\rtwo", "c": [], "d": null, "e": "", "f": "NULL"}),
            json!({"a,b": "say \"hi\"", "c": [7], "d": "one\ntwo", "e": -2, "f": false}),
        ];
        let resp = format_response(&req, &result(rows, false)).unwrap();
        assert_eq!(
            std::str::from_utf8(&resp.body).unwrap(),
            "\"a,b\",c,d,e,f\n\
             \"x,y\",\"[\"\"p\"\",\"\"q\"\"]\",\"{\"\"k\"\":1}\",1.5,t\n\
             \"one\rtwo\",[],,\"\",\"NULL\"\n\
             \"say \"\"hi\"\"\",[7],\"one\ntwo\",-2,f\n"
        );
    }

    /// PostgREST ends the last line of its CSV with nothing.
    #[test]
    fn csv_ends_as_postgrest_ends_it_in_compatibility_mode() {
        let req = ApiRequest {
            accept_media_types: vec![MediaType::TextCsv],
            ..Default::default()
        };
        let body = |rows: Vec<serde_json::Value>, compat_mode| {
            let result = QueryResult {
                compat_mode,
                ..result(rows, false)
            };
            let body = format_response(&req, &result).unwrap().body;
            String::from_utf8(body.to_vec()).unwrap()
        };
        let rows = || vec![json!({"a": 1, "b": "x"}), json!({"a": 2, "b": null})];
        assert_eq!(body(rows(), false), "a,b\n1,x\n2,\n");
        assert_eq!(body(rows(), true), "a,b\n1,x\n2,");
        assert_eq!(body(vec![], false), "");
        assert_eq!(body(vec![], true), "\n");
    }

    #[test]
    fn singular_result_renders_bare_object() {
        let req = ApiRequest::default();
        let resp = format_response(&req, &result(vec![json!({"ok": true})], true)).unwrap();
        assert_eq!(&resp.body[..], br#"{"ok":true}"#);
    }

    #[test]
    fn singular_empty_result_renders_null() {
        let req = ApiRequest::default();
        let resp = format_response(&req, &result(vec![], true)).unwrap();
        assert_eq!(&resp.body[..], b"null");
    }

    #[test]
    fn non_singular_result_renders_array() {
        let req = ApiRequest::default();
        let resp = format_response(&req, &result(vec![json!(1), json!(2)], false)).unwrap();
        assert_eq!(&resp.body[..], b"[1,2]");
    }

    #[test]
    fn nulls_are_stripped_only_where_that_was_asked_for() {
        let mut result = result(vec![json!({"a": null, "id": 1, "n": {"b": null}})], false);
        let mut body = |media_type| {
            result.media_type = Some(media_type);
            let resp = format_response(&ApiRequest::default(), &result).unwrap();
            String::from_utf8(resp.body.to_vec()).unwrap()
        };
        let singular = |strip_nulls| MediaType::SingularJson {
            nullable: false,
            strip_nulls,
        };
        for (strip_nulls, row) in [
            (true, r#"{"id":1,"n":{}}"#),
            (false, r#"{"a":null,"id":1,"n":{"b":null}}"#),
        ] {
            assert_eq!(body(singular(strip_nulls)), row);
            let array = body(MediaType::ArrayJson { strip_nulls });
            assert_eq!(array, format!("[{row}]"));
        }
    }
}
