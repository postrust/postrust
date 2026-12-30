//! The object store: signed URLs, and the three requests the server makes.
//!
//! AWS Signature Version 4 in its query-string form, for everything. A URL
//! given to a client and a request the server sends are signed by the one
//! function, so what the tests say of it holds for both.

use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use postrust_server::outbound::{Client, Error};
use sha2::{Digest, Sha256};
use std::fmt;
use std::time::Duration;
use url::Url;

/// The longest a signature can be good for: seven days, by the specification.
pub(crate) const MAX_EXPIRY: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// For a request the server sends itself, straight away.
const OWN_EXPIRY: Duration = Duration::from_secs(5 * 60);
const TIMEOUT: Duration = Duration::from_secs(30);
/// A copy of 5 GiB takes a store a while.
const COPY_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// What SigV4 leaves as it is: `A-Z a-z 0-9 - _ . ~`.
const ENCODED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');
/// The same in a path, whose slashes stay.
const ENCODED_PATH: &AsciiSet = &ENCODED.remove(b'/');

/// Keys to the store. `Debug` shows none of it.
#[derive(Clone)]
pub struct Credentials {
    access_key_id: String,
    secret_access_key: String,
    session_token: Option<String>,
}

impl Credentials {
    /// An access key and its secret.
    pub fn new(access_key_id: impl Into<String>, secret_access_key: impl Into<String>) -> Self {
        Credentials {
            access_key_id: access_key_id.into(),
            secret_access_key: secret_access_key.into(),
            session_token: None,
        }
    }

    /// With the session token that temporary credentials have.
    ///
    /// They are not renewed here: a server given them stops being able to
    /// sign when they expire, and a URL stops working then too, however long
    /// it was made for.
    pub fn session_token(mut self, token: impl Into<String>) -> Self {
        self.session_token = Some(token.into());
        self
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Credentials(redacted)")
    }
}

/// Settings of the store that cannot be right. Never has a credential in it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
#[non_exhaustive]
pub struct InvalidS3(pub String);

/// The bucket files are kept in, and how to reach it.
///
/// ```
/// use postrust_storage::{Credentials, S3};
///
/// # fn run() -> Result<(), postrust_storage::InvalidS3> {
/// // AWS.
/// let aws = S3::new("my-files", Credentials::new("AKIA...", "..."))?.region("eu-west-1");
/// // Something of your own, reached by clients under another name.
/// let own = S3::new("files", Credentials::new("minio", "..."))?
///     .endpoint("http://minio:9000")?
///     .public_endpoint("https://files.example.com")?;
/// # let _ = (aws, own);
/// # Ok(())
/// # }
/// # run().unwrap();
/// ```
///
/// All of it is configuration. No part of a request ever decides which host,
/// or which bucket of the store, the server or a URL it signs goes to.
#[derive(Clone)]
pub struct S3 {
    bucket: String,
    region: String,
    credentials: Credentials,
    endpoint: Option<Url>,
    public_endpoint: Option<Url>,
    path_style: Option<bool>,
    client: Client,
}

impl fmt::Debug for S3 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3")
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("endpoint", &self.endpoint.as_ref().map(Url::as_str))
            .field(
                "public_endpoint",
                &self.public_endpoint.as_ref().map(Url::as_str),
            )
            .field("path_style", &self.is_path_style())
            .finish_non_exhaustive()
    }
}

impl S3 {
    /// A bucket on AWS, in `us-east-1`, unless told otherwise.
    pub fn new(bucket: impl Into<String>, credentials: Credentials) -> Result<Self, InvalidS3> {
        let bucket = bucket.into();
        let named = (3..=63).contains(&bucket.len())
            && bucket
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'));
        if !named || bucket.contains("..") || bucket.starts_with('.') {
            return Err(InvalidS3(format!("{bucket:?} is not the name of a bucket")));
        }
        if credentials.access_key_id.is_empty() || credentials.secret_access_key.is_empty() {
            return Err(InvalidS3(
                "the access key or its secret for the object store is empty".into(),
            ));
        }
        let client = Client::new(|| {
            reqwest::Client::builder()
                // The store answers for itself. A redirect would take a signed
                // request somewhere the operator did not name.
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .timeout(TIMEOUT)
        })
        .map_err(|e| InvalidS3(format!("no HTTP client: {e}")))?;
        Ok(S3 {
            bucket,
            region: "us-east-1".into(),
            credentials,
            endpoint: None,
            public_endpoint: None,
            path_style: None,
            client,
        })
    }

    /// From the environment:
    ///
    /// | | |
    /// |---|---|
    /// | `S3_BUCKET` | required |
    /// | `S3_ACCESS_KEY` and `S3_SECRET_KEY`, or `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN` | required; the first pair wins, whole |
    /// | `S3_REGION`, `AWS_REGION`, `AWS_DEFAULT_REGION` | `us-east-1` |
    /// | `S3_ENDPOINT`, `AWS_ENDPOINT_URL_S3`, `AWS_ENDPOINT_URL` | AWS |
    /// | `S3_PUBLIC_ENDPOINT` | the endpoint |
    /// | `S3_PATH_STYLE` | `true` with an endpoint, otherwise `false` |
    pub fn from_env() -> Result<Self, InvalidS3> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, InvalidS3> {
        let first = |names: &[&str]| {
            names
                .iter()
                .find_map(|name| get(name).filter(|value| !value.trim().is_empty()))
        };
        let required =
            |name: &str| first(&[name]).ok_or_else(|| InvalidS3(format!("{name} is not set")));
        let credentials = match first(&["S3_ACCESS_KEY"]) {
            Some(id) => Credentials::new(id, required("S3_SECRET_KEY")?),
            None => {
                let keys = Credentials::new(
                    required("AWS_ACCESS_KEY_ID")?,
                    required("AWS_SECRET_ACCESS_KEY")?,
                );
                match first(&["AWS_SESSION_TOKEN"]) {
                    Some(token) => keys.session_token(token),
                    None => keys,
                }
            }
        };
        let mut s3 = S3::new(required("S3_BUCKET")?, credentials)?;
        if let Some(region) = first(&["S3_REGION", "AWS_REGION", "AWS_DEFAULT_REGION"]) {
            s3 = s3.region(region);
        }
        if let Some(url) = first(&["S3_ENDPOINT", "AWS_ENDPOINT_URL_S3", "AWS_ENDPOINT_URL"]) {
            s3 = s3.endpoint(&url)?;
        }
        if let Some(url) = first(&["S3_PUBLIC_ENDPOINT"]) {
            s3 = s3.public_endpoint(&url)?;
        }
        match first(&["S3_PATH_STYLE"]).as_deref() {
            None => Ok(s3),
            Some("true" | "1") => Ok(s3.path_style(true)),
            Some("false" | "0") => Ok(s3.path_style(false)),
            Some(_) => Err(InvalidS3("S3_PATH_STYLE is neither true nor false".into())),
        }
    }

    /// The region requests are signed for. Stores that have none usually
    /// expect `us-east-1`; Cloudflare R2 expects `auto`.
    pub fn region(mut self, region: impl Into<String>) -> Self {
        self.region = region.into();
        self
    }

    /// Where the store is, when it is not AWS: a scheme, a host and perhaps a
    /// port. Addressed path-style (`/bucket/key`) unless
    /// [`path_style`](S3::path_style) says otherwise.
    pub fn endpoint(mut self, url: &str) -> Result<Self, InvalidS3> {
        self.endpoint = Some(origin(url)?);
        Ok(self)
    }

    /// Where *clients* reach the same store, when the server uses an address
    /// they do not have. The host is part of a signature, so it cannot be
    /// changed in a URL afterwards.
    pub fn public_endpoint(mut self, url: &str) -> Result<Self, InvalidS3> {
        self.public_endpoint = Some(origin(url)?);
        Ok(self)
    }

    /// `/bucket/key` on the endpoint's host, or `/key` on `bucket.` and the
    /// host.
    pub fn path_style(mut self, path_style: bool) -> Self {
        self.path_style = Some(path_style);
        self
    }

    /// Whether to refuse a store at an address that is not public, and an
    /// error if this one's endpoint is one. The plugin goes by the
    /// application's setting; until it does, or without it, the environment's
    /// `PGRST_OUTBOUND_DENY_PRIVATE` holds.
    pub(crate) fn deny_private(&self, deny: bool) -> Result<(), InvalidS3> {
        self.client.deny_private(deny);
        match &self.endpoint {
            Some(url) => self
                .client
                .check(url)
                .map_err(|e| InvalidS3(format!("the object store's endpoint: {e}"))),
            None => Ok(()),
        }
    }

    fn is_path_style(&self) -> bool {
        self.path_style
            // A dot in the name makes a host no wildcard certificate covers.
            .unwrap_or_else(|| self.endpoint.is_some() || self.bucket.contains('.'))
    }

    /// The scheme and host to use, and the bucket's part of the path.
    fn address(&self, side: Side) -> (String, String, String) {
        let endpoint = match side {
            Side::Client => self.public_endpoint.as_ref().or(self.endpoint.as_ref()),
            Side::Server => self.endpoint.as_ref(),
        };
        let (scheme, host) = match endpoint {
            Some(url) => {
                let host = url.host_str().unwrap_or_default();
                let host = match url.port() {
                    Some(port) => format!("{host}:{port}"),
                    None => host.to_string(),
                };
                (url.scheme().to_string(), host)
            }
            None => ("https".into(), format!("s3.{}.amazonaws.com", self.region)),
        };
        match self.is_path_style() {
            true => (scheme, host, format!("/{}", self.bucket)),
            false => (scheme, format!("{}.{host}", self.bucket), String::new()),
        }
    }

    /// The URL that lets whoever has it make `request`, until it expires.
    fn presign(&self, side: Side, request: &Signed<'_>, now: DateTime<Utc>) -> String {
        let (scheme, host, base) = self.address(side);
        let path = format!(
            "{}/{}",
            utf8_percent_encode(&base, ENCODED_PATH),
            utf8_percent_encode(request.key, ENCODED_PATH)
        );
        let date = now.format("%Y%m%d").to_string();
        let timestamp = now.format("%Y%m%dT%H%M%SZ").to_string();
        let scope = format!("{date}/{}/s3/aws4_request", self.region);

        let mut headers: Vec<(&str, &str)> = vec![("host", &host)];
        headers.extend(request.headers.iter().map(|(n, v)| (*n, v.as_str())));
        headers.sort_unstable();
        let signed_headers = headers
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(";");
        let canonical_headers: String = headers
            .iter()
            .map(|(name, value)| format!("{name}:{}\n", value.trim()))
            .collect();

        let mut query = vec![
            ("X-Amz-Algorithm", "AWS4-HMAC-SHA256".to_string()),
            (
                "X-Amz-Credential",
                format!("{}/{scope}", self.credentials.access_key_id),
            ),
            ("X-Amz-Date", timestamp.clone()),
            ("X-Amz-Expires", request.expires.as_secs().to_string()),
            ("X-Amz-SignedHeaders", signed_headers.clone()),
        ];
        if let Some(token) = &self.credentials.session_token {
            query.push(("X-Amz-Security-Token", token.clone()));
        }
        query.extend(request.query.iter().cloned());
        // Sorted once encoded, by name: no name is given twice.
        let mut query: Vec<String> = query
            .iter()
            .map(|(name, value)| {
                format!(
                    "{}={}",
                    utf8_percent_encode(name, ENCODED),
                    utf8_percent_encode(value, ENCODED)
                )
            })
            .collect();
        query.sort_unstable();
        let query = query.join("&");

        let canonical = format!(
            "{}\n{path}\n{query}\n{canonical_headers}\n{signed_headers}\nUNSIGNED-PAYLOAD",
            request.method
        );
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{timestamp}\n{scope}\n{}",
            hex::encode(Sha256::digest(canonical.as_bytes()))
        );
        let secret = format!("AWS4{}", self.credentials.secret_access_key);
        let key = [date.as_str(), &self.region, "s3", "aws4_request"]
            .iter()
            .fold(secret.into_bytes(), |key, part| hmac(&key, part));
        let signature = hex::encode(hmac(&key, &to_sign));
        format!("{scheme}://{host}{path}?{query}&X-Amz-Signature={signature}")
    }

    /// A URL to PUT exactly `size` bytes of `mime` to `key` with. Both are
    /// signed, so a client that sends other headers is refused by the store.
    pub(crate) fn upload_url(&self, key: &str, size: i64, mime: &str, expires: Duration) -> String {
        let request = Signed {
            headers: vec![
                ("content-length", size.to_string()),
                ("content-type", mime.to_string()),
            ],
            ..Signed::new("PUT", key, expires)
        };
        self.presign(Side::Client, &request, Utc::now())
    }

    /// A URL to GET `key` with, answered with these headers.
    pub(crate) fn download_url(
        &self,
        key: &str,
        disposition: String,
        cache_control: Option<String>,
        expires: Duration,
    ) -> String {
        let mut request = Signed::new("GET", key, expires);
        request
            .query
            .push(("response-content-disposition", disposition));
        if let Some(value) = cache_control {
            request.query.push(("response-cache-control", value));
        }
        self.presign(Side::Client, &request, Utc::now())
    }

    /// What is at `key`, if anything is.
    pub(crate) async fn head(&self, key: &str) -> Result<Option<Head>, S3Error> {
        let response = self.send(Signed::new("HEAD", key, OWN_EXPIRY)).await?;
        match response.status().as_u16() {
            200 => {
                let header = |name| response.headers().get(name).and_then(|v| v.to_str().ok());
                // From the header: the body of an answer to HEAD is empty.
                let size = header("content-length").and_then(|v| v.parse().ok());
                match (size, header("etag")) {
                    (Some(size), Some(etag)) => Ok(Some(Head {
                        size,
                        etag: etag.to_string(),
                    })),
                    _ => Err(S3Error::Unreadable("HEAD")),
                }
            }
            404 => Ok(None),
            status => Err(S3Error::Status("HEAD", status)),
        }
    }

    /// Delete `key`. One that is not there is deleted.
    pub(crate) async fn delete(&self, key: &str) -> Result<(), S3Error> {
        let response = self.send(Signed::new("DELETE", key, OWN_EXPIRY)).await?;
        match response.status().as_u16() {
            200 | 204 => Ok(()),
            status => Err(S3Error::Status("DELETE", status)),
        }
    }

    /// Copy `from` to `to` in the store, if `from` still has this etag, as an
    /// object of type `mime`. `false` when it has another, or is gone.
    ///
    /// A store can answer 200 and then fail, saying so in the body, so look at
    /// what is there before relying on it.
    pub(crate) async fn copy(
        &self,
        from: &str,
        to: &str,
        etag: &str,
        mime: &str,
    ) -> Result<bool, S3Error> {
        let source = format!("/{}/{from}", self.bucket);
        let request = Signed {
            headers: vec![
                ("content-type", mime.to_string()),
                (
                    "x-amz-copy-source",
                    utf8_percent_encode(&source, ENCODED_PATH).to_string(),
                ),
                ("x-amz-copy-source-if-match", etag.to_string()),
                ("x-amz-metadata-directive", "REPLACE".to_string()),
            ],
            ..Signed::new("PUT", to, OWN_EXPIRY)
        };
        let response = self.send(request).await?;
        match response.status().as_u16() {
            200 => {
                // Until it is read to its end, the copy may not be over.
                let _ = response
                    .bytes()
                    .await
                    .map_err(|e| S3Error::transport(e.into()))?;
                Ok(true)
            }
            404 | 412 => Ok(false),
            status => Err(S3Error::Status("COPY", status)),
        }
    }

    async fn send(&self, signed: Signed<'_>) -> Result<reqwest::Response, S3Error> {
        let url = self.presign(Side::Server, &signed, Utc::now());
        let method = match signed.method {
            "PUT" => reqwest::Method::PUT,
            "DELETE" => reqwest::Method::DELETE,
            _ => reqwest::Method::HEAD,
        };
        let mut request = self.client.requests().request(method, url);
        for (name, value) in &signed.headers {
            request = request.header(*name, value);
        }
        if signed.method == "PUT" {
            request = request.body("").timeout(COPY_TIMEOUT);
        }
        self.client.send(request).await.map_err(S3Error::transport)
    }
}

/// Who will use a URL, and so by which address.
#[derive(Clone, Copy)]
enum Side {
    Client,
    Server,
}

/// A request to sign. Header names are lowercase; `host` is added.
struct Signed<'a> {
    method: &'static str,
    key: &'a str,
    expires: Duration,
    query: Vec<(&'static str, String)>,
    headers: Vec<(&'static str, String)>,
}

impl<'a> Signed<'a> {
    fn new(method: &'static str, key: &'a str, expires: Duration) -> Self {
        Signed {
            method,
            key,
            expires,
            query: Vec::new(),
            headers: Vec::new(),
        }
    }
}

/// What a HEAD says of an object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Head {
    pub(crate) size: i64,
    /// As the store sends it, in its quotes.
    pub(crate) etag: String,
}

/// A request to the store that failed. Without its URL, which is signed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum S3Error {
    #[error("the object store could not be asked: {0}")]
    Transport(String),
    #[error("the object store answered {0} with {1}")]
    Status(&'static str, u16),
    #[error("the object store answered {0} without a size or an etag")]
    Unreadable(&'static str),
}

impl S3Error {
    fn transport(error: Error) -> Self {
        S3Error::Transport(error.describe())
    }
}

fn origin(given: &str) -> Result<Url, InvalidS3> {
    // Not repeated in the error: it may have been given with a password in it.
    let refused = |why: &str| InvalidS3(format!("the object store's endpoint {why}"));
    let url = Url::parse(given.trim()).map_err(|_| refused("is not a URL"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(refused("is not an http or https URL"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(refused("has credentials in it"));
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err(refused("has more than a scheme, a host and a port"));
    }
    Ok(url)
}

fn hmac(key: &[u8], message: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes a key of any length");
    mac.update(message.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use pretty_assertions::assert_eq;
    use std::collections::HashMap;

    // The credentials of AWS's documentation, which are nobody's.
    const ID: &str = "AKIAIOSFODNN7EXAMPLE";
    const SECRET: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";

    fn example() -> S3 {
        S3::new("examplebucket", Credentials::new(ID, SECRET)).unwrap()
    }

    fn then() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2013, 5, 24, 0, 0, 0).unwrap()
    }

    /// "Authenticating Requests: Using Query Parameters (AWS Signature
    /// Version 4)", the example at its end.
    #[test]
    fn a_get_is_signed_as_in_awss_example() {
        let s3 = example()
            .endpoint("https://s3.amazonaws.com")
            .unwrap()
            .path_style(false);
        let request = Signed::new("GET", "test.txt", Duration::from_secs(86400));
        assert_eq!(
            s3.presign(Side::Client, &request, then()),
            "https://examplebucket.s3.amazonaws.com/test.txt\
             ?X-Amz-Algorithm=AWS4-HMAC-SHA256\
             &X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request\
             &X-Amz-Date=20130524T000000Z&X-Amz-Expires=86400&X-Amz-SignedHeaders=host\
             &X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        );
    }

    fn url(s3: &S3, side: Side) -> Url {
        let request = Signed::new("GET", "a/b", Duration::from_secs(60));
        Url::parse(&s3.presign(side, &request, then())).unwrap()
    }

    #[test]
    fn a_bucket_is_addressed_by_host_or_by_path() {
        let at = |s3: &S3, side| {
            let url = url(s3, side);
            let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
            format!("{}{port}{}", url.host_str().unwrap(), url.path())
        };
        let aws = example().region("eu-west-1");
        assert_eq!(
            at(&aws, Side::Client),
            "examplebucket.s3.eu-west-1.amazonaws.com/a/b"
        );
        assert_eq!(
            at(&aws.clone().path_style(true), Side::Client),
            "s3.eu-west-1.amazonaws.com/examplebucket/a/b"
        );
        let own = aws.endpoint("http://minio:9000").unwrap();
        assert_eq!(at(&own, Side::Client), "minio:9000/examplebucket/a/b");
        let own = own.public_endpoint("https://files.example.com").unwrap();
        assert_eq!(
            at(&own, Side::Client),
            "files.example.com/examplebucket/a/b"
        );
        assert_eq!(at(&own, Side::Server), "minio:9000/examplebucket/a/b");
        // The region is in the scope of the signature.
        assert!(url(&own, Side::Client)
            .query()
            .unwrap()
            .contains("eu-west-1"));
    }

    #[test]
    fn an_upload_is_bound_to_its_size_and_type() {
        let s3 = example();
        let one = s3.upload_url("k", 5, "text/plain", Duration::from_secs(60));
        assert!(
            one.contains("X-Amz-SignedHeaders=content-length%3Bcontent-type%3Bhost"),
            "{one}"
        );
        let sign = |size: &str| {
            let request = Signed {
                headers: vec![("content-length", size.to_string())],
                ..Signed::new("PUT", "k", Duration::from_secs(60))
            };
            s3.presign(Side::Client, &request, then())
        };
        assert_eq!(sign("5"), sign("5"));
        assert_ne!(sign("5"), sign("6"));
    }

    #[test]
    fn what_a_download_is_answered_with_cannot_leave_its_parameter() {
        let disposition = "inline; filename=\"a&b=c\"";
        let given = example().download_url(
            "k",
            disposition.into(),
            Some("max-age=1".into()),
            Duration::from_secs(60),
        );
        let pairs: HashMap<_, _> = Url::parse(&given)
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
        assert_eq!(pairs["response-content-disposition"], disposition);
        assert_eq!(pairs["response-cache-control"], "max-age=1");
        assert_eq!(pairs["X-Amz-Expires"], "60");
        assert_eq!(pairs.len(), 8);
    }

    #[test]
    fn a_session_token_is_sent_and_signed() {
        let keys = Credentials::new(ID, SECRET).session_token("to/ken");
        let s3 = S3::new("examplebucket", keys).unwrap();
        let with = url(&s3, Side::Client);
        let without = url(&example(), Side::Client);
        assert!(with
            .query()
            .unwrap()
            .contains("X-Amz-Security-Token=to%2Fken"));
        let signature = |url: &Url| url.as_str().rsplit_once('=').unwrap().1.to_string();
        assert_ne!(signature(&with), signature(&without));
    }

    #[test]
    fn debug_and_errors_show_no_secret() {
        let keys = Credentials::new(ID, SECRET).session_token("the-token");
        let shown = format!(
            "{:?} {keys:?}",
            S3::new("examplebucket", keys.clone()).unwrap()
        );
        let refused = example()
            .endpoint("http://user:the-password@host")
            .unwrap_err();
        for secret in [ID, SECRET, "the-token", "the-password"] {
            assert!(!format!("{shown} {refused} {refused:?}").contains(secret));
        }
    }

    #[tokio::test]
    async fn a_failed_request_is_reported_without_its_url() {
        // Nothing listens on port 1.
        let s3 = example().endpoint("http://127.0.0.1:1").unwrap();
        let error = s3.head("k").await.unwrap_err();
        let said = format!("{error} {error:?}");
        assert!(!said.contains("X-Amz") && !said.contains(ID), "{said}");
    }

    #[test]
    fn an_endpoint_is_an_origin() {
        for bad in [
            "",
            "minio:9000",
            "ftp://h",
            "http://h/path",
            "http://h?x",
            "http://u@h",
        ] {
            assert!(example().endpoint(bad).is_err(), "{bad}");
        }
        for bad in ["", "a", "a/b", "../x", ".abc", "a..b", "a b c"] {
            assert!(S3::new(bad, Credentials::new("a", "b")).is_err(), "{bad}");
        }
        assert!(S3::new("bucket", Credentials::new("a", "")).is_err());
    }

    fn from(vars: &[(&str, &str)]) -> Result<S3, InvalidS3> {
        S3::from_lookup(|name| {
            let found = vars.iter().find(|(n, _)| *n == name);
            found.map(|(_, value)| value.to_string())
        })
    }

    #[test]
    fn the_environment_is_read_by_its_usual_names() {
        let s3 = from(&[
            ("S3_BUCKET", "files"),
            ("AWS_ACCESS_KEY_ID", "aws"),
            ("AWS_SECRET_ACCESS_KEY", "s"),
            ("AWS_SESSION_TOKEN", "t"),
            ("AWS_REGION", "eu-west-1"),
        ])
        .unwrap();
        assert_eq!(s3.region, "eu-west-1");
        assert!(!s3.is_path_style());
        assert_eq!(s3.credentials.session_token.as_deref(), Some("t"));

        // A key of the store's own, and no session token of another.
        let s3 = from(&[
            ("S3_BUCKET", "files"),
            ("S3_ACCESS_KEY", "own"),
            ("S3_SECRET_KEY", "s"),
            ("AWS_ACCESS_KEY_ID", "aws"),
            ("AWS_SESSION_TOKEN", "t"),
            ("S3_ENDPOINT", "http://minio:9000"),
        ])
        .unwrap();
        assert!(s3.is_path_style());
        assert_eq!(s3.credentials.access_key_id, "own");
        assert_eq!(s3.credentials.session_token, None);

        let error = from(&[("S3_ACCESS_KEY", "own")]).unwrap_err();
        assert_eq!(error.to_string(), "S3_SECRET_KEY is not set");
    }

    /// By address when the server starts, and by name when it is asked.
    #[tokio::test]
    async fn a_store_at_a_private_address_is_refused_where_that_is_asked_for() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let s3 = example()
            .endpoint(&format!("http://127.0.0.1:{port}"))
            .unwrap();
        assert_eq!(s3.deny_private(false), Ok(()));
        assert!(s3.deny_private(true).is_err());

        let s3 = example()
            .endpoint(&format!("http://localhost:{port}"))
            .unwrap();
        // The clone the routes were given, before the setting was known.
        let given = s3.clone();
        assert_eq!(s3.deny_private(true), Ok(()));
        let error = given.head("k").await.unwrap_err().to_string();
        assert!(error.contains("not a public one"), "{error}");
        assert!(!error.contains("127.0.0.1") && !error.contains("X-Amz"));
        let connected = tokio::time::timeout(Duration::from_millis(100), listener.accept());
        assert!(connected.await.is_err(), "it was connected to");
    }
}
