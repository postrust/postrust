//! TLS to backends, against backends that really speak it.
//!
//! Each test makes its own certificate authority, so nothing here is trusted
//! by the public roots -- which is what makes the default setting testable: a
//! backend with a private certificate and no `ca_file` has to be refused.

mod common;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{answer, echoes, proxy, read_head, read_response, WEBSOCKET};
use http_body_util::Full;
use postrust_proxy::config::ProxyConfig;
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_rustls::TlsAcceptor;

/// A certificate authority, and the PEM file that says to trust it.
struct Ca {
    issuer: Issuer<'static, KeyPair>,
    file: PathBuf,
}

impl Drop for Ca {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
    }
}

fn ca() -> Ca {
    let mut params = CertificateParams::new(vec![]).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(DnType::CommonName, uuid::Uuid::new_v4().to_string());
    let key = KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();
    let file = std::env::temp_dir().join(format!("postrust-test-{}.pem", uuid::Uuid::new_v4()));
    std::fs::write(&file, cert.pem()).unwrap();
    Ca {
        issuer: Issuer::new(params, key),
        file,
    }
}

impl Ca {
    fn path(&self) -> String {
        // Forward slashes, so that it can go in a TOML string on Windows too.
        self.file.to_str().unwrap().replace('\\', "/")
    }
}

/// What a TLS backend saw.
#[derive(Default)]
struct Seen {
    /// SNI and the negotiated protocol, per completed handshake.
    handshakes: Mutex<Vec<(Option<String>, Option<String>)>>,
    checks: AtomicUsize,
}

struct Backend {
    addr: SocketAddr,
    seen: Arc<Seen>,
}

/// A backend with a certificate for `name` from `ca`, offering `alpn`.
async fn tls_backend(ca: &Ca, name: &str, alpn: &[&str], expired: bool) -> Backend {
    let mut params = CertificateParams::new(vec![name.to_string()]).unwrap();
    if expired {
        params.not_before = rcgen::date_time_ymd(2020, 1, 1);
        params.not_after = rcgen::date_time_ymd(2021, 1, 1);
    }
    let key = KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, &ca.issuer).unwrap();
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![cert.der().clone()],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
    )
    .unwrap();
    config.alpn_protocols = alpn.iter().map(|p| p.as_bytes().to_vec()).collect();
    let acceptor = TlsAcceptor::from(Arc::new(config));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Seen::default());
    let for_task = seen.clone();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let (acceptor, seen) = (acceptor.clone(), for_task.clone());
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let session = tls.get_ref().1;
                let protocol = session
                    .alpn_protocol()
                    .map(|p| String::from_utf8_lossy(p).into_owned());
                let h2 = protocol.as_deref() == Some("h2");
                seen.handshakes
                    .lock()
                    .unwrap()
                    .push((session.server_name().map(Into::into), protocol));
                if h2 {
                    let service =
                        hyper::service::service_fn(|request: http::Request<_>| async move {
                            let _: &hyper::body::Incoming = request.body();
                            Ok::<_, std::convert::Infallible>(http::Response::new(Full::new(
                                bytes::Bytes::from(format!("{:?}", request.version())),
                            )))
                        });
                    let _ = hyper::server::conn::http2::Builder::new(
                        hyper_util::rt::TokioExecutor::new(),
                    )
                    .serve_connection(hyper_util::rt::TokioIo::new(tls), service)
                    .await;
                } else {
                    answer(tls, "over tls", &Notify::new(), &seen.checks).await;
                }
            });
        }
    });
    Backend { addr, seen }
}

/// A config of one route and upstream per `(path, backend settings)`.
fn config(upstreams: &[(&str, String)]) -> ProxyConfig {
    let mut toml_src = String::from("[server]\n");
    for (name, backend) in upstreams {
        toml_src += &format!(
            "[[routes]]\nname = \"{name}\"\nupstream = \"{name}\"\nmatch = {{ path = \"/{name}\" }}\n\
             [[upstreams]]\nname = \"{name}\"\nhealth_check = {{ enabled = false }}\n\
             [[upstreams.backends]]\nscheme = \"https\"\n{backend}\n"
        );
    }
    let config: ProxyConfig = toml::from_str(&toml_src).expect("test config should parse");
    config.validate().expect("test config should be valid");
    config
}

/// A refusal says nothing of why, and no request reached the backend.
fn assert_refused((status, body): (u16, String), backend: &Backend) {
    assert_eq!(status, 502, "{body}");
    for detail in ["certificate", "tls", "127.0.0.1", "issuer"] {
        assert!(!body.to_ascii_lowercase().contains(detail), "{body}");
    }
    // The handshake may complete on the backend's side before the proxy has
    // looked at the certificate; what it may not do is answer anything.
    assert_eq!(backend.seen.checks.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_backend_is_verified_against_its_ca_and_its_server_name() {
    let ca = ca();
    let by_name = tls_backend(&ca, "backend.internal", &["h2", "http/1.1"], false).await;
    let by_ip = tls_backend(&ca, "127.0.0.1", &[], false).await;
    let proxy = proxy(config(&[
        (
            "name",
            format!(
                "address = \"{}\"\ntls = {{ ca_file = \"{}\", server_name = \"backend.internal\" }}",
                by_name.addr,
                ca.path()
            ),
        ),
        (
            "ip",
            format!(
                "address = \"{}\"\ntls = {{ ca_file = \"{}\" }}",
                by_ip.addr,
                ca.path()
            ),
        ),
    ]))
    .await;

    for path in ["/name", "/ip"] {
        assert_eq!(proxy.get("test", path).await, (200, "over tls".into()));
    }
    // The configured name is what was asked for, and only the protocol the
    // proxy is about to speak was offered, though the backend prefers h2.
    assert_eq!(
        *by_name.seen.handshakes.lock().unwrap(),
        [(Some("backend.internal".into()), Some("http/1.1".into()))]
    );
    // A backend that knows nothing of ALPN is still an HTTP/1.1 one.
    assert_eq!(*by_ip.seen.handshakes.lock().unwrap(), [(None, None)]);
}

#[tokio::test]
async fn a_certificate_that_does_not_verify_is_a_502() {
    let ours = ca();
    let other = ca();
    let good = tls_backend(&ours, "backend.internal", &[], false).await;
    let expired = tls_backend(&ours, "backend.internal", &[], true).await;
    let tls = |ca: &Ca, name: &str| {
        format!(
            "tls = {{ ca_file = \"{}\", server_name = \"{name}\" }}",
            ca.path()
        )
    };
    let proxy = proxy(config(&[
        // No CA file: the public roots, which have not heard of ours.
        (
            "public",
            format!(
                "address = \"{}\"\ntls = {{ server_name = \"backend.internal\" }}",
                good.addr
            ),
        ),
        (
            "other-ca",
            format!(
                "address = \"{}\"\n{}",
                good.addr,
                tls(&other, "backend.internal")
            ),
        ),
        (
            "wrong-name",
            format!(
                "address = \"{}\"\n{}",
                good.addr,
                tls(&ours, "elsewhere.internal")
            ),
        ),
        // The name it has to be for is the address, unless told otherwise.
        (
            "no-name",
            format!(
                "address = \"{}\"\ntls = {{ ca_file = \"{}\" }}",
                good.addr,
                ours.path()
            ),
        ),
        (
            "expired",
            format!(
                "address = \"{}\"\n{}",
                expired.addr,
                tls(&ours, "backend.internal")
            ),
        ),
        (
            "good",
            format!(
                "address = \"{}\"\n{}",
                good.addr,
                tls(&ours, "backend.internal")
            ),
        ),
    ]))
    .await;

    // First, so that there is an open, verified connection to the same address
    // for the others to be wrongly given.
    assert_eq!(proxy.get("test", "/good").await.0, 200);
    for path in ["/public", "/other-ca", "/wrong-name", "/no-name"] {
        assert_refused(proxy.get("test", path).await, &good);
        // An upgrade is dialled separately, and verified all the same.
        let mut stream = proxy.send("test", path, WEBSOCKET).await;
        assert_refused(read_response(&mut stream).await, &good);
    }
    assert_refused(proxy.get("test", "/expired").await, &expired);
    assert_eq!(proxy.get("test", "/good").await.0, 200);
}

#[tokio::test]
async fn a_cleartext_backend_declared_https_is_a_502() {
    // As a web server does with a ClientHello: a 400, and not in TLS.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut hello = [0u8; 4096];
            let _ = stream.read(&mut hello).await;
            let _ = stream
                .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
                .await;
        }
    });
    let proxy = proxy(config(&[("up", format!("address = \"{}\"", addr))])).await;
    assert_eq!(proxy.get("test", "/up").await.0, 502);
}

#[tokio::test]
async fn http2_is_negotiated_or_refused() {
    let ca = ca();
    let h2 = tls_backend(&ca, "127.0.0.1", &["http/1.1", "h2"], false).await;
    let h1 = tls_backend(&ca, "127.0.0.1", &["http/1.1"], false).await;
    // Says nothing about ALPN, so the handshake succeeds with no protocol.
    let silent = tls_backend(&ca, "127.0.0.1", &[], false).await;
    let backend = |b: &Backend| {
        format!(
            "address = \"{}\"\nhttp_version = \"h2\"\ntls = {{ ca_file = \"{}\" }}",
            b.addr,
            ca.path()
        )
    };
    let proxy = proxy(config(&[
        ("h2", backend(&h2)),
        ("h1", backend(&h1)),
        ("silent", backend(&silent)),
    ]))
    .await;

    assert_eq!(
        proxy.get("test", "/h2").await,
        (200, "HTTP/2.0".to_string())
    );
    assert_eq!(proxy.get("test", "/h1").await.0, 502);
    assert_eq!(proxy.get("test", "/silent").await.0, 502);

    // The WebSocket handshake is HTTP/1.1's, so that is what is negotiated for
    // one even here.
    let mut tunnel = proxy.send("test", "/h2", WEBSOCKET).await;
    assert!(read_head(&mut tunnel).await.unwrap().contains(" 101 "));
    echoes(&mut tunnel, "over http/1.1").await;
}

#[tokio::test]
async fn a_websocket_is_tunnelled_over_tls() {
    let ca = ca();
    let backend = tls_backend(&ca, "backend.internal", &["http/1.1"], false).await;
    let proxy = proxy(config(&[(
        "ws",
        format!(
            "address = \"{}\"\ntls = {{ ca_file = \"{}\", server_name = \"backend.internal\" }}",
            backend.addr,
            ca.path()
        ),
    )]))
    .await;

    let mut tunnel = proxy.send("test", "/ws", WEBSOCKET).await;
    assert!(read_head(&mut tunnel).await.unwrap().contains(" 101 "));
    echoes(&mut tunnel, "one").await;
    echoes(&mut tunnel, "two").await;
    assert_eq!(backend.seen.handshakes.lock().unwrap().len(), 1);
}

/// A check that did not verify would keep the second backend in rotation, and
/// half of all requests would fail.
#[tokio::test]
async fn health_checks_verify_what_requests_do() {
    let ours = ca();
    let other = ca();
    let good = tls_backend(&ours, "127.0.0.1", &[], false).await;
    let bad = tls_backend(&other, "127.0.0.1", &[], false).await;
    let config: ProxyConfig = toml::from_str(&format!(
        r#"
[server]
[[routes]]
name = "r"
upstream = "u"
[routes.match]
path = "/"
[[upstreams]]
name = "u"
[upstreams.health_check]
interval_secs = 1
timeout_secs = 1
unhealthy_threshold = 1
[[upstreams.backends]]
address = "{}"
scheme = "https"
tls = {{ ca_file = "{ca}" }}
[[upstreams.backends]]
address = "{}"
scheme = "https"
tls = {{ ca_file = "{ca}" }}
"#,
        good.addr,
        bad.addr,
        ca = ours.path(),
    ))
    .unwrap();
    let upstream = config.upstreams[0].clone();
    let id = |n: usize| upstream.resolved_backend_id(&upstream.backends[n]);
    let proxy = proxy(config).await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while proxy.health.is_healthy(id(1)) || good.seen.checks.load(Ordering::SeqCst) == 0 {
        assert!(tokio::time::Instant::now() < deadline, "never checked");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(proxy.health.is_healthy(id(0)));
    let error = proxy.health.get_health(id(1)).unwrap().last_error.unwrap();
    assert!(error.contains("certificate"), "{error}");
    for _ in 0..6 {
        assert_eq!(proxy.get("test", "/x").await.0, 200);
    }
}
