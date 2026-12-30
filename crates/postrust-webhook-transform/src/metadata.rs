//! Transforms as Hasura writes them, and what it takes to read an entry of its
//! metadata without passing over a key.
//!
//! Versions 1 and 2 are read. In version 1, which is one without a `version`,
//! a body's template is in place of an object.

use crate::transform::{Body, Query};
use crate::{RequestTransform, ResponseTransform};
use serde::{de, ser, Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{json, Map, Value};

/// What is wrong with a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flaw {
    /// It, or what it says, is not known here.
    Unsupported,
    /// It does not hold what Hasura puts there, or is not there.
    Malformed,
}

impl Flaw {
    /// To go after the key.
    pub fn as_str(self) -> &'static str {
        match self {
            Flaw::Unsupported => "is not supported",
            Flaw::Malformed => "is missing or malformed",
        }
    }
}

/// A key, from its entry down, and what is wrong with it. Never its value,
/// which may be a credential.
pub type Refusal = (String, Flaw);

/// An object of the document.
pub type Object = Map<String, Value>;

/// Read a `request_transform`. `within` is what goes before a key in a
/// refusal, `request_transform.` say.
pub fn request_transform(of: &Object, within: &str) -> Result<RequestTransform, Refusal> {
    let known = [
        "version",
        "template_engine",
        "method",
        "url",
        "query_params",
        "body",
        "content_type",
        "request_headers",
    ];
    only(of, within, &known)?;
    text(of, within, "content_type")?;
    let mut transform = RequestTransform::new();
    if let Some(method) = text(of, within, "method")? {
        transform = transform.method(method);
    }
    if let Some(url) = text(of, within, "url")? {
        transform = transform.url(url);
    }
    match given(of, "query_params") {
        None => {}
        Some(Value::String(template)) => transform = transform.query_string(template),
        Some(Value::Object(all)) => {
            // One with nothing in it takes the handler's away all the same.
            transform = transform.without_query();
            for (name, value) in all {
                let value = match value {
                    Value::Null => None,
                    Value::String(value) => Some(value.clone()),
                    _ => return Err(malformed(&format!("{within}query_params"))),
                };
                transform = transform.query_written(name.clone(), value);
            }
        }
        Some(_) => return Err(malformed(&format!("{within}query_params"))),
    }
    transform = match body(of, within)? {
        None => transform,
        Some(BodyIs::Remove) => transform.remove_body(),
        Some(BodyIs::Template(template)) => transform.body(template),
        Some(BodyIs::Form(fields)) => transform.whole_form(&fields),
    };
    if let Some(headers) = object(of, within, "request_headers")? {
        let within = &format!("{within}request_headers.");
        only(headers, within, &["add_headers", "remove_headers"])?;
        for (name, value) in texts(headers, within, "add_headers")?.unwrap_or_default() {
            transform = transform.header(name, value);
        }
        for name in list(headers, within, "remove_headers")? {
            let name = name.as_str();
            let name = name.ok_or_else(|| malformed(&format!("{within}remove_headers")))?;
            transform = transform.remove_header(name);
        }
    }
    Ok(transform)
}

/// Whether a `request_transform` has a `content_type` that says something. It
/// has no effect in Hasura 2.48.1, which sends `application/json` unless
/// `request_headers` says otherwise, nor here.
pub fn has_idle_content_type(of: &Object) -> bool {
    given(of, "content_type").is_some_and(|is| is != "application/json")
}

/// Read a `response_transform`. As [`request_transform`].
pub fn response_transform(of: &Object, within: &str) -> Result<ResponseTransform, Refusal> {
    only(of, within, &["version", "template_engine", "body"])?;
    let transform = ResponseTransform::new();
    Ok(match body(of, within)? {
        None => transform,
        Some(BodyIs::Remove) => transform.remove_body(),
        Some(BodyIs::Template(template)) => transform.body(template),
        Some(BodyIs::Form(fields)) => transform.whole_form(&fields),
    })
}

/// The `version` of a transform, once it is seen to be of the one template
/// engine there is.
fn version(transform: &Object, within: &str) -> Result<u64, Refusal> {
    match text(transform, within, "template_engine")? {
        None | Some("Kriti") => {}
        Some(_) => return Err((format!("{within}template_engine"), Flaw::Unsupported)),
    }
    match given(transform, "version") {
        None => Ok(1),
        Some(version) => version
            .as_u64()
            .filter(|version| matches!(version, 1 | 2))
            .ok_or_else(|| malformed(&format!("{within}version"))),
    }
}

/// What a transform makes of a body.
enum BodyIs<'t> {
    Template(&'t str),
    Form(Vec<(&'t str, &'t str)>),
    Remove,
}

/// The `body` of a transform. In version 1 it is the template of a JSON value,
/// and in version 2 an object that says what to do.
fn body<'t>(transform: &'t Object, within: &str) -> Result<Option<BodyIs<'t>>, Refusal> {
    if version(transform, within)? == 1 {
        return Ok(text(transform, within, "body")?.map(BodyIs::Template));
    }
    let Some(body) = object(transform, within, "body")? else {
        return Ok(None);
    };
    let within = &format!("{within}body.");
    only(body, within, &["action", "template", "form_template"])?;
    Ok(Some(match needed(body, within, "action")? {
        "remove" => BodyIs::Remove,
        "transform" => BodyIs::Template(needed(body, within, "template")?),
        "x_www_form_urlencoded" => {
            let key = "form_template";
            let fields = texts(body, within, key)?;
            BodyIs::Form(fields.ok_or_else(|| malformed(&format!("{within}{key}")))?)
        }
        _ => return Err((format!("{within}action"), Flaw::Unsupported)),
    }))
}

/// An object whose every value is text.
fn texts<'t>(
    of: &'t Object,
    within: &str,
    key: &str,
) -> Result<Option<Vec<(&'t str, &'t str)>>, Refusal> {
    let Some(all) = object(of, within, key)? else {
        return Ok(None);
    };
    let text = |(name, value): (&'t String, &'t Value)| Some((name.as_str(), value.as_str()?));
    let all: Option<_> = all.iter().map(text).collect();
    all.map(Some)
        .ok_or_else(|| malformed(&format!("{within}{key}")))
}

// ---------------------------------------------------------------------------
// Reading any entry.
// ---------------------------------------------------------------------------

/// The refusal of a key that does not hold what it should.
pub fn malformed(key: &str) -> Refusal {
    (key.to_string(), Flaw::Malformed)
}

/// A key of `of` that is not `known`. A null is how an export may write a
/// setting that was never given.
pub fn unknown<'a>(of: &'a Object, known: &[&str]) -> Option<&'a str> {
    of.iter()
        .find(|(key, value)| !value.is_null() && !known.contains(&key.as_str()))
        .map(|(key, _)| key.as_str())
}

/// Refuse a key that is not `known`.
pub fn only(of: &Object, within: &str, known: &[&str]) -> Result<(), Refusal> {
    match unknown(of, known) {
        Some(key) => Err((format!("{within}{key}"), Flaw::Unsupported)),
        None => Ok(()),
    }
}

/// What is under `key`, unless it is null.
pub fn given<'a>(of: &'a Object, key: &str) -> Option<&'a Value> {
    of.get(key).filter(|value| !value.is_null())
}

/// The text under `key`, if there is anything.
pub fn text<'a>(of: &'a Object, within: &str, key: &str) -> Result<Option<&'a str>, Refusal> {
    match given(of, key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(malformed(&format!("{within}{key}"))),
    }
}

/// The text under `key`, which has to be there.
pub fn needed<'a>(of: &'a Object, within: &str, key: &str) -> Result<&'a str, Refusal> {
    text(of, within, key)?.ok_or_else(|| malformed(&format!("{within}{key}")))
}

/// The object under `key`, if there is anything.
pub fn object<'a>(of: &'a Object, within: &str, key: &str) -> Result<Option<&'a Object>, Refusal> {
    match given(of, key) {
        None => Ok(None),
        Some(Value::Object(map)) => Ok(Some(map)),
        Some(_) => Err(malformed(&format!("{within}{key}"))),
    }
}

/// The list under `key`, empty if there is nothing.
pub fn list<'a>(of: &'a Object, within: &str, key: &str) -> Result<&'a [Value], Refusal> {
    match given(of, key) {
        None => Ok(&[]),
        Some(Value::Array(list)) => Ok(list),
        Some(_) => Err(malformed(&format!("{within}{key}"))),
    }
}

// ---------------------------------------------------------------------------
// Serde.
// ---------------------------------------------------------------------------

fn read<'de, D: Deserializer<'de>, T>(
    deserializer: D,
    read: impl Fn(&Object, &str) -> Result<T, Refusal>,
) -> Result<T, D::Error> {
    let value = Value::deserialize(deserializer)?;
    // Not what serde would say, which quotes the value.
    let object = value
        .as_object()
        .ok_or_else(|| de::Error::custom("a transform is not an object"))?;
    read(object, "")
        .map_err(|(key, flaw)| de::Error::custom(format!("{key} of a transform {}", flaw.as_str())))
}

/// As Hasura writes it, in version 1 or 2.
impl<'de> Deserialize<'de> for RequestTransform {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        read(deserializer, request_transform)
    }
}

/// As Hasura writes it, in version 1 or 2.
impl<'de> Deserialize<'de> for ResponseTransform {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        read(deserializer, response_transform)
    }
}

/// `all` as an object, which cannot have a name twice as the builders can.
fn named<E: ser::Error>(
    what: &str,
    all: impl IntoIterator<Item = (String, Value)>,
) -> Result<Value, E> {
    let mut object = Object::new();
    for (name, value) in all {
        if object.insert(name, value).is_some() {
            let message = format!("Hasura's form of a transform has no {what} given twice");
            return Err(E::custom(message));
        }
    }
    Ok(Value::Object(object))
}

fn written<E: ser::Error>(body: &Body) -> Result<Value, E> {
    Ok(match body {
        Body::Remove => json!({"action": "remove"}),
        Body::Json(template) => json!({"action": "transform", "template": template.0}),
        Body::Form(fields) => {
            let fields = fields
                .iter()
                .map(|(name, template)| (name.clone(), json!(template.0)));
            json!({
                "action": "x_www_form_urlencoded",
                "form_template": named::<E>("form field", fields)?,
            })
        }
    })
}

/// In Hasura's version 2, templates as they were written. Fails if a query
/// parameter, a form field or a header is given twice, which that has no way
/// to say.
impl Serialize for RequestTransform {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut of = json!({"version": 2, "template_engine": "Kriti"});
        if let Some(method) = &self.method {
            of["method"] = json!(method);
        }
        if let Some(url) = &self.url {
            of["url"] = json!(url.0);
        }
        match &self.query {
            None => {}
            Some(Query::Text(template)) => of["query_params"] = json!(template.0),
            Some(Query::Parameters(all)) => {
                let all = all
                    .iter()
                    .map(|(name, value)| (name.0.clone(), json!(value.as_ref().map(|v| &v.0))));
                of["query_params"] = named("query parameter", all)?;
            }
        }
        if let Some(body) = &self.body {
            of["body"] = written(body)?;
        }
        if !self.add_headers.is_empty() || !self.remove_headers.is_empty() {
            let add = self
                .add_headers
                .iter()
                .map(|(name, value)| (name.clone(), json!(value.0)));
            of["request_headers"] = json!({
                "add_headers": named::<S::Error>("header", add)?,
                "remove_headers": self.remove_headers,
            });
        }
        of.serialize(serializer)
    }
}

/// In Hasura's version 2. As [`RequestTransform`].
impl Serialize for ResponseTransform {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut of = json!({"version": 2, "template_engine": "Kriti"});
        if let Some(body) = &self.body {
            of["body"] = written(body)?;
        }
        of.serialize(serializer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn request(of: Value) -> Result<RequestTransform, String> {
        serde_json::from_value(of).map_err(|e| e.to_string())
    }

    #[test]
    fn both_versions_are_read() {
        let new = RequestTransform::new;
        for (of, expected) in [
            (json!({}), new()),
            (
                json!({"template_engine": "Kriti", "body": "{{$body}}", "query_params": "a=1"}),
                new().body("{{$body}}").query_string("a=1"),
            ),
            (
                json!({
                    "version": 2, "method": "PATCH", "url": "{{$base_url}}/a",
                    "query_params": {"a": "1", "b": null},
                    "body": {"action": "transform", "template": "1"},
                    "content_type": "application/json",
                    "request_headers": {"add_headers": {"x-a": "1"}, "remove_headers": ["x-b"]}
                }),
                new()
                    .method("PATCH")
                    .url("{{$base_url}}/a")
                    .query("a", "1")
                    .query_written("b".to_string(), None)
                    .body("1")
                    .header("x-a", "1")
                    .remove_header("x-b"),
            ),
            (
                json!({"version": 2, "query_params": {}, "body": {"action": "remove"}}),
                new().without_query().remove_body(),
            ),
            (
                json!({"version": 2, "body": {"action": "x_www_form_urlencoded",
                                             "form_template": {"a": "1"}}}),
                new().form("a", "1"),
            ),
        ] {
            let read = request(of).unwrap();
            assert_eq!(read, expected);
            // And written, and read again.
            assert_eq!(request(json!(read)).unwrap(), expected);
        }
        let of = ResponseTransform::new().body("$body");
        let written = json!(of);
        assert_eq!(
            written["body"],
            json!({"action": "transform", "template": "$body"})
        );
        assert_eq!(
            serde_json::from_value::<ResponseTransform>(written).unwrap(),
            of
        );
    }

    #[test]
    fn what_cannot_be_read_is_named_and_its_value_is_not() {
        for (of, says) in [
            (json!("SECRET"), "not an object"),
            (json!({"surprise": "SECRET"}), "surprise of a transform"),
            (json!({"url": ["SECRET"]}), "url of a transform is missing"),
            (json!({"version": 2, "body": "SECRET"}), "body"),
            (json!({"template_engine": "SECRET"}), "template_engine"),
            (
                json!({"request_headers": {"add_headers": {"a": ["SECRET"]}}}),
                "request_headers.add_headers",
            ),
        ] {
            let refused = request(of).unwrap_err();
            assert!(refused.contains(says), "{refused}");
            assert!(!refused.contains("SECRET"), "{refused}");
        }
    }

    #[test]
    fn what_hasuras_form_cannot_say_is_not_written_as_something_else() {
        let new = RequestTransform::new;
        for transform in [
            new().query("a", "SECRET").query("a", "2"),
            new().form("a", "SECRET").form("a", "2"),
            new().header("a", "SECRET").header("a", "2"),
        ] {
            let refused = serde_json::to_value(transform).unwrap_err().to_string();
            assert!(refused.contains("given twice"), "{refused}");
            assert!(!refused.contains("SECRET"), "{refused}");
        }
    }
}
