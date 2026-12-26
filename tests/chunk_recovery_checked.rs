// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11415: the Next.js chunk recovery sends the script URLs a page names on
//! the checked request path. A page can name any address in a `<script src>`;
//! one that the address policy refuses is not requested, and the recovery ends
//! with nothing, as it does on any failed script.

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use nab::AcceleratedClient;

/// A listener on this machine that counts connections and answers each with an
/// empty script.
fn counting_listener() -> (u16, Arc<AtomicUsize>) {
    let socket = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind");
    let port = socket.local_addr().expect("address").port();
    let connections = Arc::new(AtomicUsize::new(0));
    let tally = Arc::clone(&connections);
    std::thread::spawn(move || {
        while let Ok((mut conn, _)) = socket.accept() {
            tally.fetch_add(1, Ordering::SeqCst);
            let mut scratch = vec![0u8; 512];
            let _ = conn.read(&mut scratch);
            let reply = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = conn.write_all(reply.as_bytes());
        }
    });
    (port, connections)
}

#[tokio::test]
async fn a_script_the_page_names_at_a_refused_address_is_not_requested() {
    let (port, connections) = counting_listener();
    let base = format!("http://127.0.0.1:{port}/_next/static/chunks");
    let html = format!(
        "<html><head>\
         <script src=\"{base}/webpack-77aa.js\" defer></script>\
         <script src=\"{base}/pages/docs/%5Bpage%5D-55bb.js\" defer></script>\
         <script id=\"__NEXT_DATA__\" type=\"application/json\">\
         {{\"props\":{{\"pageProps\":{{\"slug\":\"intro\",\"meta\":{{\"title\":\"Intro\"}}}}}},\
         \"buildId\":\"build-zz1\"}}</script></head><body></body></html>"
    );
    let client = AcceleratedClient::new().expect("a client");
    let recovered =
        nab::util::recover_nextjs_chunks(&client, &html, "https://example.com/docs/intro").await;
    assert!(recovered.is_none(), "{recovered:?}");
    assert_eq!(
        connections.load(Ordering::SeqCst),
        0,
        "a refused address got a connection"
    );
}
