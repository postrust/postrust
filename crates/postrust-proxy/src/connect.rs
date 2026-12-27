//! Connections from the proxy to its backends.
//!
//! One place, used by ordinary requests, by upgrades and by health checks, so
//! that the three cannot disagree about how a backend is reached: whether over
//! TLS, verified against what, and at which addresses.
//!
//! # A pool per way of connecting
//!
//! hyper's client pools connections by scheme and authority. Two backends can
//! share both and still not be interchangeable -- the same address verified
//! against a different CA, or under a different name -- and handing one the
//! other's connection would skip the verification it was configured with. So
//! each distinct [`ClientKey`] has a client, and with it a pool, of its own.

use crate::config::{Backend, BackendTls, UpstreamHttpVersion};
use crate::error::{ProxyError, ProxyResult};
use crate::saas::validation::is_forbidden_address;
use crate::vendored::hyper_ext::ProxyBody;
use hyper::rt::{Read, ReadBufCursor, Write};
use hyper::Uri;
use hyper_util::client::legacy::connect::dns::{GaiResolver, Name};
use hyper_util::client::legacy::connect::{Connected, Connection, HttpConnector};
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use parking_lot::RwLock;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::TlsConnector;
use tower::Service;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The client every request to a backend goes through.
pub(crate) type BackendClient = Client<BackendConnector, ProxyBody>;

/// Everything about a backend that makes its connections different from
/// another's at the same address.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ClientKey {
    /// `None` for a cleartext backend.
    tls: Option<TlsKey>,
    http2: bool,
    public_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TlsKey {
    /// The digest of the CA file's contents, or `None` for the public roots.
    /// The contents rather than the path, so that a replaced file is a
    /// different key and stops using the connections the old one vouched for.
    ca: Option<[u8; 32]>,
    server_name: Option<String>,
}

/// A CA file, read and parsed.
struct CaFile {
    digest: [u8; 32],
    roots: Arc<RootCertStore>,
}

/// The clients for every backend, built as they are first needed.
#[derive(Default)]
pub(crate) struct BackendClients {
    clients: RwLock<HashMap<ClientKey, BackendClient>>,
    /// CA files by path. Requests are served from here; the disk is read when
    /// a path is first seen and on [`refresh`](Self::refresh).
    cas: RwLock<HashMap<String, Arc<CaFile>>>,
}

impl BackendClients {
    /// The client for `backend`.
    pub(crate) fn get(&self, backend: &Backend) -> ProxyResult<BackendClient> {
        let (key, ca) = self.key(backend, backend.http_version)?;
        if let Some(client) = self.clients.read().get(&key) {
            return Ok(client.clone());
        }
        let connector = BackendConnector::new(&key, ca.as_deref())?;
        let mut builder = Client::builder(TokioExecutor::new());
        builder.pool_idle_timeout(Duration::from_secs(30));
        if key.http2 {
            builder.http2_only(true);
        } else {
            builder.pool_max_idle_per_host(32);
        }
        // Another request may have got here first; use whichever is stored,
        // so that they share a pool.
        Ok(self
            .clients
            .write()
            .entry(key)
            .or_insert_with(|| builder.build(connector))
            .clone())
    }

    /// Open a connection of its own to `backend`, for an upgrade to take over.
    ///
    /// Always HTTP/1.1, whatever the backend otherwise speaks: that is the
    /// protocol the WebSocket handshake is made in.
    pub(crate) async fn dial(&self, backend: &Backend) -> Result<TokioIo<BoxedIo>, BoxError> {
        let (key, ca) = self.key(backend, UpstreamHttpVersion::Http11)?;
        let mut connector = BackendConnector::new(&key, ca.as_deref())?;
        let io = connector.call(base_uri(backend)?).await?;
        Ok(io.0)
    }

    /// Re-read the CA files `backends` use, and forget everything they do not:
    /// other files, and other backends' clients.
    ///
    /// A file that can no longer be read keeps the contents it last had. The
    /// alternative is a backend that worked until an unrelated reload.
    ///
    /// Forgetting a client closes its idle connections. A request in flight
    /// holds a clone, and is unaffected.
    pub(crate) fn refresh<'a>(&self, backends: impl Iterator<Item = &'a Backend> + Clone) {
        let mut fresh = HashMap::new();
        for path in backends.clone().filter_map(|b| b.tls.ca_file.as_ref()) {
            if fresh.contains_key(path) {
                continue;
            }
            match read_ca_file(path) {
                Ok(ca) => {
                    fresh.insert(path.clone(), Arc::new(ca));
                }
                Err(error) => {
                    tracing::error!(%error, "a backend's CA file could not be loaded");
                    if let Some(last) = self.cas.read().get(path) {
                        fresh.insert(path.clone(), last.clone());
                    }
                }
            }
        }
        *self.cas.write() = fresh;

        let used: HashSet<ClientKey> = backends
            .filter_map(|b| self.key(b, b.http_version).ok())
            .map(|(key, _)| key)
            .collect();
        self.clients.write().retain(|key, _| used.contains(key));
    }

    fn key(
        &self,
        backend: &Backend,
        version: UpstreamHttpVersion,
    ) -> ProxyResult<(ClientKey, Option<Arc<CaFile>>)> {
        let (tls, ca) = if is_https(backend)? {
            let ca = match &backend.tls.ca_file {
                Some(path) => Some(self.ca(path)?),
                None => None,
            };
            let tls = TlsKey {
                ca: ca.as_ref().map(|ca| ca.digest),
                server_name: backend.tls.server_name.clone(),
            };
            (Some(tls), ca)
        } else {
            (None, None)
        };
        let key = ClientKey {
            tls,
            http2: version == UpstreamHttpVersion::H2c,
            public_only: backend.public_only,
        };
        Ok((key, ca))
    }

    fn ca(&self, path: &str) -> ProxyResult<Arc<CaFile>> {
        if let Some(ca) = self.cas.read().get(path) {
            return Ok(ca.clone());
        }
        let ca = Arc::new(read_ca_file(path)?);
        self.cas.write().insert(path.to_string(), ca.clone());
        Ok(ca)
    }
}

/// Whether to speak TLS to `backend`. An unknown scheme is an error, never
/// cleartext by default.
fn is_https(backend: &Backend) -> ProxyResult<bool> {
    if backend.scheme.eq_ignore_ascii_case("https") {
        Ok(true)
    } else if backend.scheme.eq_ignore_ascii_case("http") {
        Ok(false)
    } else {
        Err(ProxyError::Config(format!(
            "backend {} has scheme {:?}, which is neither http nor https",
            backend.address, backend.scheme
        )))
    }
}

/// `scheme://address` for a backend, with nothing after it.
fn base_uri(backend: &Backend) -> ProxyResult<Uri> {
    let scheme = if is_https(backend)? { "https" } else { "http" };
    format!("{scheme}://{}/", backend.address)
        .parse()
        .map_err(|e| ProxyError::Config(format!("invalid backend {}: {e}", backend.address)))
}

/// Check that a backend's TLS settings mean something, reading its CA file.
///
/// For configuration that is about to be used: a mistake found here is a
/// refusal that names it, where the same mistake found by a request is a 502.
pub(crate) fn check_backend_tls(backend: &Backend) -> ProxyResult<()> {
    if backend.tls.is_default() {
        return Ok(());
    }
    if !is_https(backend)? {
        return Err(ProxyError::Validation(format!(
            "backend {} has tls settings, but its scheme is http and nothing would be encrypted",
            backend.address
        )));
    }
    let BackendTls {
        ca_file,
        server_name,
    } = &backend.tls;
    if let Some(name) = server_name {
        parse_server_name(name)?;
    }
    if let Some(path) = ca_file {
        read_ca_file(path)?;
    }
    Ok(())
}

fn parse_server_name(name: &str) -> ProxyResult<ServerName<'static>> {
    ServerName::try_from(name.to_string()).map_err(|_| {
        ProxyError::Validation(format!(
            "{name:?} is not a valid tls server name for a backend"
        ))
    })
}

fn read_ca_file(path: &str) -> ProxyResult<CaFile> {
    let failed = |why: String| ProxyError::Tls(format!("CA file {path}: {why}"));
    let pem = std::fs::read(path).map_err(|e| failed(e.to_string()))?;
    let mut roots = RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut &pem[..]) {
        let cert = cert.map_err(|e| failed(e.to_string()))?;
        roots.add(cert).map_err(|e| failed(e.to_string()))?;
    }
    if roots.is_empty() {
        return Err(failed("no certificates found".into()));
    }
    Ok(CaFile {
        digest: Sha256::digest(&pem).into(),
        roots: Arc::new(roots),
    })
}

/// Opens connections to backends: TCP, and TLS over it where asked.
#[derive(Clone)]
pub(crate) struct BackendConnector {
    tcp: HttpConnector<BackendResolver>,
    tls: Option<Tls>,
    public_only: bool,
}

#[derive(Clone)]
struct Tls {
    connector: TlsConnector,
    server_name: Option<ServerName<'static>>,
    http2: bool,
}

impl BackendConnector {
    fn new(key: &ClientKey, ca: Option<&CaFile>) -> ProxyResult<Self> {
        let mut tcp = HttpConnector::new_with_resolver(BackendResolver {
            inner: GaiResolver::new(),
            public_only: key.public_only,
        });
        // Without this, Nagle batches small writes and, paired with delayed ACK
        // on the far side, adds latency to every small forwarded request. For a
        // tunnel it is worse than latency: frames the client sent separately
        // arrive together, which changes what a WebSocket peer does (Autobahn
        // 3.4).
        tcp.set_nodelay(true);
        // The scheme is acted on here, not by the TCP connector.
        tcp.enforce_http(false);

        let tls = match &key.tls {
            None => None,
            Some(settings) => {
                let roots = match ca {
                    Some(ca) => ca.roots.clone(),
                    None => Arc::new(RootCertStore {
                        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
                    }),
                };
                // The provider is named: both aws-lc-rs and ring are in the
                // tree, and rustls panics rather than choose between them.
                let mut config = ClientConfig::builder_with_provider(Arc::new(
                    rustls::crypto::aws_lc_rs::default_provider(),
                ))
                .with_safe_default_protocol_versions()
                .map_err(|e| ProxyError::Tls(e.to_string()))?
                .with_root_certificates(roots)
                .with_no_client_auth();
                // Offer what the backend is declared to speak and nothing
                // else. Offering both would let the backend choose a protocol
                // the client that owns this connection does not speak.
                config.alpn_protocols = vec![if key.http2 {
                    b"h2".to_vec()
                } else {
                    b"http/1.1".to_vec()
                }];
                Some(Tls {
                    connector: TlsConnector::from(Arc::new(config)),
                    server_name: settings
                        .server_name
                        .as_deref()
                        .map(parse_server_name)
                        .transpose()?,
                    http2: key.http2,
                })
            }
        };
        Ok(Self {
            tcp,
            tls,
            public_only: key.public_only,
        })
    }
}

impl Service<Uri> for BackendConnector {
    type Response = BackendIo;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<BackendIo, BoxError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        self.tcp.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let host = uri
            .host()
            .unwrap_or_default()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();

        // An address written as a literal is not looked up, so the resolver's
        // check does not see it.
        if let (true, Ok(ip)) = (self.public_only, host.parse::<IpAddr>()) {
            if is_forbidden_address(ip) {
                return Box::pin(async move { Err(not_public(&host).into()) });
            }
        }

        let connecting = self.tcp.call(uri);
        let tls = self.tls.clone();
        Box::pin(async move {
            let tcp = connecting.await?.into_inner();
            let Some(tls) = tls else {
                return Ok(BackendIo(TokioIo::new(Box::new(tcp))));
            };
            let name = match tls.server_name {
                Some(name) => name,
                None => parse_server_name(&host)?,
            };
            let stream = tls.connector.connect(name, tcp).await?;
            if tls.http2 && stream.get_ref().1.alpn_protocol() != Some(b"h2") {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "the backend is declared http_version = \"h2\" and did not negotiate it",
                )
                .into());
            }
            Ok(BackendIo(TokioIo::new(Box::new(stream))))
        })
    }
}

fn not_public(host: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{host} is not at a public address, and a tenant's backend has to be"),
    )
}

/// The system resolver, minus the addresses a tenant's backend may not be at.
///
/// The check is made here, on the addresses about to be connected to, because
/// a name checked when it was stored can resolve to anything by now.
#[derive(Clone)]
pub(crate) struct BackendResolver {
    inner: GaiResolver,
    public_only: bool,
}

impl Service<Name> for BackendResolver {
    type Response = std::vec::IntoIter<SocketAddr>;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, io::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, name: Name) -> Self::Future {
        let host = name.as_str().to_string();
        let public_only = self.public_only;
        let lookup = self.inner.call(name);
        Box::pin(async move {
            let mut addresses: Vec<SocketAddr> = lookup.await?.collect();
            if public_only {
                addresses.retain(|a| !is_forbidden_address(a.ip()));
                if addresses.is_empty() {
                    return Err(not_public(&host));
                }
            }
            Ok(addresses.into_iter())
        })
    }
}

/// A connected socket, with or without TLS over it.
pub(crate) trait Io: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}
pub(crate) type BoxedIo = Box<dyn Io>;

/// [`BoxedIo`] as hyper's client wants it.
pub(crate) struct BackendIo(TokioIo<BoxedIo>);

impl Connection for BackendIo {
    fn connected(&self) -> Connected {
        Connected::new()
    }
}

impl Read for BackendIo {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_read(cx, buf)
    }
}

impl Write for BackendIo {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write_vectored(cx, bufs)
    }
}

/// An error and everything that caused it, on one line, for the log.
///
/// hyper's client says "client error (Connect)" and leaves "invalid peer
/// certificate: UnknownIssuer" two sources down.
pub(crate) fn describe(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text.push_str(": ");
            text.push_str(&cause_text);
        }
        source = cause.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const CA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/testdata/ca.pem");

    fn backend(scheme: &str) -> Backend {
        Backend {
            id: None,
            address: "192.0.2.1:443".into(),
            scheme: scheme.into(),
            weight: 1,
            enabled: true,
            http_version: UpstreamHttpVersion::Http11,
            tls: BackendTls::default(),
            public_only: false,
        }
    }

    fn with_tls(ca_file: Option<&str>, server_name: Option<&str>) -> Backend {
        let mut backend = backend("https");
        backend.tls.ca_file = ca_file.map(Into::into);
        backend.tls.server_name = server_name.map(Into::into);
        backend
    }

    #[test]
    fn backends_that_verify_differently_do_not_share_a_pool() {
        // Same scheme, same address: hyper's own pool key could not tell any
        // of these apart.
        let mut h2 = with_tls(None, None);
        h2.http_version = UpstreamHttpVersion::H2c;
        let mut public = with_tls(None, None);
        public.public_only = true;
        let distinct = [
            with_tls(None, None),
            with_tls(Some(CA), None),
            with_tls(Some(CA), Some("a.test")),
            with_tls(Some(CA), Some("b.test")),
            h2,
            public,
        ];
        let clients = BackendClients::default();
        for backend in &distinct {
            clients.get(backend).unwrap();
            // The second time is the same client, not another.
            clients.get(backend).unwrap();
        }
        assert_eq!(clients.clients.read().len(), distinct.len());

        // And what no backend uses any more is dropped.
        clients.refresh(distinct[..2].iter());
        assert_eq!(clients.clients.read().len(), 2);
    }

    #[test]
    fn a_replaced_ca_file_is_a_different_client_and_a_lost_one_is_kept() {
        let path = std::env::temp_dir().join(format!("postrust-ca-{}.pem", uuid::Uuid::new_v4()));
        std::fs::copy(CA, &path).unwrap();
        let backend = with_tls(path.to_str(), None);
        let backends = std::slice::from_ref(&backend);
        let clients = BackendClients::default();
        let version = UpstreamHttpVersion::Http11;
        clients.refresh(backends.iter());
        let first = clients.key(&backend, version).unwrap().0;

        let other = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/testdata/selfsigned.pem");
        std::fs::copy(other, &path).unwrap();
        clients.refresh(backends.iter());
        let second = clients.key(&backend, version).unwrap().0;
        assert_ne!(first, second);

        std::fs::remove_file(&path).unwrap();
        clients.refresh(backends.iter());
        assert_eq!(clients.key(&backend, version).unwrap().0, second);
    }

    #[test]
    fn tls_settings_that_cannot_work_are_refused() {
        assert!(check_backend_tls(&with_tls(Some(CA), Some("a.test"))).is_ok());
        assert!(check_backend_tls(&with_tls(None, Some("192.0.2.1"))).is_ok());
        assert!(check_backend_tls(&with_tls(None, Some("not a name"))).is_err());
        assert!(check_backend_tls(&with_tls(Some("/no/such/ca.pem"), None)).is_err());
        // Not a certificate at all.
        let not_a_ca = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
        assert!(check_backend_tls(&with_tls(Some(not_a_ca), None)).is_err());

        let mut cleartext = with_tls(Some(CA), None);
        cleartext.scheme = "http".into();
        assert!(check_backend_tls(&cleartext).is_err());
    }

    #[tokio::test]
    async fn an_unusable_backend_is_an_error_and_not_cleartext() {
        let clients = BackendClients::default();
        assert!(clients.get(&backend("gopher")).is_err());
        assert!(clients.dial(&backend("gopher")).await.is_err());
        assert!(clients
            .get(&with_tls(Some("/no/such/ca.pem"), None))
            .is_err());
    }

    #[tokio::test]
    async fn a_public_only_backend_is_not_reached_at_a_private_address() {
        // A listener that is really there, so that only the check can refuse.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let clients = BackendClients::default();
        for host in ["127.0.0.1", "[::ffff:127.0.0.1]", "localhost", "127.1"] {
            let mut backend = backend("http");
            backend.address = format!("{host}:{port}");
            backend.public_only = true;
            let error = clients.dial(&backend).await.err().expect(host);
            // `127.1` is an address to some resolvers and an unknown name to
            // others; it must not connect either way.
            if host != "127.1" {
                assert!(
                    describe(&*error).contains("not at a public address"),
                    "{host}: {}",
                    describe(&*error)
                );
            }
            if host == "127.0.0.1" {
                backend.public_only = false;
                clients.dial(&backend).await.unwrap();
            }
        }
    }
}
