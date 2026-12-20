//! The Next.js chunk recovery on the checked request path: a whole recovery
//! through script discovery and chunk fetching, and a client the checked path
//! refuses.

use std::io::{Read, Write};
use std::net::SocketAddr;

use super::recover_nextjs_chunks;
use crate::AcceleratedClient;

/// A listener on this machine that answers by path: `(prefix, body)` pairs,
/// the first prefix a request line starts with wins; anything else is a 404.
fn serve_scripts(table: Vec<(&'static str, String)>) -> u16 {
    let socket = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind");
    let port = socket.local_addr().expect("address").port();
    std::thread::spawn(move || {
        while let Ok((mut conn, _)) = socket.accept() {
            let mut head = Vec::new();
            let mut piece = [0u8; 256];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match conn.read(&mut piece) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => head.extend_from_slice(&piece[..n]),
                }
            }
            let line = String::from_utf8_lossy(&head).into_owned();
            let reply = match table.iter().find(|(prefix, _)| line.starts_with(prefix)) {
                Some((_, body)) => format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ),
                None => "HTTP/1.1 404 No\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
            };
            let _ = conn.write_all(reply.as_bytes());
        }
    });
    port
}

/// The article text a content chunk carries: long enough to pass the
/// extractor's minimum.
fn article_chunk() -> String {
    let first = "RECOVERED-SENTINEL the first paragraph of the article is written out in \
                 full here so that the extraction has more than the minimum amount of text to keep.";
    let second = "The second paragraph adds more words about the same subject, enough to make the \
                  whole piece a plausible article body for the recovery to hand back.";
    format!("(0,t.jsx)(s.p,{{children:\"{first}\"}}),(0,t.jsx)(s.p,{{children:\"{second}\"}})")
}

#[tokio::test]
async fn a_recovery_through_the_checked_path_returns_the_chunk_text() {
    let webpack = r#"r.u=e=>"static/chunks/"+e+"."+({264:"abc123"})[e]+".js""#.to_owned();
    let page = r#"{"./post.mdx":[5264,264]}"#.to_owned();
    let port = serve_scripts(vec![
        ("GET /_next/static/chunks/webpack-1.js ", webpack),
        ("GET /_next/static/chunks/pages/blog/%5Bslug%5D-2.js ", page),
        ("GET /_next/static/chunks/264.abc123.js ", article_chunk()),
    ]);
    let base = format!("http://127.0.0.1:{port}/_next/static/chunks");
    let html = format!(
        "<html><head>\
         <script src=\"{base}/webpack-1.js\" defer></script>\
         <script src=\"{base}/pages/blog/%5Bslug%5D-2.js\" defer></script>\
         <script id=\"__NEXT_DATA__\" type=\"application/json\">\
         {{\"props\":{{\"pageProps\":{{\"slug\":\"post\",\"meta\":{{\"title\":\"Post\"}}}}}},\
         \"buildId\":\"build-1\"}}</script></head><body></body></html>"
    );
    let entry = crate::session::build_transient_entry(None, None).expect("a transient session");
    let allowed = SocketAddr::from(([127, 0, 0, 1], port));
    let client = AcceleratedClient::from_test_session(&entry, allowed).expect("a session client");
    let recovered = recover_nextjs_chunks(
        &client,
        &html,
        &format!("http://127.0.0.1:{port}/blog/post"),
    )
    .await;
    let text = recovered.expect("the recovery succeeds");
    assert!(text.contains("RECOVERED-SENTINEL"), "{text}");
}

#[tokio::test]
async fn a_client_the_checked_path_refuses_recovers_nothing() {
    // `from_client` holds one supplied client whose route nab cannot read, so
    // the checked path refuses it; the recovery then ends with nothing.
    let client = AcceleratedClient::from_client(
        crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
            .build()
            .expect("a supplied client"),
    )
    .expect("a client");
    let html = "<html><head>\
        <script src=\"https://example.com/_next/static/chunks/webpack-1.js\"></script>\
        <script src=\"https://example.com/_next/static/chunks/pages/blog/%5Bslug%5D-2.js\"></script>\
        <script id=\"__NEXT_DATA__\" type=\"application/json\">\
        {\"props\":{\"pageProps\":{\"slug\":\"post\",\"meta\":{\"title\":\"Post\"}}},\
        \"buildId\":\"build-1\"}</script></head><body></body></html>";
    let recovered = recover_nextjs_chunks(&client, html, "https://example.com/blog/post").await;
    assert!(recovered.is_none(), "{recovered:?}");
}
