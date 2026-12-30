//! A backend that is the proxy itself, by one way round or another.

mod common;

use std::net::SocketAddr;

use common::{echoes, plain_backend, proxy, read_head, read_response, Proxy, WEBSOCKET};
use postrust_proxy::config::ProxyConfig;

/// Three ways to `next`: `/loop` comes back as it was, `/hidden` too while its
/// route meddles with the header that says so, and `/through` comes back as
/// what is left of the path, which `app` answers.
fn config(next: SocketAddr, app: SocketAddr) -> ProxyConfig {
    let upstream = |name: &str, address: SocketAddr| {
        format!(
            "[[upstreams]]\nname = \"{name}\"\n\
             [[upstreams.backends]]\naddress = \"{address}\"\nscheme = \"http\"\n\
             [upstreams.health_check]\nenabled = false\n"
        )
    };
    let route = |path: &str, upstream: &str, rest: &str| {
        format!(
            "[[routes]]\nname = \"{path}\"\nupstream = \"{upstream}\"\n{rest}\n\
             [routes.match]\npath = \"{path}\"\n"
        )
    };
    toml::from_str(
        &[
            upstream("next", next),
            upstream("app", app),
            route("/", "app", ""),
            route("/loop", "next", ""),
            route(
                "/hidden",
                "next",
                "add_headers = { cdn-loop = \"nobody\" }\nremove_headers = [\"cdn-loop\"]",
            ),
            route("/through", "next", "strip_path = true"),
        ]
        .concat(),
    )
    .expect("test config should parse")
}

/// A proxy whose `next` is `other`, or itself.
async fn serving(app: SocketAddr, other: Option<SocketAddr>) -> Proxy {
    let proxy = proxy(config(app, app)).await;
    let next = other.unwrap_or(proxy.addr);
    proxy.service.apply(config(next, app)).await;
    proxy
}

async fn ends(proxy: &Proxy) {
    for path in ["/loop", "/hidden"] {
        assert_eq!(proxy.get("h", path).await.0, 508, "{path}");
    }
    // Nor does naming the header for removal hide it.
    let mut named = proxy.send("h", "/loop", "Connection: cdn-loop\r\n").await;
    assert_eq!(read_response(&mut named).await.0, 508);
}

#[tokio::test]
async fn a_proxy_that_is_its_own_backend_refuses_the_request() {
    let app = plain_backend("app").await;
    let proxy = serving(app.addr, None).await;
    ends(&proxy).await;
    assert_eq!(proxy.get("h", "/").await, (200, "app".into()));
}

#[tokio::test]
async fn a_loop_through_two_proxies_ends_too() {
    let app = plain_backend("app").await;
    let a = serving(app.addr, None).await;
    let b = serving(app.addr, Some(a.addr)).await;
    a.service.apply(config(b.addr, app.addr)).await;
    ends(&a).await;
    ends(&b).await;
}

#[tokio::test]
async fn a_websocket_that_loops_is_not_opened() {
    let app = plain_backend("app").await;
    let proxy = serving(app.addr, None).await;
    let mut socket = proxy.send("h", "/loop", WEBSOCKET).await;
    let head = read_head(&mut socket).await.expect("no response");
    assert!(head.starts_with("HTTP/1.1 508"), "{head}");
}

/// Another domain on the same proxy is a backend like any other.
#[tokio::test]
async fn going_through_the_proxy_twice_is_not_a_loop() {
    let app = plain_backend("app").await;
    let proxy = serving(app.addr, None).await;
    assert_eq!(proxy.get("h", "/through").await, (200, "app".into()));
    let mut socket = proxy.send("h", "/through", WEBSOCKET).await;
    let head = read_head(&mut socket).await.expect("no response");
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    echoes(&mut socket, "hello").await;
}
