// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! MIK-11536 row 11536.2: the impersonating client's jar refuses a `Domain`
//! that is a public suffix.

use std::net::SocketAddr;
use std::sync::Arc;

use super::SuffixGuardedJar;

/// A local server that answers once with a suffix `Domain` and a registrable one.
async fn serve_two_cookies() -> SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port");
    let addr = listener.local_addr().expect("an address");
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut head = [0u8; 2048];
        let _ = socket.read(&mut head).await;
        let reply = "HTTP/1.1 200 OK\r\n\
                     Set-Cookie: sid=1; Domain=co.uk; Path=/\r\n\
                     Set-Cookie: ok=1; Domain=example.co.uk; Path=/\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = socket.write_all(reply.as_bytes()).await;
    });
    addr
}

#[allow(
    clippy::disallowed_methods,
    reason = "a test client with the same cookie provider as the impersonation client"
)]
#[tokio::test]
async fn the_impersonating_clients_jar_drops_a_suffix_domain_a_server_sets() {
    let addr = serve_two_cookies().await;
    let jar = Arc::new(rquest::cookie::Jar::default());
    let client = rquest::Client::builder()
        .cookie_provider(Arc::new(SuffixGuardedJar(Arc::clone(&jar))))
        .no_proxy()
        .resolve("shop.example.co.uk", addr)
        .build()
        .expect("the client");
    client
        .get(format!("http://shop.example.co.uk:{}/", addr.port()))
        .send()
        .await
        .expect("the answer");
    let names: Vec<String> = jar
        .get_all()
        .map(|cookie| cookie.name().to_owned())
        .collect();
    assert!(
        names.iter().any(|name| name == "ok"),
        "the registrable domain is kept: {names:?}"
    );
    assert!(
        !names.iter().any(|name| name == "sid"),
        "the suffix domain was stored: {names:?}"
    );
}
