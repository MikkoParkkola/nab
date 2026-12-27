// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! The Next.js chunk recovery on the checked request path: a whole recovery
//! through script discovery and chunk fetching, and a client the checked path
//! refuses.

use std::io::{Read, Write};
use std::net::SocketAddr;

use super::{recover_nextjs_chunks, script_failure, script_failure_line};
use crate::AcceleratedClient;

/// A listener on this machine that answers by path: `(prefix, body)` pairs,
/// the first prefix a request line starts with wins; anything else is a 404.
/// Dropping the handle stops the listener thread.
struct ScriptServer {
    port: u16,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for ScriptServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        // Wake the blocked accept so the thread sees the flag and ends.
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
    }
}

fn serve_scripts(table: Vec<(&'static str, String)>) -> ScriptServer {
    let socket = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind");
    let port = socket.local_addr().expect("address").port();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ending = std::sync::Arc::clone(&stop);
    std::thread::spawn(move || {
        while let Ok((mut conn, _)) = socket.accept() {
            if ending.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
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
    ScriptServer { port, stop }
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
    let server = serve_scripts(vec![
        ("GET /_next/static/chunks/webpack-1.js ", webpack),
        ("GET /_next/static/chunks/pages/blog/%5Bslug%5D-2.js ", page),
        ("GET /_next/static/chunks/264.abc123.js ", article_chunk()),
    ]);
    let port = server.port;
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
    // The reason is the specific refusal of a `from_client` client, named by
    // the fixed phrase a log line shows.
    let error = client
        .get_checked(
            "https://example.com/_next/static/chunks/webpack-1.js",
            reqwest::header::HeaderMap::new(),
        )
        .await
        .expect_err("the checked path refuses a from_client client");
    assert_eq!(
        script_failure(&error),
        "this client cannot take the checked path (build it with from_clients)"
    );
}

/// A failure's log phrase is fixed text: an error that carries a signed
/// address never reaches a log line.
#[test]
fn the_log_phrase_for_a_failed_script_never_holds_the_errors_text() {
    let signed = anyhow::anyhow!("error sending request for url (https://h.test/p?token=SECRET)");
    assert_eq!(script_failure(&signed), "the request failed");
    let refused = anyhow::Error::new(crate::error::NabError::SsrfBlocked(
        "https://h.test/p?token=SECRET".to_owned(),
    ));
    assert_eq!(script_failure(&refused), "refused by the address policy");
    // The word `from_clients` in an address is not the from_client refusal.
    let word = anyhow::anyhow!("failed for https://h.test/from_clients?token=SECRET");
    assert_eq!(script_failure(&word), "the request failed");
}

/// The line a failed script request logs holds the script's origin and a fixed
/// phrase: no userinfo, path, query or fragment, none of the error's own text.
/// Read as a string, so no subscriber and no network are involved.
#[test]
fn the_line_for_a_failed_script_holds_the_origin_and_not_the_signed_address() {
    let with_userinfo = [
        "https://",
        "user-11415",
        ":",
        "pw-11415",
        "@scripts.example.test:8443/a/b.js?token=SECRET-11415#frag-11415",
    ]
    .concat();
    for (url, origin) in [
        (
            "https://scripts.example.test/a/b.js?token=SECRET-11415".to_owned(),
            "https://scripts.example.test",
        ),
        (with_userinfo, "https://scripts.example.test:8443"),
    ] {
        let error = anyhow::anyhow!("error sending request for url ({url}): SECRET-11415");
        let line = script_failure_line(&url, &error);
        assert!(line.contains(origin), "{line}");
        assert!(line.ends_with("the request failed"), "{line}");
        for secret in [
            "SECRET-11415",
            "user-11415",
            "pw-11415",
            "frag-11415",
            "/a/b.js",
        ] {
            assert!(!line.contains(secret), "{secret} in {line}");
        }
    }
}

/// A script at an address the policy refuses is not requested. A live local
/// server would answer it with a body, so a request that went out would return
/// that text: `None` shows the policy refused it before any send.
#[tokio::test]
async fn a_script_at_a_refused_address_is_not_requested() {
    let server = serve_scripts(vec![("GET /a/b.js ", "SERVED-11540".to_owned())]);
    let client = AcceleratedClient::new().expect("a client");
    let url = format!("http://127.0.0.1:{}/a/b.js", server.port);
    let got = super::checked_script(&client, &url).await;
    assert!(got.is_none(), "{got:?}");
}
