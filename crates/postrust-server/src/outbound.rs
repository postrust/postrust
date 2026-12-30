//! The HTTP requests this server makes to somebody else's, and the addresses
//! it may make them to.
//!
//! A webhook, an action's handler, a remote schema: each is a URL somebody
//! configured, and the server connects to it from inside the network it runs
//! in. Where the operator wrote the URL that is as it should be, and an
//! internal service is the normal thing to name. Where somebody else did -- a
//! tenant of a hosted server -- it lets them reach what only the server can:
//! a database with no password, a neighbour, the cloud's metadata service at
//! `169.254.169.254` with the machine's credentials in it.
//!
//! `PGRST_OUTBOUND_DENY_PRIVATE` refuses those, and this is the one place it
//! is enforced. Every client that sends to a configured URL is a [`Client`],
//! and with the setting on one:
//!
//! - **looks names up itself** and drops every address that is not
//!   [public](is_public) before connecting. In the resolver and not in a
//!   lookup made beforehand: a name can resolve to something else the second
//!   time, and does where somebody wants it to. A name with a public address
//!   and a private one is connected to at the public one alone.
//! - **checks a host that is already an address**, which no resolver is asked
//!   about. As the URL parser reads it: `http://2130706433/`,
//!   `http://0x7f.1/` and `http://127.1/` are all `127.0.0.1` by then.
//! - **uses no proxy.** Through one, the only name looked up here is the
//!   proxy's, and the proxy connects to whatever it is asked to.
//!
//! A redirect is not this module's to follow: no client here is built to
//! follow one, and the JWKS code, which goes on to the same host itself, sends
//! each request through here.
//!
//! What it does not know is what is public and yet not meant to be reached:
//! another machine of the operator's, say. A firewall says that.

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::{Request, RequestBuilder, Response, Url};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// The setting this module is about.
const DENY_PRIVATE_VAR: &str = "PGRST_OUTBOUND_DENY_PRIVATE";

/// A request was not made, because the address is not public.
///
/// Says neither the address nor the name that resolved to it: this text can
/// end up in front of whoever configured the URL, and would tell them what is
/// where on the network they were kept out of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the address is not a public one, and PGRST_OUTBOUND_DENY_PRIVATE is set")]
#[non_exhaustive]
pub struct Refused;

/// Why a request had no answer.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The URL names an address that may not be connected to.
    #[error(transparent)]
    Refused(#[from] Refused),
    /// Anything else, a name that resolves to such an address included; see
    /// [`Error::is_refused`].
    #[error(transparent)]
    Request(#[from] reqwest::Error),
}

impl Error {
    /// Whether the address policy is what stopped the request.
    pub fn is_refused(&self) -> bool {
        let mut cause: Option<&(dyn std::error::Error + 'static)> = match self {
            Error::Refused(_) => return true,
            Error::Request(e) => Some(e),
        };
        while let Some(e) = cause {
            if e.is::<Refused>() {
                return true;
            }
            cause = e.source();
        }
        false
    }

    /// Whether there was no answer in time.
    pub fn is_timeout(&self) -> bool {
        matches!(self, Error::Request(e) if e.is_timeout())
    }

    /// Whether no connection was made, a refusal included.
    pub fn is_connect(&self) -> bool {
        match self {
            Error::Refused(_) => true,
            Error::Request(e) => e.is_connect(),
        }
    }

    /// What went wrong, with the causes reqwest keeps behind its own summary,
    /// and without the URL, which may hold a credential. For a log.
    pub fn describe(self) -> String {
        let e = match self {
            Error::Refused(refused) => return refused.to_string(),
            Error::Request(e) => e.without_url(),
        };
        let mut message = e.to_string();
        let mut source = std::error::Error::source(&e);
        while let Some(cause) = source {
            message.push_str(": ");
            message.push_str(&cause.to_string());
            source = cause.source();
        }
        message
    }
}

/// An HTTP client that connects only where the server may. Cheap to clone, and
/// a clone shares the original's setting.
///
/// For a plugin's requests to a configured URL. Make one where the plugin is
/// made, and give it the application's setting in
/// [`Plugin::init`](crate::Plugin::init):
///
/// ```no_run
/// # fn run(ctx: &postrust_server::PluginContext) -> Result<(), reqwest::Error> {
/// use postrust_server::outbound::Client;
///
/// let client = Client::new(|| {
///     reqwest::Client::builder().redirect(reqwest::redirect::Policy::none())
/// })?;
/// client.deny_private(ctx.state.config.outbound_deny_private);
/// # Ok(())
/// # }
/// ```
///
/// Until it is told, it goes by the environment, so that one used without an
/// application has the setting too.
#[derive(Debug, Clone)]
pub struct Client {
    /// Connects anywhere, as reqwest does.
    any: reqwest::Client,
    /// Connects to public addresses.
    public: reqwest::Client,
    deny: Arc<AtomicBool>,
}

impl Client {
    /// A client built from what `builder` returns, which is asked twice: once
    /// for a client that connects anywhere and once for one that does not.
    /// It should follow no redirect; see the module's documentation.
    pub fn new(builder: impl Fn() -> reqwest::ClientBuilder) -> Result<Self, reqwest::Error> {
        Self::with_lookup(builder, Arc::new(look_up))
    }

    fn with_lookup(
        builder: impl Fn() -> reqwest::ClientBuilder,
        lookup: Arc<Lookup>,
    ) -> Result<Self, reqwest::Error> {
        Ok(Client {
            any: builder().build()?,
            public: builder()
                .no_proxy()
                .dns_resolver(Arc::new(PublicOnly(lookup)))
                .build()?,
            deny: Arc::new(AtomicBool::new(denied_by_environment())),
        })
    }

    /// Whether to refuse addresses that are not public, for this client and
    /// every clone of it.
    pub fn deny_private(&self, deny: bool) {
        self.deny.store(deny, Ordering::Relaxed);
    }

    /// What to make a request with. Send it with [`Client::send`] and not by
    /// itself, which would leave the address in its URL unchecked.
    pub fn requests(&self) -> &reqwest::Client {
        match self.deny.load(Ordering::Relaxed) {
            true => &self.public,
            false => &self.any,
        }
    }

    /// Refuse `url` if its host is an address that may not be connected to.
    /// One that is a name is only looked up when a request is made.
    pub fn check(&self, url: &Url) -> Result<(), Refused> {
        if !self.deny.load(Ordering::Relaxed) {
            return Ok(());
        }
        // The parser has made an address of anything that is one, however it
        // was spelled, and puts brackets around IPv6.
        let host = url.host_str().unwrap_or_default();
        match host.trim_matches(['[', ']']).parse::<IpAddr>() {
            Ok(address) if !is_public(address) => Err(Refused),
            _ => Ok(()),
        }
    }

    /// Send a request, if it may be.
    pub async fn send(&self, request: RequestBuilder) -> Result<Response, Error> {
        self.execute(request.build()?).await
    }

    /// As [`Client::send`], for a request already built.
    pub async fn execute(&self, request: Request) -> Result<Response, Error> {
        self.check(request.url())?;
        Ok(self.requests().execute(request).await?)
    }
}

/// The setting as the environment has it. A value that cannot be read is a
/// configuration error where the configuration is read; here it is taken for
/// the stricter of the two.
fn denied_by_environment() -> bool {
    let Ok(value) = std::env::var(DENY_PRIVATE_VAR) else {
        return false;
    };
    postrust_core::AppConfig::try_from_vars([(DENY_PRIVATE_VAR, value)])
        .map_or(true, |config| config.outbound_deny_private)
}

/// Say that a proxy in the environment is not used, where one is set and
/// addresses are refused.
pub(crate) fn warn_of_proxies() {
    let set = ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"]
        .into_iter()
        .filter(|name| {
            [name.to_string(), name.to_ascii_lowercase()]
                .iter()
                .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
        })
        .collect::<Vec<_>>();
    if !set.is_empty() {
        tracing::warn!(
            "{} is set and not used for webhooks and the like, because {DENY_PRIVATE_VAR} is on \
             and a proxy would connect to addresses this server refuses",
            set.join(", ")
        );
    }
}

// ---------------------------------------------------------------------------
// Looking names up.
// ---------------------------------------------------------------------------

type Found = Pin<Box<dyn Future<Output = std::io::Result<Vec<SocketAddr>>> + Send>>;
type Lookup = dyn Fn(String) -> Found + Send + Sync;

/// As reqwest does without a resolver of its own. The port is the URL's.
fn look_up(name: String) -> Found {
    Box::pin(async move { Ok(tokio::net::lookup_host((name, 0)).await?.collect()) })
}

/// Resolves a name to its public addresses, and to no other.
struct PublicOnly(Arc<Lookup>);

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        let found = (self.0)(name.as_str().to_string());
        Box::pin(async move { Ok(Box::new(public(found.await?)?.into_iter()) as Addrs) })
    }
}

fn public(mut found: Vec<SocketAddr>) -> Result<Vec<SocketAddr>, Refused> {
    let any = !found.is_empty();
    found.retain(|address| is_public(address.ip()));
    match any && found.is_empty() {
        true => Err(Refused),
        false => Ok(found),
    }
}

// ---------------------------------------------------------------------------
// Which addresses are public.
// ---------------------------------------------------------------------------

/// Whether an address is one on the public internet.
///
/// Not public are those IANA's special-purpose registries reserve: loopback,
/// private (RFC 1918), link-local, carrier-grade NAT, unspecified, multicast,
/// broadcast, documentation, benchmarking and what is kept for later. In IPv6,
/// all but `2000::/3`, and what is reserved in that. An IPv6 address that
/// stands for an IPv4 one (IPv4-mapped, NAT64 and 6to4) is as public as that
/// one is.
///
/// NAT64 is recognised by its well-known prefix, `64:ff9b::/96`. A network
/// with a prefix of its own has to refuse those addresses itself.
pub fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_v4(address),
        IpAddr::V6(address) => is_public_v6(address),
    }
}

fn is_public_v4(address: Ipv4Addr) -> bool {
    let reserved = match address.octets() {
        // "This network", private, loopback.
        [0 | 10 | 127, ..] => true,
        // Carrier-grade NAT, 100.64.0.0/10. Clouds have services here too.
        [100, b, ..] => b & 0xc0 == 64,
        // Link-local, with the metadata service.
        [169, 254, ..] => true,
        // Private.
        [172, b, ..] => b & 0xf0 == 16,
        [192, 168, ..] => true,
        // Protocol assignments, documentation, and what 6to4 relays had.
        [192, 0, 0 | 2, _] | [192, 88, 99, _] => true,
        // Benchmarking, 198.18.0.0/15.
        [198, 18 | 19, ..] => true,
        // Documentation.
        [198, 51, 100, _] | [203, 0, 113, _] => true,
        // Azure's metadata and DNS service. From a public range, and the same
        // address inside every virtual network.
        [168, 63, 129, 16] => true,
        // Multicast, reserved, broadcast.
        [224..=255, ..] => true,
        _ => false,
    };
    !reserved
}

fn is_public_v6(address: Ipv6Addr) -> bool {
    let segments = address.segments();
    let v4 = |high: u16, low: u16| {
        let ([a, b], [c, d]) = (high.to_be_bytes(), low.to_be_bytes());
        is_public_v4(Ipv4Addr::new(a, b, c, d))
    };
    match segments {
        // IPv4-mapped.
        [0, 0, 0, 0, 0, 0xffff, high, low] => v4(high, low),
        // NAT64.
        [0x64, 0xff9b, 0, 0, 0, 0, high, low] => v4(high, low),
        // 6to4.
        [0x2002, high, low, ..] => v4(high, low),
        // Protocol assignments, 2001::/23, Teredo among them: it has an IPv4
        // address in it as well, and nothing is served over it.
        [0x2001, b, ..] if b < 0x200 => false,
        // Documentation, 2001:db8::/32 and 3fff::/20.
        [0x2001, 0xdb8, ..] => false,
        [0x3fff, b, ..] if b < 0x1000 => false,
        // Global unicast. The rest is loopback, unspecified, unique local,
        // link-local, multicast, or not given out.
        [first, ..] => first & 0xe000 == 0x2000,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn all(addresses: &[&str], expected: bool) {
        for written in addresses {
            let address: IpAddr = written.parse().unwrap();
            assert_eq!(is_public(address), expected, "{written}");
        }
    }

    #[test]
    fn reserved_ipv4_is_not_public_to_its_last_address() {
        all(
            &[
                "0.0.0.0",
                "0.255.255.255",
                "10.0.0.0",
                "10.255.255.255",
                "100.64.0.0",
                "100.100.100.200",
                "100.127.255.255",
                "127.0.0.1",
                "127.255.255.255",
                "168.63.129.16",
                "169.254.0.0",
                "169.254.169.254",
                "169.254.255.255",
                "172.16.0.0",
                "172.31.255.255",
                "192.0.0.0",
                "192.0.0.192",
                "192.0.2.1",
                "192.88.99.1",
                "192.168.0.0",
                "192.168.255.255",
                "198.18.0.0",
                "198.19.255.255",
                "198.51.100.1",
                "203.0.113.1",
                "224.0.0.1",
                "239.255.255.255",
                "240.0.0.0",
                "255.255.255.255",
            ],
            false,
        );
    }

    #[test]
    fn what_is_beside_a_reserved_range_is_public() {
        all(
            &[
                "1.0.0.0",
                "1.1.1.1",
                "9.255.255.255",
                "11.0.0.0",
                "100.63.255.255",
                "100.128.0.0",
                "126.255.255.255",
                "128.0.0.0",
                "168.63.129.15",
                "169.253.255.255",
                "169.255.0.0",
                "172.15.255.255",
                "172.32.0.0",
                "192.0.1.0",
                "192.0.3.0",
                "192.167.255.255",
                "192.169.0.0",
                "198.17.255.255",
                "198.20.0.0",
                "223.255.255.255",
            ],
            true,
        );
    }

    #[test]
    fn ipv6_is_public_only_where_it_is_given_out() {
        all(
            &[
                "::",
                "::1",
                // IPv4-compatible, which nothing uses.
                "::127.0.0.1",
                "::8.8.8.8",
                // IPv4-translated.
                "::ffff:0:8.8.8.8",
                "64:ff9b:1::1",
                "100::1",
                "2001::1",
                "2001:0:7f00:1::",
                "2001:2::1",
                "2001:1ff::1",
                "2001:db8::1",
                "3fff::1",
                "3fff:fff::1",
                "4000::1",
                "5f00::1",
                "fc00::1",
                "fd00:ec2::254",
                "fe80::1",
                "fec0::1",
                "ff02::1",
                "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            ],
            false,
        );
        all(
            &[
                "2001:200::1",
                "2001:4860:4860::8888",
                "2606:4700:4700::1111",
                "2a01:4f8::1",
                "3fff:1000::1",
            ],
            true,
        );
    }

    #[test]
    fn an_ipv6_address_standing_for_an_ipv4_one_is_as_public_as_it() {
        for (v4, public) in [
            ("127.0.0.1", false),
            ("10.1.2.3", false),
            ("169.254.169.254", false),
            ("100.64.0.1", false),
            ("8.8.8.8", true),
        ] {
            let [a, b, c, d] = v4.parse::<Ipv4Addr>().unwrap().octets();
            let six_to_four = format!("2002:{a:02x}{b:02x}:{c:02x}{d:02x}::1");
            for written in [
                format!("::ffff:{v4}"),
                format!("64:ff9b::{v4}"),
                six_to_four,
            ] {
                assert_eq!(is_public(written.parse().unwrap()), public, "{written}");
            }
        }
    }

    fn builder() -> reqwest::ClientBuilder {
        reqwest::Client::builder().redirect(reqwest::redirect::Policy::none())
    }

    fn denying() -> Client {
        let client = Client::new(builder).unwrap();
        client.deny_private(true);
        client
    }

    #[test]
    fn an_address_is_refused_however_it_is_spelled() {
        let client = denying();
        for written in [
            "http://127.0.0.1/",
            "http://127.0.0.1./",
            "http://127.1/",
            "http://2130706433/",
            "http://0x7f000001/",
            "http://0x7f.1/",
            "http://0177.0.0.1/",
            "http://0/",
            "http://%31%32%37.0.0.1/",
            "http://１２７.０.０.１/",
            "http://user:pw@127.0.0.1:8080/x",
            "https://169.254.169.254/latest/meta-data/",
            "http://0xa9fea9fe/",
            "http://[::1]/",
            "http://[::]/",
            "http://[0:0:0:0:0:0:0:1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:7f00:1]/",
            "http://[64:ff9b::10.0.0.1]/",
            "http://[2002:7f00:1::]/",
            "http://[fd00:ec2::254]/",
        ] {
            let url = Url::parse(written).unwrap();
            assert_eq!(client.check(&url), Err(Refused), "{written}");
        }
        for written in [
            "http://1.1.1.1/",
            "http://[2606:4700:4700::1111]/",
            // Names are for the resolver.
            "http://localhost/",
            "http://127.0.0.1.example.com/",
        ] {
            assert_eq!(client.check(&Url::parse(written).unwrap()), Ok(()));
        }
        client.deny_private(false);
        let loopback = Url::parse("http://127.0.0.1/").unwrap();
        assert_eq!(client.check(&loopback), Ok(()));
    }

    #[test]
    fn a_name_keeps_only_its_public_addresses() {
        let at = |ip: &str| SocketAddr::new(ip.parse().unwrap(), 0);
        let mixed = vec![
            at("10.0.0.1"),
            at("1.1.1.1"),
            at("::1"),
            at("2606:4700:4700::1111"),
            at("::ffff:192.168.0.1"),
        ];
        assert_eq!(
            public(mixed),
            Ok(vec![at("1.1.1.1"), at("2606:4700:4700::1111")])
        );
        assert_eq!(public(vec![at("127.0.0.1"), at("::1")]), Err(Refused));
        // No address at all is the resolver's news and not a refusal.
        assert_eq!(public(vec![]), Ok(vec![]));
    }

    /// A server on loopback, and how many connections it was sent.
    async fn listener() -> (u16, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let count = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&count);
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                counted.fetch_add(1, Ordering::SeqCst);
                let _ = stream.read(&mut [0; 4096]).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n")
                    .await;
            }
        });
        (port, count)
    }

    #[tokio::test]
    async fn a_name_that_resolves_to_loopback_is_refused_and_not_connected_to() {
        let (port, connections) = listener().await;
        let client = Client::new(builder).unwrap();
        client.deny_private(false);
        let get = |url: &str| client.requests().get(url);
        for (url, connected) in [
            (format!("http://localhost:{port}/"), 1),
            (format!("http://127.0.0.1:{port}/"), 2),
        ] {
            client.deny_private(false);
            assert_eq!(client.send(get(&url)).await.unwrap().status(), 204);
            assert_eq!(connections.load(Ordering::SeqCst), connected);

            client.deny_private(true);
            let refused = client.send(get(&url)).await.unwrap_err();
            assert!(refused.is_refused() && refused.is_connect(), "{refused:?}");
            let said = refused.describe();
            assert!(said.contains(DENY_PRIVATE_VAR), "{said}");
            assert!(!said.contains("127.0.0.1") && !said.contains("::1"));
            assert_eq!(connections.load(Ordering::SeqCst), connected);
        }
    }

    /// A request made before the setting was known is sent under it.
    #[tokio::test]
    async fn a_request_is_sent_by_the_client_in_force_when_it_is_sent() {
        let (port, connections) = listener().await;
        let client = Client::new(builder).unwrap();
        client.deny_private(false);
        let request = client.requests().get(format!("http://localhost:{port}/"));
        client.clone().deny_private(true);
        assert!(client.send(request).await.unwrap_err().is_refused());
        assert_eq!(connections.load(Ordering::SeqCst), 0);
    }

    /// DNS rebinding: a name that was public when somebody looked, and is not
    /// when it is connected to.
    #[tokio::test]
    async fn a_name_is_judged_by_the_lookup_that_is_connected_to() {
        let (port, connections) = listener().await;
        let lookups = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&lookups);
        let lookup = move |_: String| -> Found {
            let nth = counted.fetch_add(1, Ordering::SeqCst);
            let ip = if nth == 0 { "1.1.1.1" } else { "127.0.0.1" };
            let address = SocketAddr::new(ip.parse().unwrap(), 0);
            Box::pin(async move { Ok(vec![address]) })
        };
        let first = lookup("rebind.example".into()).await.unwrap();
        assert!(public(first).is_ok());

        let client = Client::with_lookup(builder, Arc::new(lookup)).unwrap();
        client.deny_private(true);
        let request = client
            .requests()
            .get(format!("http://rebind.example:{port}/"));
        let refused = client.send(request).await.unwrap_err();
        assert!(refused.is_refused(), "{refused:?}");
        assert_eq!(lookups.load(Ordering::SeqCst), 2);
        assert_eq!(connections.load(Ordering::SeqCst), 0);
    }

    /// The proxy is on loopback and is not connected to, though the client is
    /// built to use it: with one, only the proxy's name is looked up here.
    #[tokio::test]
    async fn a_proxy_is_not_used_where_addresses_are_refused() {
        let (port, connections) = listener().await;
        let proxied = move || {
            let proxy = reqwest::Proxy::all(format!("http://127.0.0.1:{port}")).unwrap();
            builder().proxy(proxy)
        };
        let client = Client::new(proxied).unwrap();
        let url = "http://localhost:1/";
        client.deny_private(false);
        let through = client.send(client.requests().get(url)).await.unwrap();
        assert_eq!(through.status(), 204);
        assert_eq!(connections.load(Ordering::SeqCst), 1);

        client.deny_private(true);
        let refused = client.send(client.requests().get(url)).await.unwrap_err();
        assert!(refused.is_refused(), "{refused:?}");
        assert_eq!(connections.load(Ordering::SeqCst), 1);
    }
}
