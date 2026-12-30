//! What a client says of a file, and what is made of it.
//!
//! The name and the type are the client's text. They are stored, and they end
//! up in headers of the store's answers, so they are bounded here; the key an
//! object is stored under is made here and has nothing of theirs in it.

use crate::error::ApiError;
use http::StatusCode;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde::Deserialize;
use uuid::Uuid;

/// The most one PUT can carry, and the most one copy can, on AWS.
const MAX_SIZE: i64 = 5 * 1024 * 1024 * 1024;
const MAX_NAME: usize = 255;
const MAX_MIME: usize = 255;
const DEFAULT_MIME: &str = "application/octet-stream";

/// Where uploads arrive, before they are a file. No bucket id can begin with
/// `_`, so nothing else is ever here, and a lifecycle rule can clear it.
const UPLOADS: &str = "_uploads";

/// The body of `POST /files`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Start {
    pub(crate) bucket_id: Option<String>,
    pub(crate) name: String,
    pub(crate) size: i64,
    pub(crate) mime_type: Option<String>,
}

impl Start {
    /// The same, with nothing in it that could not be stored or put in a
    /// header.
    pub(crate) fn checked(mut self) -> Result<Self, ApiError> {
        if self.name.trim().is_empty() || self.name.chars().count() > MAX_NAME {
            return Err(ApiError::bad_request(format!(
                "name must have between 1 and {MAX_NAME} characters"
            )));
        }
        if self.name.chars().any(unprintable) {
            return Err(ApiError::bad_request("name has a control character in it"));
        }
        if self.size < 0 {
            return Err(ApiError::bad_request("size cannot be negative"));
        }
        if self.size > MAX_SIZE {
            return Err(too_large(MAX_SIZE));
        }
        if self
            .bucket_id
            .as_deref()
            .is_some_and(|id| !is_bucket_id(id))
        {
            return Err(ApiError::bad_request("bucket_id is not the id of a bucket"));
        }
        let mime = self.mime_type.get_or_insert_with(|| DEFAULT_MIME.into());
        if !is_mime_type(mime) {
            return Err(ApiError::bad_request("mime_type is not a media type"));
        }
        Ok(self)
    }
}

/// A control character, or one that turns the text after it around: a name
/// shown as `invoice-exe.pdf` that is not one.
fn unprintable(c: char) -> bool {
    c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Letters, digits, `-` and `_`, not beginning with either of those. A bucket
/// id is the first part of an object's key.
pub(crate) fn is_bucket_id(id: &str) -> bool {
    id.len() <= 63
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

/// `type/subtype`, and parameters in plain characters.
///
/// Runs of spaces are refused because signing collapses them, and the client
/// has to send what was signed.
fn is_mime_type(mime: &str) -> bool {
    let token = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "!#$&^_.+-".contains(c))
    };
    let (essence, parameters) = mime.split_once(';').unwrap_or((mime, ""));
    mime.len() <= MAX_MIME
        && essence
            .split_once('/')
            .is_some_and(|(kind, sub)| token(kind) && token(sub))
        && parameters
            .chars()
            .all(|c| c == ' ' || c.is_ascii_graphic() && !"\",\\".contains(c))
        && !mime.contains("  ")
        && !mime.ends_with(' ')
}

/// What a bucket allows, as it is in the database now.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub(crate) min: i64,
    pub(crate) max: i64,
}

impl Limits {
    pub(crate) fn check(self, size: i64) -> Result<(), ApiError> {
        if size > self.max {
            return Err(too_large(self.max));
        }
        if size < self.min {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "file-too-small",
                format!("the file is smaller than the {} bytes required", self.min),
            ));
        }
        Ok(())
    }
}

fn too_large(max: i64) -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "file-too-large",
        format!("the file is larger than the {max} bytes allowed"),
    )
}

/// A key to upload to: used once, and never the file's own.
pub(crate) fn upload_key() -> String {
    format!("{UPLOADS}/{}", Uuid::new_v4())
}

/// A key to keep a file under. `None` for a bucket whose id could not be part
/// of one, which the table's constraint should have refused.
pub(crate) fn stored_key(bucket_id: &str) -> Option<String> {
    is_bucket_id(bucket_id).then(|| format!("{bucket_id}/{}", Uuid::new_v4()))
}

/// RFC 8187's `attr-char`, as what is to be encoded.
const NOT_ATTR_CHAR: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'!')
    .remove(b'#')
    .remove(b'$')
    .remove(b'&')
    .remove(b'+')
    .remove(b'-')
    .remove(b'.')
    .remove(b'^')
    .remove(b'_')
    .remove(b'`')
    .remove(b'|')
    .remove(b'~');

/// The `Content-Disposition` a file is downloaded with.
///
/// `inline` only for types a browser shows without running anything in them.
/// An uploaded page or SVG is saved instead: opened, it would run its scripts
/// as the origin files are served from.
///
/// The name is given twice, as RFC 6266 has it: percent-encoded, and for old
/// clients with everything but plain characters replaced.
pub(crate) fn disposition(name: &str, mime: &str) -> String {
    let essence = mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let shown = matches!(
        essence.as_str(),
        "image/png"
            | "image/jpeg"
            | "image/gif"
            | "image/webp"
            | "image/avif"
            | "application/pdf"
            | "text/plain"
    ) || essence.starts_with("video/")
        || essence.starts_with("audio/");
    let kind = if shown { "inline" } else { "attachment" };
    let plain: String = name
        .chars()
        .map(|c| match c {
            c if c.is_ascii_alphanumeric() || " ._-".contains(c) => c,
            _ => '_',
        })
        .collect();
    let encoded = utf8_percent_encode(name, NOT_ATTR_CHAR);
    format!("{kind}; filename=\"{plain}\"; filename*=UTF-8''{encoded}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn start(
        name: &str,
        size: i64,
        mime: Option<&str>,
        bucket: Option<&str>,
    ) -> Result<Start, u16> {
        Start {
            bucket_id: bucket.map(Into::into),
            name: name.into(),
            size,
            mime_type: mime.map(Into::into),
        }
        .checked()
        .map_err(|e| e.status.as_u16())
    }

    #[test]
    fn what_a_client_says_is_bounded() {
        let ok = start("a file.txt", 3, None, None).unwrap();
        assert_eq!(ok.mime_type.as_deref(), Some(DEFAULT_MIME));
        assert!(start(
            "r\u{e9}sum\u{e9} \u{1f600}",
            0,
            Some("text/plain; charset=utf-8"),
            None
        )
        .is_ok());
        assert!(start(&"a".repeat(255), 1, None, Some("avatars-2_x")).is_ok());

        for name in [
            "",
            "  ",
            "a\r\nb",
            "a\0b",
            "gpj.\u{202e}exe",
            &"a".repeat(256),
        ] {
            assert_eq!(start(name, 1, None, None).unwrap_err(), 400, "{name:?}");
        }
        for mime in [
            "",
            "text",
            "text/",
            "/x",
            "a/b\r\nx: y",
            "a/b; c=\"d\"",
            "a/b;  c=d",
            "a/b ",
            "a b/c",
        ] {
            assert_eq!(
                start("a", 1, Some(mime), None).unwrap_err(),
                400,
                "{mime:?}"
            );
        }
        for bucket in [
            "",
            "_uploads",
            "../other",
            "a/b",
            "a.b",
            "-a",
            &"a".repeat(64),
        ] {
            assert_eq!(
                start("a", 1, None, Some(bucket)).unwrap_err(),
                400,
                "{bucket:?}"
            );
        }
        assert_eq!(start("a", -1, None, None).unwrap_err(), 400);
        assert_eq!(start("a", MAX_SIZE + 1, None, None).unwrap_err(), 413);
        assert_eq!(start("a", i64::MAX, None, None).unwrap_err(), 413);
    }

    #[test]
    fn a_buckets_limits_are_inclusive() {
        let limits = Limits { min: 2, max: 4 };
        let status = |size| limits.check(size).map_err(|e| e.status.as_u16());
        assert_eq!(
            [1, 2, 4, 5].map(status),
            [Err(400), Ok(()), Ok(()), Err(413)]
        );
    }

    #[test]
    fn keys_are_made_here() {
        assert!(upload_key().starts_with("_uploads/"));
        assert_ne!(upload_key(), upload_key());
        let key = stored_key("avatars").unwrap();
        assert!(Uuid::parse_str(key.strip_prefix("avatars/").unwrap()).is_ok());
        assert_eq!(stored_key("../avatars"), None);
    }

    #[test]
    fn a_name_cannot_leave_the_header_it_is_in() {
        assert_eq!(
            disposition("a\"; filename=\"b.html\r\nx: y", "image/png"),
            "inline; filename=\"a__ filename__b.html__x_ y\"; \
             filename*=UTF-8''a%22%3B%20filename%3D%22b.html%0D%0Ax%3A%20y"
        );
        assert_eq!(
            disposition("r\u{e9}sum\u{e9}.pdf", "application/PDF; x=y"),
            "inline; filename=\"r_sum_.pdf\"; filename*=UTF-8''r%C3%A9sum%C3%A9.pdf"
        );
    }

    #[test]
    fn what_could_run_a_script_is_saved_and_not_shown() {
        for mime in [
            "text/html",
            "image/svg+xml",
            "application/xhtml+xml",
            "text/xml",
            "",
        ] {
            assert!(disposition("a", mime).starts_with("attachment"), "{mime}");
        }
        for mime in ["image/png", "video/mp4", "text/plain;charset=utf-8"] {
            assert!(disposition("a", mime).starts_with("inline"), "{mime}");
        }
    }
}
