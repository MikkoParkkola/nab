// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11453 CHS.4: the library's page read (`AcceleratedClient::fetch_text`,
//! which `nab submit` and the site readers use) decodes by the charset the
//! server names, the same rule as `nab fetch`.

use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A one-connection server that answers with `reply` (a whole HTTP response).
async fn serve_once(reply: Vec<u8>) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("address").port();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut head = [0u8; 2048];
        let _ = stream.read(&mut head).await;
        let _ = stream.write_all(&reply).await;
    });
    port
}

fn response(content_type: &str, body: &[u8]) -> Vec<u8> {
    let mut reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    reply.extend_from_slice(body);
    reply
}

#[tokio::test]
async fn fetch_text_decodes_by_the_header_charset() {
    let port = serve_once(response(
        "text/html; charset=windows-1252",
        b"<p>caf\xE9 \x93x\x94</p>",
    ))
    .await;
    let client = nab::AcceleratedClient::new().expect("client");
    let text = client
        .fetch_text(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect("a page");
    assert_eq!(text, "<p>café \u{201c}x\u{201d}</p>");
}

#[tokio::test]
async fn fetch_text_keeps_a_utf8_page_as_it_is() {
    let port = serve_once(response("text/html", "<p>café</p>".as_bytes())).await;
    let client = nab::AcceleratedClient::new().expect("client");
    let text = client
        .fetch_text(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect("a page");
    assert_eq!(text, "<p>café</p>");
}
