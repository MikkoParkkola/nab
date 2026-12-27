// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11536 row 11536.2: the client's own cookie jar refuses a `Domain` that is
//! a public suffix, as a named session's jar does.

use std::net::SocketAddr;
use std::sync::Arc;

use reqwest::cookie::CookieStore as _;
use url::Url;

use super::{Hop, TransportMode, TransportSpec, new_jar, random_profile};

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

#[tokio::test]
async fn the_clients_own_jar_drops_a_suffix_domain_a_server_sets() {
    let addr = serve_two_cookies().await;
    let site = Url::parse(&format!("http://shop.example.co.uk:{}/", addr.port())).expect("a URL");
    let spec = TransportSpec::new(
        random_profile().to_headers(),
        TransportMode::Http2Adaptive,
        None,
    );
    let jar = new_jar();
    let client = spec
        .build(
            reqwest::redirect::Policy::none(),
            Some(Arc::clone(&jar)),
            Some(Hop {
                url: &site,
                pin: Some(addr),
            }),
        )
        .expect("the client");
    client.get(site.as_str()).send().await.expect("the answer");
    let sent = jar
        .cookies(&site)
        .and_then(|value| value.to_str().ok().map(str::to_owned))
        .unwrap_or_default();
    assert!(
        sent.contains("ok=1"),
        "the registrable domain is kept: {sent}"
    );
    assert!(
        !sent.contains("sid="),
        "the suffix domain was stored: {sent}"
    );
}

#[tokio::test]
async fn hostile_set_cookie_shapes_through_the_clients_own_jar() {
    use crate::session::suffix_cases::{ROWS, mismatch, names_sent, serve};

    let mut wrong = Vec::new();
    for row in ROWS {
        let addr = serve(row.lines).await;
        let site = Url::parse(&format!("http://shop.example.co.uk:{}/", addr.port())).unwrap();
        let spec = TransportSpec::new(
            random_profile().to_headers(),
            TransportMode::Http2Adaptive,
            None,
        );
        let jar = new_jar();
        let hop = Hop {
            url: &site,
            pin: Some(addr),
        };
        let client = spec
            .build(
                reqwest::redirect::Policy::none(),
                Some(Arc::clone(&jar)),
                Some(hop),
            )
            .expect("the client");
        client.get(site.as_str()).send().await.expect("an answer");
        let second = client.get(site.as_str()).send().await.expect("an answer");
        let seen = second
            .headers()
            .get("x-seen")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        wrong.extend(mismatch(row, &names_sent(seen)));
    }
    assert!(
        wrong.is_empty(),
        "rows that disagree:\n{}",
        wrong.join("\n")
    );
}
