//! What a transform is, and what it does to a request and an answer.
//!
//! Checked against graphql-engine 2.48.1 (`RQL/DDL/Webhook/Transform`,
//! `callWebhook` in `GraphQL/Execute/Action.hs`, and `mkRequest` and
//! `invokeRequest` in `Eventing/HTTP.hs`). What is easy to get wrong:
//!
//! - every template of a request sees the request as it was before any of
//!   them;
//! - the query of a URL's template is dropped: a request has the query that
//!   its own templates make, or else the webhook's;
//! - an answer that is no JSON is a null to its template.

use crate::headers::{is_framing, plain};
use postrust_kriti::{Environment, Template, DEFAULT_LIMIT};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Method, RequestBuilder, StatusCode, Url};
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::fmt;

/// Text that may have a credential in it, and so is not shown.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Hidden(pub(crate) String);

impl fmt::Debug for Hidden {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<given>")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Body {
    Json(Hidden),
    Form(Vec<(String, Hidden)>),
    Remove,
}

impl Body {
    fn form(fields: &[(&str, &str)]) -> Self {
        let field =
            |(name, template): &(&str, &str)| (name.to_string(), Hidden(template.to_string()));
        Body::Form(fields.iter().map(field).collect())
    }

    /// Add a field to the form that `body` is, or make it one.
    fn add(body: &mut Option<Self>, name: String, template: String) {
        let field = (name, Hidden(template));
        match body {
            Some(Body::Form(fields)) => fields.push(field),
            _ => *body = Some(Body::Form(vec![field])),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Query {
    /// Names and values, a name alone among them.
    Parameters(Vec<(Hidden, Option<Hidden>)>),
    Text(Hidden),
}

/// Changes to the request a webhook is sent, an action's handler or that of a
/// trigger: Hasura's `request_transform`, in version 2.
///
/// ```
/// use postrust_webhook_transform::RequestTransform;
///
/// let transform = RequestTransform::new()
///     .method("PUT")
///     .url("{{$base_url}}/users/{{$body.input.id}}")
///     .query("as", "{{$session_variables['x-hasura-user-id']}}")
///     .body(r#"{"name": {{$body.input.name}}}"#)
///     .remove_header("x-internal");
/// ```
///
/// Everything is a [Kriti](https://github.com/hasura/kriti-lang) template. A
/// [`body`](Self::body) is one of a whole JSON value. All the others are text
/// with `{{ }}` in it. They can name
///
/// | | |
/// |---|---|
/// | `$body` | what the webhook would be sent. Of an action: `action`, `input`, `session_variables` and `request_query`. Of an event trigger: `event`, `table`, `trigger`, `id` and so on. Of a cron trigger: `payload`, `name`, `scheduled_time` and so on |
/// | `$base_url` | the webhook's URL as it is configured, with the environment's variables filled in |
/// | `$session_variables` | the session an action was called with, or that of the write an event is about. Null for a cron trigger |
/// | `$query_params` | the query of the webhook's URL, a list of a name and a value each |
/// | `getSessionVariable("x-hasura-user-id")` | one session variable, or an error if there is none |
///
/// Environment variables cannot be used in a template: `{{NAME}}` is a
/// variable of the template's there. Have the webhook's URL or a configured
/// header name one.
///
/// Templates are parsed when the plugin is made.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestTransform {
    pub(crate) method: Option<String>,
    pub(crate) url: Option<Hidden>,
    pub(crate) query: Option<Query>,
    pub(crate) body: Option<Body>,
    pub(crate) add_headers: Vec<(String, Hidden)>,
    pub(crate) remove_headers: Vec<String>,
}

impl RequestTransform {
    /// One that changes nothing yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Send the request with this method, which is no template and is sent as
    /// it is written: `GET` and not `get`.
    pub fn method(mut self, method: impl Into<String>) -> Self {
        self.method = Some(method.into());
        self
    }

    /// Send the request to the URL this template makes. It is used in place of
    /// the webhook's and not added to it, so it starts with `{{$base_url}}` as
    /// a rule.
    ///
    /// **A query in it is not sent**, as in Hasura: that is what
    /// [`query`](Self::query) is for.
    ///
    /// Put what a client sent through `escapeUri`. A template that uses
    /// `$base_url` has to come to a URL at the webhook's own scheme, host and
    /// port, or the call fails: `{{$base_url}}{{$body.input.path}}` would
    /// otherwise let a client lengthen the host's name. One that does not use
    /// it goes wherever it says, as in Hasura.
    pub fn url(mut self, template: impl Into<String>) -> Self {
        self.url = Some(Hidden(template.into()));
        self
    }

    /// Send a query parameter, and none of those in the webhook's URL. Both
    /// the name and the value are templates, and both are encoded. One whose
    /// name or value comes to `null` is left out, which is what
    /// `{{$body.input?.after}}` does without an `after`.
    ///
    /// Takes the place of a [`query_string`](Self::query_string).
    pub fn query(self, name: impl Into<String>, template: impl Into<String>) -> Self {
        self.query_written(name.into(), Some(template.into()))
    }

    pub(crate) fn query_written(mut self, name: String, value: Option<String>) -> Self {
        let parameter = (Hidden(name), value.map(Hidden));
        match &mut self.query {
            Some(Query::Parameters(all)) => all.push(parameter),
            query => *query = Some(Query::Parameters(vec![parameter])),
        }
        self
    }

    /// None of the webhook's own parameters, whether or not others follow.
    pub(crate) fn without_query(mut self) -> Self {
        self.query = Some(Query::Parameters(Vec::new()));
        self
    }

    /// Send the query this template makes, `a=1&b=2`, in place of the one in
    /// the webhook's URL. It is read and encoded again, so a `&` in a value
    /// has to go through `escapeUri`.
    ///
    /// Takes the place of what [`query`](Self::query) was given.
    pub fn query_string(mut self, template: impl Into<String>) -> Self {
        self.query = Some(Query::Text(Hidden(template.into())));
        self
    }

    /// Send the JSON this template makes.
    pub fn body(mut self, template: impl Into<String>) -> Self {
        self.body = Some(Body::Json(Hidden(template.into())));
        self
    }

    /// Send a form with this field, and any others given so, in place of
    /// JSON. The value is a template, and a field whose value comes to `null`
    /// is left out.
    ///
    /// **The `Content-Type` stays `application/json`**, as in Hasura, unless
    /// a [`header`](Self::header) says `application/x-www-form-urlencoded`.
    pub fn form(mut self, name: impl Into<String>, template: impl Into<String>) -> Self {
        Body::add(&mut self.body, name.into(), template.into());
        self
    }

    /// Send no body. The `Content-Type` is still sent unless it is
    /// [removed](Self::remove_header).
    pub fn remove_body(mut self) -> Self {
        self.body = Some(Body::Remove);
        self
    }

    /// Send a header whose value this template makes, in place of any of that
    /// name: a configured one, a client's that an action forwards, or
    /// `Content-Type`.
    pub fn header(mut self, name: impl Into<String>, template: impl Into<String>) -> Self {
        self.add_headers
            .push((name.into(), Hidden(template.into())));
        self
    }

    /// Do not send a header that would have been.
    pub fn remove_header(mut self, name: impl Into<String>) -> Self {
        self.remove_headers.push(name.into());
        self
    }

    /// All of a form at once, which may be none.
    pub(crate) fn whole_form(mut self, fields: &[(&str, &str)]) -> Self {
        self.body = Some(Body::form(fields));
        self
    }
}

/// A change to what a webhook's answer is read as: Hasura's
/// `response_transform`, in version 2.
///
/// ```
/// use postrust_webhook_transform::ResponseTransform;
///
/// let ids = ResponseTransform::new()
///     .body("{{ range _, order := $body.orders }} {{ order.id }} {{ end }}");
/// ```
///
/// The template can name
///
/// | | |
/// |---|---|
/// | `$body` | what the webhook answered, or null if that is no JSON |
/// | `$response.status` | the HTTP status it answered with |
/// | `$session_variables` | as for a [`RequestTransform`] |
/// | `$request` | what was sent, if there is a [`RequestTransform`]: `$request.body.body` is the body, `$request.body.base_url` the webhook's URL. Null without one |
/// | `getSessionVariable("x-hasura-user-id")` | one session variable, or an error if there is none |
///
/// **For an action it is evaluated whatever the status is.** What it makes of
/// an answer with a 4xx has to have the `message` that refusal is told with, so
/// a template of a handler that refuses anything looks at `$response.status`
/// first.
///
/// **For a trigger it is evaluated for a 2xx alone**, and what it makes goes in
/// the log of the attempt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResponseTransform {
    pub(crate) body: Option<Body>,
}

impl ResponseTransform {
    /// One that changes nothing yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Read the answer as the JSON this template makes.
    pub fn body(mut self, template: impl Into<String>) -> Self {
        self.body = Some(Body::Json(Hidden(template.into())));
        self
    }

    /// Read it as the text of a form. Of no use, but Hasura's metadata can
    /// have it.
    pub(crate) fn whole_form(mut self, fields: &[(&str, &str)]) -> Self {
        self.body = Some(Body::form(fields));
        self
    }

    /// Read it as null.
    pub(crate) fn remove_body(mut self) -> Self {
        self.body = Some(Body::Remove);
        self
    }
}

/// Why a transform cannot be used. Found when it is compiled.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Invalid {
    /// A template that is not one.
    #[error("{part} is not a usable template: {error}")]
    Template {
        /// Which template, by its key in Hasura's metadata.
        part: String,
        /// What is wrong with it, and where in it.
        error: postrust_kriti::Error,
    },
    /// A header that cannot be added or removed.
    #[error("request_transform: header {header:?} is not usable: {reason}")]
    Header {
        /// The header's name.
        header: String,
        /// What is wrong with it.
        reason: &'static str,
    },
    /// A method that cannot be sent.
    #[error("request_transform: {0:?} is not a usable method")]
    Method(String),
}

fn parsed(
    part: String,
    template: Result<Template, postrust_kriti::Error>,
) -> Result<Template, Invalid> {
    template.map_err(|error| Invalid::Template { part, error })
}

/// A [`RequestTransform`], checked.
pub struct Request {
    method: Method,
    url: Option<Template>,
    query: Option<QueryOf>,
    body: Option<BodyOf>,
    add: Vec<(HeaderName, Template)>,
    remove: Vec<HeaderName>,
}

enum QueryOf {
    Parameters(Vec<(Template, Option<Template>)>),
    Text(Template),
}

enum BodyOf {
    Json(Template),
    Form(Vec<(String, Template)>),
    Remove,
}

/// A [`ResponseTransform`], checked.
pub struct Response {
    body: Option<BodyOf>,
}

/// What is sent.
pub struct Outgoing<'p> {
    /// The method.
    pub method: Method,
    /// Where to.
    pub url: Url,
    /// All the headers but those the HTTP client puts in itself.
    pub headers: HeaderMap,
    /// The body.
    pub body: Sent<'p>,
}

/// The body of a request.
pub enum Sent<'p> {
    /// JSON.
    Json(Cow<'p, Value>),
    /// `application/x-www-form-urlencoded`, encoded.
    Form(String),
    /// None at all.
    Nothing,
}

impl<'p> Outgoing<'p> {
    /// `call` as it is where nothing transforms it: a POST of its payload to
    /// its URL.
    pub fn untransformed(call: &Call<'p>, headers: HeaderMap) -> Self {
        Outgoing {
            method: Method::POST,
            url: call.url.clone(),
            headers,
            body: Sent::Json(Cow::Borrowed(call.payload)),
        }
    }

    /// The same for `client` to send. The headers go into it and are gone from
    /// here. The rest is left for [`Response::apply`].
    pub fn take_request(&mut self, client: &Client) -> RequestBuilder {
        let request = client
            .request(self.method.clone(), self.url.clone())
            .headers(std::mem::take(&mut self.headers));
        match &self.body {
            Sent::Json(body) => request.body(body.to_string()),
            Sent::Form(body) => request.body(body.clone()),
            Sent::Nothing => request,
        }
    }
}

/// One call, as it is before any transform.
#[derive(Clone, Copy)]
pub struct Call<'c> {
    /// The webhook's URL as it is configured, for the templates that name it.
    /// It is given to them as it was written, and not as `url` writes it.
    pub base_url: &'c str,
    /// The same, parsed.
    pub url: &'c Url,
    /// What it is sent.
    pub payload: &'c Value,
    /// The `$session_variables`, or a null.
    pub session: &'c Value,
}

impl<'c> Call<'c> {
    fn environment(&self) -> Environment<'c> {
        let session = self.session;
        Environment::new()
            .variable("$session_variables", session)
            .function("getSessionVariable", move |name| match name {
                Value::Null => Ok(Value::Null),
                Value::String(name) => session
                    .as_object()
                    .and_then(|all| all.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)))
                    .map(|(_, value)| value.clone())
                    // Not which, since the name may be out of the data.
                    .ok_or_else(|| "there is no such session variable".to_string()),
                _ => Err("the name of a session variable is a string".to_string()),
            })
    }
}

/// What is wrong, and with which part.
type Fault = String;

/// Why a transform came to nothing: which template, where in it, and what is
/// wrong. It has no value in it, so it can be logged.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Failure(String);

fn evaluate(part: &str, template: &Template, environment: &Environment) -> Result<Value, Fault> {
    let value = template.evaluate(environment);
    value.map_err(|e| format!("{part}: {e}"))
}

/// A template between quotes comes to text, unless it closes them itself.
fn evaluate_text(
    part: &str,
    template: &Template,
    environment: &Environment,
) -> Result<String, Fault> {
    match evaluate(part, template, environment)? {
        Value::String(text) => Ok(text),
        Value::Bool(value) => Ok(value.to_string()),
        _ => Err(format!("{part}: it did not come to text")),
    }
}

impl BodyOf {
    fn compile(body: Option<&Body>, transform: &str) -> Result<Option<Self>, Invalid> {
        Ok(match body {
            None => None,
            Some(Body::Remove) => Some(BodyOf::Remove),
            Some(Body::Json(template)) => {
                let part = format!("{transform}.body");
                let template = parsed(part, Template::parse(&template.0))?;
                Some(BodyOf::Json(template))
            }
            Some(Body::Form(fields)) => {
                let fields = fields.iter().map(|(name, template)| {
                    let part = format!("{transform}.body.form_template.{name}");
                    let template = parsed(part, Template::parse_text(&template.0))?;
                    Ok((name.clone(), template))
                });
                Some(BodyOf::Form(fields.collect::<Result<_, _>>()?))
            }
        })
    }

    fn mentions(&self, variable: &str) -> bool {
        match self {
            BodyOf::Json(template) => template.mentions(variable),
            BodyOf::Form(fields) => fields.iter().any(|(_, field)| field.mentions(variable)),
            BodyOf::Remove => false,
        }
    }

    fn evaluate(&self, environment: &Environment) -> Result<Sent<'static>, Fault> {
        Ok(match self {
            BodyOf::Json(template) => {
                Sent::Json(Cow::Owned(evaluate("body", template, environment)?))
            }
            BodyOf::Form(fields) => {
                let mut pairs = Vec::new();
                for (name, template) in fields {
                    let part = format!("body.form_template.{name}");
                    let value = evaluate_text(&part, template, environment)?;
                    if value != "null" {
                        pairs.push((name.clone().into_bytes(), Some(value.into_bytes())));
                    }
                }
                Sent::Form(write_query(&pairs))
            }
            BodyOf::Remove => Sent::Nothing,
        })
    }
}

impl Request {
    /// Check `transform` and parse its templates.
    pub fn compile(transform: &RequestTransform) -> Result<Self, Invalid> {
        let text = |part: &str, text: &Hidden| {
            let part = format!("request_transform.{part}");
            parsed(part, Template::parse_text(&text.0))
        };
        let method = match transform.method.as_deref() {
            None => Method::POST,
            // A tunnel, which this client would not speak HTTP into.
            Some(method) => Method::from_bytes(method.as_bytes())
                .ok()
                .filter(|method| *method != Method::CONNECT)
                .ok_or_else(|| Invalid::Method(method.to_string()))?,
        };
        let query = match &transform.query {
            None => None,
            Some(Query::Text(template)) => Some(QueryOf::Text(text("query_params", template)?)),
            Some(Query::Parameters(all)) => {
                let all = all.iter().map(|(name, value)| {
                    let value = value.as_ref().map(|value| text("query_params", value));
                    Ok((text("query_params", name)?, value.transpose()?))
                });
                Some(QueryOf::Parameters(all.collect::<Result<_, _>>()?))
            }
        };

        let refused = |header: &str, reason: &'static str| Invalid::Header {
            header: header.to_string(),
            reason,
        };
        let header = |name: &str| {
            HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| refused(name, "it is not a valid header name"))
        };
        let mut add: Vec<(HeaderName, Template)> = Vec::new();
        for (name, value) in &transform.add_headers {
            let parsed = header(name)?;
            if is_framing(parsed.as_str()) {
                return Err(refused(name, "it is set by the server itself"));
            }
            let same = |other: &HeaderName| plain(other.as_str()) == plain(name);
            if add.iter().any(|(other, _)| same(other)) {
                return Err(refused(name, "it is given twice"));
            }
            let part = format!("request_headers.add_headers.{name}");
            add.push((parsed, text(&part, value)?));
        }
        Ok(Request {
            method,
            url: transform
                .url
                .as_ref()
                .map(|url| text("url", url))
                .transpose()?,
            query,
            body: BodyOf::compile(transform.body.as_ref(), "request_transform")?,
            add,
            remove: transform
                .remove_headers
                .iter()
                .map(|name| header(name))
                .collect::<Result<_, _>>()?,
        })
    }

    /// Whether `variable` is anywhere in the template of the URL.
    pub fn url_mentions(&self, variable: &str) -> bool {
        self.url.as_ref().is_some_and(|url| url.mentions(variable))
    }

    /// Whether a header that would be sent still is.
    pub fn keeps(&self, name: &HeaderName) -> bool {
        let same = |(other, _): &(HeaderName, _)| plain(other.as_str()) == plain(name.as_str());
        !self.remove.contains(name) && !self.add.iter().any(same)
    }

    /// The request that is sent in place of `call` with `headers`.
    pub fn apply<'p>(&self, call: &Call<'p>, headers: HeaderMap) -> Result<Outgoing<'p>, Failure> {
        self.make(call, headers).map_err(Failure)
    }

    fn make<'p>(&self, call: &Call<'p>, mut headers: HeaderMap) -> Result<Outgoing<'p>, Fault> {
        // Read and written again even if nothing changes it, as Hasura does.
        let own_query = read_query(call.url.query().unwrap_or_default());
        let environment = call
            .environment()
            .variable("$body", call.payload)
            .variable("$base_url", call.base_url)
            .variable("$query_params", query_as_json(&own_query));

        let mut url = match &self.url {
            None => call.url.clone(),
            Some(template) => match evaluate("url", template, &environment)? {
                Value::String(text) => {
                    let url = address(&text).map_err(|e| format!("url: {e}"))?;
                    // A template made of the webhook's URL is meant for the
                    // webhook. Stricter than Hasura: there
                    // `{{$base_url}}{{$body.input.path}}` has a client lengthen
                    // the host's name, and be sent the configured headers.
                    if template.mentions("$base_url") && url.origin() != call.url.origin() {
                        return Err("url: it uses $base_url and is not at the webhook's \
                                    host and port"
                            .to_string());
                    }
                    url
                }
                _ => return Err("url: it did not come to text".to_string()),
            },
        };
        let query = match &self.query {
            None => own_query,
            Some(QueryOf::Text(template)) => {
                read_query(&evaluate_text("query_params", template, &environment)?)
            }
            Some(QueryOf::Parameters(all)) => {
                let mut query = Vec::new();
                for (name, value) in all {
                    let name = evaluate_text("query_params", name, &environment)?;
                    let value = match value {
                        None => None,
                        Some(value) => Some(evaluate_text("query_params", value, &environment)?),
                    };
                    if name != "null" && value.as_deref() != Some("null") {
                        query.push((name.into_bytes(), value.map(String::into_bytes)));
                    }
                }
                query
            }
        };
        url.set_query((!query.is_empty()).then(|| write_query(&query)).as_deref());

        for name in &self.remove {
            headers.remove(name);
        }
        for (name, template) in &self.add {
            let part = format!("request_headers.add_headers.{name}");
            let value = evaluate_text(&part, template, &environment)?;
            // A line end in it, say. Bytes, since `from_str` takes ASCII alone.
            let mut value = HeaderValue::from_bytes(value.as_bytes())
                .map_err(|_| format!("{part}: it is not a valid header value"))?;
            // Kept out of any `Debug` output further down.
            value.set_sensitive(true);
            let replaced: Vec<HeaderName> = headers
                .keys()
                .filter(|other| plain(other.as_str()) == plain(name.as_str()))
                .cloned()
                .collect();
            for other in replaced {
                headers.remove(other);
            }
            headers.insert(name, value);
        }

        let body = match &self.body {
            None => Sent::Json(Cow::Borrowed(call.payload)),
            Some(body) => body.evaluate(&environment)?,
        };
        Ok(Outgoing {
            method: self.method.clone(),
            url,
            headers,
            body,
        })
    }
}

impl Response {
    /// Check `transform` and parse its template.
    pub fn compile(transform: &ResponseTransform) -> Result<Self, Invalid> {
        let body = BodyOf::compile(transform.body.as_ref(), "response_transform")?;
        Ok(Response { body })
    }

    /// What `answer` is read as. `sent` is the request, where it was
    /// transformed, and `max_bytes` what an answer may be long.
    pub fn apply(
        &self,
        call: &Call<'_>,
        sent: Option<&Outgoing<'_>>,
        status: StatusCode,
        answer: Value,
        max_bytes: usize,
    ) -> Result<Value, Failure> {
        let Some(body) = &self.body else {
            return Ok(answer);
        };
        let mut environment = call
            .environment()
            .variable("$body", answer)
            .variable("$response", json!({"status": status.as_u16()}))
            // Room to go through an answer of any size that is let in.
            .limit(DEFAULT_LIMIT.saturating_add(max_bytes.saturating_mul(8)));
        if body.mentions("$request") {
            environment = environment.variable("$request", request_as_json(call, sent));
        }
        let made = body.evaluate(&environment).map_err(Failure)?;
        Ok(match made {
            Sent::Json(value) => value.into_owned(),
            Sent::Form(text) => Value::String(text),
            Sent::Nothing => Value::Null,
        })
    }
}

/// The request as Hasura has it for the template of an answer, which is what
/// the templates of a request see, once for each part of it.
fn request_as_json(call: &Call<'_>, sent: Option<&Outgoing<'_>>) -> Value {
    let Some(sent) = sent else {
        return Value::Null;
    };
    let body = match &sent.body {
        Sent::Json(body) => body.as_ref().clone(),
        // A form is no JSON, and nothing is none either.
        Sent::Form(_) | Sent::Nothing => Value::Null,
    };
    let seen = json!({
        "body": body,
        "session_variables": call.session,
        "base_url": call.base_url,
        "query_params": query_as_json(&read_query(sent.url.query().unwrap_or_default())),
    });
    let parts = ["method", "url", "body", "query_params", "request_headers"];
    let parts = parts.map(|part| (part.to_string(), seen.clone()));
    Value::Object(Map::from_iter(parts))
}

/// The URL that a template came to, if the request can go there just as it
/// says. The error does not repeat it.
///
/// Hasura takes what RFC 3986 calls a URI and so does this: `Url` alone would
/// mend a good deal more, and one that was mended is not where the template
/// said. It may be any host, as in Hasura.
fn address(text: &str) -> Result<Url, &'static str> {
    let bytes = text.as_bytes();
    let is_legal = bytes.iter().enumerate().all(|(at, byte)| match byte {
        b'%' => bytes
            .get(at + 1..at + 3)
            .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit)),
        byte => byte.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&'()*+,;=".contains(byte),
    });
    if !is_legal {
        return Err("it has a character that a URL cannot have (`escapeUri` encodes them)");
    }
    let mut url = Url::parse(text).map_err(|_| "it is not a valid URL")?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("the scheme is not http or https");
    }
    let rest = text.split_once("://").map(|(_, rest)| rest);
    let rest = rest.ok_or("it is not a valid URL")?;
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    let rest = rest.get(..end).unwrap_or_default();
    let slash = rest.find('/').unwrap_or(rest.len());
    let (host, path) = rest.split_at_checked(slash).unwrap_or((rest, ""));
    // Hasura takes it for a part of the host's name, and finds no such host.
    // Here it would be a credential, and what is after it the host.
    if host.contains('@') {
        return Err("it has an \"@\" before its path");
    }
    // `..` was resolved, which is not what Hasura sends and not where
    // whoever wrote the template thought it could go.
    if url.path() != path && !(path.is_empty() && url.path() == "/") {
        return Err("it has a \".\" or \"..\" in its path");
    }
    url.set_fragment(None);
    Ok(url)
}

/// A name, and a value if there is a `=`.
type Parameter = (Vec<u8>, Option<Vec<u8>>);

/// `http-types`' `parseQuery`: `;` separates too, and `+` is a space.
fn read_query(query: &str) -> Vec<Parameter> {
    let query = query.strip_prefix('?').unwrap_or(query);
    let mut all: Vec<&str> = query.split(['&', ';']).collect();
    if all.last().is_some_and(|last| last.is_empty()) {
        all.pop();
    }
    all.into_iter()
        .map(|parameter| match parameter.split_once('=') {
            Some((name, value)) => (decode(name), Some(decode(value))),
            None => (decode(parameter), None),
        })
        .collect()
}

fn decode(text: &str) -> Vec<u8> {
    let hex = |digit: &u8| char::from(*digit).to_digit(16);
    let mut rest = text.as_bytes();
    let mut decoded = Vec::with_capacity(rest.len());
    while let [first, after @ ..] = rest {
        rest = after;
        decoded.push(match (first, after) {
            (b'+', _) => b' ',
            (b'%', [high, low, after @ ..]) => match (hex(high), hex(low)) {
                (Some(high), Some(low)) => {
                    rest = after;
                    (high * 16 + low) as u8
                }
                // Left as it is.
                _ => b'%',
            },
            _ => *first,
        });
    }
    decoded
}

/// `renderQuery`, and what a form has too: all but the unreserved characters
/// are encoded, a space as `%20`.
fn write_query(query: &[Parameter]) -> String {
    fn encode(bytes: &[u8], out: &mut String) {
        for byte in bytes {
            match byte.is_ascii_alphanumeric() || b"-_.~".contains(byte) {
                true => out.push(char::from(*byte)),
                false => out.push_str(&format!("%{byte:02X}")),
            }
        }
    }
    let mut out = String::new();
    for (at, (name, value)) in query.iter().enumerate() {
        if at > 0 {
            out.push('&');
        }
        encode(name, &mut out);
        if let Some(value) = value {
            out.push('=');
            encode(value, &mut out);
        }
    }
    out
}

fn query_as_json(query: &[Parameter]) -> Value {
    let text = |bytes: &Vec<u8>| String::from_utf8_lossy(bytes).into_owned();
    let pair = |(name, value): &Parameter| json!([text(name), value.as_ref().map(text)]);
    Value::Array(query.iter().map(pair).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    const BASE: &str = "https://api.example.com/v1?own=1&a+b";

    fn payload() -> Value {
        json!({
            "action": {"name": "make"},
            "input": {"id": 7, "name": "Ada & é", "secret": "hunter2", "up": "../admin"},
            "session_variables": {"x-hasura-role": "user", "x-hasura-user-id": "42"},
            "request_query": "{ make }",
        })
    }

    /// What is sent, as `METHOD url`, headers, and the body.
    fn sent(transform: RequestTransform) -> Result<(String, Vec<String>, Value), Failure> {
        let (payload, url) = (payload(), Url::parse(BASE).unwrap());
        let call = Call {
            base_url: BASE,
            url: &url,
            payload: &payload,
            session: &payload["session_variables"],
        };
        let headers = [
            ("content-type", "application/json"),
            ("user-agent", "us"),
            ("x-tag", "1"),
            ("x_key", "theirs"),
        ];
        let headers = headers
            .iter()
            .map(|(name, value)| (name.parse().unwrap(), value.parse().unwrap()))
            .collect();
        let sent = Request::compile(&transform)
            .unwrap()
            .apply(&call, headers)?;
        let mut headers: Vec<String> = sent
            .headers
            .iter()
            .map(|(name, value)| format!("{name}: {}", String::from_utf8_lossy(value.as_bytes())))
            .collect();
        headers.sort();
        let body = match sent.body {
            Sent::Json(body) => body.into_owned(),
            Sent::Form(form) => json!({ "form": form }),
            Sent::Nothing => json!("nothing"),
        };
        Ok((format!("{} {}", sent.method, sent.url), headers, body))
    }

    fn line(transform: RequestTransform) -> String {
        sent(transform).unwrap().0
    }

    fn fails(transform: RequestTransform) -> String {
        let failure = sent(transform).map(|sent| sent.0).unwrap_err();
        let detail = failure.to_string();
        assert!(!detail.contains("hunter2"), "{detail}");
        detail
    }

    #[test]
    fn nothing_given_changes_nothing() {
        let (line, headers, body) = sent(RequestTransform::new()).unwrap();
        // But for how the query is written.
        assert_eq!(line, "POST https://api.example.com/v1?own=1&a%20b");
        assert_eq!(headers.len(), 4);
        assert_eq!(body, payload());
    }

    #[test]
    fn a_method_is_sent_as_it_is_written() {
        assert!(line(RequestTransform::new().method("PATCH")).starts_with("PATCH "));
        for method in ["", "A B", "CONNECT"] {
            let refused = Request::compile(&RequestTransform::new().method(method));
            assert!(refused.is_err(), "{method:?}");
        }
    }

    #[test]
    fn a_url_takes_the_place_of_the_handlers_and_keeps_its_query() {
        let url = |template: &str| line(RequestTransform::new().url(template));
        assert_eq!(
            url(
                "https://other.example.com:8443/{{$body.input.id}}/{{escapeUri($body.input.name)}}"
            ),
            "POST https://other.example.com:8443/7/Ada%20%26%20%C3%A9?own=1&a%20b"
        );
        // Its own query is dropped.
        assert_eq!(url("http://a?b=1#c"), "POST http://a/?own=1&a%20b");
        assert_eq!(
            url("https://{{getSessionVariable(\"X-Hasura-User-Id\")}}.example.com"),
            "POST https://42.example.com/?own=1&a%20b"
        );
    }

    #[test]
    fn a_url_the_request_could_not_go_to_as_it_is_fails() {
        for (template, reason) in [
            ("{{$body.input.secret}}", "not a valid URL"),
            ("https://a/{{$body.input.name}}", "escapeUri"),
            ("https://a/%zz", "escapeUri"),
            ("https:\\\\a", "escapeUri"),
            ("ftp://a/", "scheme"),
            ("https:/a/b", "not a valid URL"),
            ("https:a", "not a valid URL"),
            ("https://", "not a valid URL"),
            // Where a client could send a request elsewhere.
            ("https://a@b/", "\"@\""),
            ("https://a:hunter2@b", "\"@\""),
            ("https://a/users/{{$body.input.up}}", "\"..\""),
            ("https://a/users/%2e%2e/admin", "\"..\""),
            ("https://a/./b", "\"..\""),
            ("https://a/{{$body.input.nope}}", "has no \"nope\""),
            // Made of the handler's URL, and not at the handler.
            ("https://evil/{{escapeUri($base_url)}}", "$base_url"),
            ("a\" == \"a", "did not come to text"),
        ] {
            let detail = fails(RequestTransform::new().url(template));
            assert!(detail.starts_with("url: "), "{detail}");
            assert!(detail.contains(reason), "{template}: {detail}");
        }
    }

    #[test]
    fn a_query_is_encoded_and_a_null_left_out() {
        let new = RequestTransform::new;
        for (transform, query) in [
            (
                new().query("n", "{{$body.input.name}}"),
                "?n=Ada%20%26%20%C3%A9",
            ),
            (
                new()
                    .query("{{$body.action.name}}[]", "1")
                    .query("no", "{{$body.input?.nope}}")
                    .query("{{null}}", "1")
                    .query_written("flag".to_string(), None),
                "?make%5B%5D=1&flag",
            ),
            (new().query("no", "{{null}}"), ""),
            (new().without_query(), ""),
            (new().query_string(""), ""),
            (
                new().query_string("?a=1+2;b=%26&c&d=%zz&e={{$query_params[0][1]}}&"),
                "?a=1%202&b=%26&c&d=%25zz&e=1",
            ),
            (new().query("a", "1").query_string("b=2"), "?b=2"),
            (new().query_string("b=2").query("a", "1"), "?a=1"),
        ] {
            let expected = format!("POST https://api.example.com/v1{query}");
            assert_eq!(line(transform), expected);
        }
    }

    #[test]
    fn a_body_is_json_a_form_or_nothing() {
        let body = |transform| sent(transform).unwrap().2;
        let new = RequestTransform::new;
        assert_eq!(
            body(new().body("{\"id\": {{$body.input.id}}, \"at\": \"{{$base_url}}\"}")),
            json!({"id": 7, "at": BASE})
        );
        assert_eq!(body(new().remove_body()), json!("nothing"));
        assert_eq!(
            body(
                new()
                    .form("na me", "{{$body.input.name}}")
                    .form("no", "{{$body.input?.no}}")
                    .form("id", "{{$body.input.id}}")
            ),
            json!({"form": "na%20me=Ada%20%26%20%C3%A9&id=7"})
        );
        assert_eq!(body(new().form("a", "1").body("2")), json!(2));
        let detail = fails(new().body("{{ $body.input.secret.x }}"));
        assert!(detail.starts_with("body: line 1, column 23: "), "{detail}");
    }

    #[test]
    fn a_header_is_replaced_or_removed() {
        let headers = |transform| sent(transform).unwrap().1;
        assert_eq!(
            headers(
                RequestTransform::new()
                    .header("Content-Type", "text/{{$body.action.name}}")
                    // One name to many a server, as with a configured one.
                    .header("X-Key", "é{{$session_variables['x-hasura-user-id']}}")
                    .remove_header("USER-AGENT")
                    .remove_header("x-not-there")
            ),
            ["content-type: text/make", "x-key: é42", "x-tag: 1"]
        );
        let detail = fails(RequestTransform::new().header("x-a", "{{\"a\\nhunter2\"}}"));
        assert!(
            detail.contains("add_headers.x-a: it is not a valid"),
            "{detail}"
        );
        for transform in [
            RequestTransform::new().header("Content-Length", "1"),
            RequestTransform::new().header("transfer-encoding", "chunked"),
            RequestTransform::new().header("connection", "x-key"),
            RequestTransform::new().header("a b", "1"),
            RequestTransform::new()
                .header("x-a", "1")
                .header("X_A", "1"),
            RequestTransform::new().remove_header("a b"),
        ] {
            let refused = Request::compile(&transform).err().unwrap();
            assert!(matches!(refused, Invalid::Header { .. }), "{refused}");
        }
    }

    #[test]
    fn a_bad_template_is_found_when_it_is_compiled() {
        let new = RequestTransform::new;
        for (transform, message) in [
            (
                new().url("a{{ }}"),
                "request_transform.url is not a usable template: line 1, column 5",
            ),
            (new().query("a", "{{"), "request_transform.query_params"),
            (new().query("{{", "a"), "request_transform.query_params"),
            (new().query_string("{{"), "request_transform.query_params"),
            (
                new().body("{\n]"),
                "request_transform.body is not a usable template: line 2, column 1",
            ),
            (
                new().form("f", "{{"),
                "request_transform.body.form_template.f",
            ),
            (
                new().header("x-a", "hunter2{{"),
                "request_transform.request_headers.add_headers.x-a",
            ),
        ] {
            assert!(!format!("{transform:?}").contains("hunter2"));
            let refused = Request::compile(&transform).err().unwrap().to_string();
            assert!(refused.contains(message), "{refused}");
            assert!(!refused.contains("hunter2"), "{refused}");
        }
        let refused = Response::compile(&ResponseTransform::new().body("nope {{"));
        let refused = refused.err().unwrap().to_string();
        assert!(refused.contains("response_transform.body"), "{refused}");
    }

    #[test]
    fn an_answers_template_sees_the_status_and_the_request() {
        let (payload, url) = (payload(), Url::parse(BASE).unwrap());
        let call = Call {
            base_url: BASE,
            url: &url,
            payload: &payload,
            session: &payload["session_variables"],
        };
        let request = RequestTransform::new().body("[1]").query("q", "2");
        let request = Request::compile(&request).unwrap();
        let sent = request.apply(&call, HeaderMap::new()).unwrap();
        let read = |transform: ResponseTransform, sent| {
            let transform = Response::compile(&transform).unwrap();
            transform.apply(&call, sent, StatusCode::IM_A_TEAPOT, json!({"a": 1}), 100)
        };
        let body = |template: &str| ResponseTransform::new().body(template);
        assert_eq!(
            read(
                body(
                    "[{{$body.a}}, {{$response.status}}, {{getSessionVariable(\"x-hasura-role\")}},
                      {{$request.body.body}}, {{$request.url.base_url}},
                      {{$request.method.query_params}}]"
                ),
                Some(&sent)
            )
            .unwrap(),
            json!([1, 418, "user", [1], BASE, [["q", "2"]]])
        );
        assert_eq!(read(body("$request"), None).unwrap(), json!(null));
        assert_eq!(
            read(ResponseTransform::new(), None).unwrap(),
            json!({"a": 1})
        );
        assert_eq!(
            read(ResponseTransform::new().remove_body(), None).unwrap(),
            json!(null)
        );
        let form = ResponseTransform::new().whole_form(&[("a", "{{$body.a}}")]);
        assert_eq!(read(form, None).unwrap(), json!("a=1"));
        let failure = read(body("$body.b"), None).unwrap_err();
        assert_eq!(
            failure.to_string(),
            "body: line 1, column 7: the object has no \"b\""
        );
    }
}
