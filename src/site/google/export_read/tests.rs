// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Tests of the Google export read on the checked request path. All of them
//! run against a scripted proxy on this machine: the URLs name public
//! addresses, nothing leaves the machine, and the proxy keeps the whole head
//! of every request it is sent.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{EXPORT_USER_AGENT, export_bytes};
use crate::http_client::{AcceleratedClient, Redirects, Route};
use crate::ssrf::SsrfPolicy;

/// Two public addresses the proxy pretends to be: the document host and the
/// download host it redirects to.
const FIRST: &str = "http://93.184.216.34";
const SECOND: &str = "http://93.184.216.35";

/// What the proxy does with one request.
enum Reply {
    /// The whole answer.
    Whole(Vec<u8>),
    /// The head and some body bytes, then silence on an open connection.
    Stalled(Vec<u8>),
    /// The whole answer, after this long (on the test clock).
    Delayed(Duration, Vec<u8>),
    /// No answer: the connection is dropped after the request is read.
    Hangup,
}

/// One answer as bytes: status line, extra header lines (each ending in
/// CRLF), the length of `body`, and `body`.
fn answer(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut bytes = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

/// Reads one request head from `stream`; `None` when the peer went away.
async fn request_head(stream: &mut tokio::net::TcpStream) -> Option<String> {
    use tokio::io::AsyncReadExt;
    let mut head = Vec::new();
    let mut chunk = [0_u8; 512];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(count) => head.extend_from_slice(&chunk[..count]),
        }
    }
    Some(String::from_utf8_lossy(&head).into_owned())
}

/// Starts the proxy: request number `n` gets `reply(n)`. Returns its URL and
/// the heads it has seen, in order.
async fn scripted_proxy(reply: fn(usize) -> Reply) -> (String, Arc<Mutex<Vec<String>>>) {
    use tokio::io::AsyncWriteExt;
    let socket = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let proxy_url = format!("http://{}", socket.local_addr().unwrap());
    let heads = Arc::new(Mutex::new(Vec::new()));
    let seen_by_proxy = Arc::clone(&heads);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = socket.accept().await {
            let seen_by_proxy = Arc::clone(&seen_by_proxy);
            tokio::spawn(async move {
                let Some(head) = request_head(&mut stream).await else {
                    return;
                };
                let number = {
                    let mut seen = seen_by_proxy.lock().unwrap();
                    seen.push(head);
                    seen.len() - 1
                };
                match reply(number) {
                    Reply::Whole(bytes) => {
                        let _ = stream.write_all(&bytes).await;
                    }
                    Reply::Hangup => {}
                    Reply::Delayed(wait, bytes) => {
                        tokio::time::sleep(wait).await;
                        let _ = stream.write_all(&bytes).await;
                    }
                    Reply::Stalled(bytes) => {
                        let _ = stream.write_all(&bytes).await;
                        tokio::time::sleep(Duration::from_secs(120)).await;
                    }
                }
            });
        }
    });
    (proxy_url, heads)
}

/// The client `fetch_export` builds, on the proxy route of the fixture.
fn client_through(proxy: &str) -> AcceleratedClient {
    AcceleratedClient::new_guarded_as(
        SsrfPolicy::deny_all(),
        Redirects::Follow,
        &Route::Proxy(proxy.to_owned()),
        EXPORT_USER_AGENT,
    )
    .expect("a guarded client")
}

/// A read of `url` through `proxy` under `cap`, cut off after 30 s so that a
/// read waiting for the end of a stalled body fails instead of hanging.
async fn read(proxy: &str, url: &str, cap: usize) -> anyhow::Result<bytes::Bytes> {
    let client = client_through(proxy);
    tokio::time::timeout(
        Duration::from_secs(30),
        export_bytes(&client, url, "SID=the-cookie", SsrfPolicy::deny_all(), cap),
    )
    .await
    .expect("the read ended")
}

fn head_has_cookie(head: &str) -> bool {
    head.lines()
        .any(|line| line.eq_ignore_ascii_case("cookie: SID=the-cookie"))
}

/// The cookie goes to the document host only: the redirect to the download
/// host (another origin) carries none, and the export still completes with
/// the second answer's bytes, the browser user agent on both requests.
#[tokio::test]
async fn an_authenticated_export_completes_when_the_second_host_gets_no_cookie() {
    let (proxy, heads) = scripted_proxy(|n| {
        if n == 0 {
            Reply::Whole(answer(
                "302 Found",
                &format!("Location: {SECOND}/download?token=signed\r\n"),
                b"",
            ))
        } else {
            Reply::Whole(answer("200 OK", "", b"the export bytes"))
        }
    })
    .await;
    let bytes = read(&proxy, &format!("{FIRST}/export?format=txt"), 1 << 20)
        .await
        .expect("the export completes");
    assert_eq!(&bytes[..], b"the export bytes");
    let heads = heads.lock().unwrap().clone();
    assert_eq!(heads.len(), 2, "{heads:?}");
    assert!(head_has_cookie(&heads[0]), "hop 1: {}", heads[0]);
    assert!(
        !head_has_cookie(&heads[1]),
        "hop 2 got the cookie: {}",
        heads[1]
    );
    for head in &heads {
        assert!(head.contains("Chrome/131.0.0.0"), "no user agent: {head}");
    }
}

/// A hop inside the document host keeps the cookie.
#[tokio::test]
async fn the_cookie_stays_on_a_hop_inside_the_same_origin() {
    let (proxy, heads) = scripted_proxy(|n| {
        if n == 0 {
            Reply::Whole(answer("302 Found", "Location: /second\r\n", b""))
        } else {
            Reply::Whole(answer("200 OK", "", b"inside"))
        }
    })
    .await;
    read(&proxy, &format!("{FIRST}/first"), 1 << 20)
        .await
        .expect("the export completes");
    let heads = heads.lock().unwrap().clone();
    assert_eq!(heads.len(), 2, "{heads:?}");
    assert!(
        head_has_cookie(&heads[1]),
        "hop 2 lost the cookie: {}",
        heads[1]
    );
}

/// A redirect to a sign-in page ends the read before any request goes there;
/// the message keeps its guidance and names the hop.
#[tokio::test]
async fn a_redirect_to_a_sign_in_page_sends_no_request_and_says_so() {
    let (proxy, heads) = scripted_proxy(|_| {
        Reply::Whole(answer(
            "302 Found",
            &format!("Location: {SECOND}/signin?continue=x\r\n"),
            b"",
        ))
    })
    .await;
    let error = read(&proxy, &format!("{FIRST}/export"), 1 << 20)
        .await
        .expect_err("a sign-in page is no export");
    let text = format!("{error:#}");
    assert!(text.contains("redirected to login at"), "{text}");
    assert!(text.contains("/signin"), "{text}");
    assert!(text.contains("cookies are valid"), "{text}");
    assert!(!text.contains("continue=x"), "the query was shown: {text}");
    assert!(!text.contains("the-cookie"), "{text}");
    assert_eq!(
        heads.lock().unwrap().len(),
        1,
        "a request went to the sign-in page"
    );
}

/// A first URL whose path merely contains the word is no sign-in redirect.
#[tokio::test]
async fn a_first_url_naming_signin_is_not_a_sign_in_redirect() {
    let (proxy, _) = scripted_proxy(|_| Reply::Whole(answer("200 OK", "", b"fine"))).await;
    let url = format!("{FIRST}/document/d/signin-notes/export");
    let bytes = read(&proxy, &url, 1 << 20)
        .await
        .expect("the first URL is read");
    assert_eq!(&bytes[..], b"fine");
}

/// An error status is refused with its number even when its body never ends
/// (the body is not read for a status that decides the result).
#[tokio::test]
async fn a_refused_status_is_reported_though_its_body_never_ends() {
    let (proxy, _) = scripted_proxy(|_| {
        // Promise nine body bytes, send none, keep the connection open.
        Reply::Stalled(
            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 9\r\nConnection: close\r\n\r\n".to_vec(),
        )
    })
    .await;
    let error = read(&proxy, &format!("{FIRST}/export"), 1 << 20)
        .await
        .expect_err("a 403 is no export");
    assert!(format!("{error:#}").contains("HTTP 403"), "{error:#}");
}

/// A redirect with no Location is a terminal answer: refused as a status,
/// even when its body never ends.
#[tokio::test]
async fn a_redirect_without_a_location_is_refused_as_a_status() {
    let (proxy, _) = scripted_proxy(|_| {
        Reply::Stalled(
            b"HTTP/1.1 302 Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\n".to_vec(),
        )
    })
    .await;
    let error = read(&proxy, &format!("{FIRST}/export"), 1 << 20)
        .await
        .expect_err("no Location, no export");
    assert!(format!("{error:#}").contains("HTTP 302"), "{error:#}");
}

/// An answer of exactly the cap is returned whole.
#[tokio::test]
async fn an_answer_of_exactly_the_cap_is_whole() {
    let (proxy, _) = scripted_proxy(|_| Reply::Whole(answer("200 OK", "", &[b'x'; 4096]))).await;
    let bytes = read(&proxy, &format!("{FIRST}/export"), 4096)
        .await
        .expect("the cap itself reads");
    assert_eq!(bytes.len(), 4096);
}

/// An answer past the cap is refused naming the cap, without waiting for the
/// end of a body that never comes.
#[tokio::test]
async fn an_answer_past_the_cap_is_refused_naming_it() {
    let (proxy, _) = scripted_proxy(|_| {
        // Declare far more than the cap, send the cap plus one byte, go silent.
        let mut stalled =
            b"HTTP/1.1 200 OK\r\nContent-Length: 999999\r\nConnection: close\r\n\r\n".to_vec();
        stalled.extend_from_slice(&[b'x'; 2049]);
        Reply::Stalled(stalled)
    })
    .await;
    let error = read(&proxy, &format!("{FIRST}/export"), 2048)
        .await
        .expect_err("the answer passed the cap");
    let text = format!("{error:#}");
    assert!(text.contains("2048-byte cap"), "{text}");
}

/// A slow name lookup does not stall the runtime (MIK-11415 PROXY.3). The
/// route is a SOCKS5 proxy that leaves names to this machine, so the export's
/// own request looks the name up here; the test holds that lookup and counts
/// how often another task on the same single-threaded runtime still runs. A
/// thread outside the runtime measures and lets the lookup go, so a blocking
/// regression fails the count instead of hanging the run.
#[tokio::test]
async fn a_slow_lookup_does_not_stall_the_runtime() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let gate = crate::ssrf::test_lookup::register_gated(
        "slow.export.test",
        vec![std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 9, 8, 7))],
    );
    let client = AcceleratedClient::new_guarded_as(
        SsrfPolicy::deny_all(),
        Redirects::Follow,
        &Route::Proxy("socks5://127.0.0.1:1".to_owned()),
        EXPORT_USER_AGENT,
    )
    .expect("a guarded client");
    let ticks = Arc::new(AtomicUsize::new(0));
    let beat = {
        let ticks = Arc::clone(&ticks);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(10)).await;
                ticks.fetch_add(1, SeqCst);
            }
        })
    };
    let watch = {
        let (gate, ticks) = (gate.clone(), Arc::clone(&ticks));
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !gate.started() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            let at_start = ticks.load(SeqCst);
            std::thread::sleep(Duration::from_secs(2));
            let while_held = ticks.load(SeqCst) - at_start;
            gate.release();
            (gate.started(), while_held)
        })
    };
    let read = tokio::spawn(async move {
        export_bytes(
            &client,
            "http://slow.export.test/export",
            "SID=the-cookie",
            SsrfPolicy::deny_all(),
            1 << 20,
        )
        .await
    });
    let outcome = read.await.expect("the read task");
    beat.abort();
    let (started, while_held) = watch.join().expect("the watch thread");
    assert!(started, "the export never looked the name up");
    assert!(
        while_held >= 10,
        "the runtime stalled while the lookup was held: {while_held} beats in 2 s"
    );
    // The private answer ends the request at the check.
    let error = outcome.expect_err("a private answer is refused");
    assert!(
        format!("{error:#}").contains("denied ranges"),
        "refused for another reason: {error:#}"
    );
}

/// Freezes the test clock once the proxy has read `count` requests. Until then
/// the clock runs in real time, so connecting and sending are never judged on
/// a clock that jumps forward whenever the runtime is idle (a paused clock from
/// the start let the 10 s connect limit fire before a real connect finished,
/// on macOS). From here every wait is virtual: a sleep of 60 s costs no real
/// time. Needs the single-threaded test runtime.
async fn pause_clock_once_proxy_has_seen(heads: &Arc<Mutex<Vec<String>>>, count: usize) {
    for _ in 0..500 {
        if heads.lock().unwrap().len() >= count {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        heads.lock().unwrap().len() >= count,
        "the proxy never saw the request"
    );
    tokio::time::pause();
}

/// An export the server prepares for longer than the client's own 30 s
/// completes (MIK-11415 PROXY.20). The 60 s wait is on the paused test clock
/// (see [`pause_clock_once_proxy_has_seen`]), so it costs no real time.
#[tokio::test]
async fn an_export_slower_than_the_client_default_completes() {
    let (proxy, heads) = scripted_proxy(|_| {
        Reply::Delayed(
            Duration::from_secs(60),
            answer("200 OK", "", b"a slow export"),
        )
    })
    .await;
    let client = client_through(&proxy);
    let read = tokio::spawn(async move {
        export_bytes(
            &client,
            &format!("{FIRST}/export"),
            "SID=the-cookie",
            SsrfPolicy::deny_all(),
            1 << 20,
        )
        .await
    });
    pause_clock_once_proxy_has_seen(&heads, 1).await;
    let bytes = read
        .await
        .expect("the read task")
        .expect("the export completes");
    assert_eq!(&bytes[..], b"a slow export");
}

/// The control for the test above: the same wait on the client's own limit
/// ends the request, so the longer limit is what lets the export through.
#[tokio::test]
async fn the_same_wait_ends_a_request_on_the_client_default() {
    let (proxy, heads) = scripted_proxy(|_| {
        Reply::Delayed(
            Duration::from_secs(60),
            answer("200 OK", "", b"a slow answer"),
        )
    })
    .await;
    let client = client_through(&proxy);
    let options = crate::http_client::SafeRequestOptions {
        ssrf_policy: SsrfPolicy::deny_all(),
        ..crate::http_client::SafeRequestOptions::default()
    };
    let url = format!("{FIRST}/export");
    let read = tokio::spawn(async move { client.request_safe(&url, options).await });
    pause_clock_once_proxy_has_seen(&heads, 1).await;
    let error = read
        .await
        .expect("the read task")
        .expect_err("the client default did not end the wait");
    assert!(
        format!("{error:#}").contains("timed out"),
        "ended for another reason: {error:#}"
    );
}

/// A transport failure never shows the signed download address: its query
/// holds a token. The document host redirects to a tokenized address on the
/// download host, whose connection is then dropped; the proxy saw that
/// request, the read failed, and the error text carries no part of the query.
#[tokio::test]
async fn a_transport_failure_does_not_show_the_signed_address() {
    let (proxy, heads) = scripted_proxy(|n| {
        if n == 0 {
            Reply::Whole(answer(
                "302 Found",
                &format!("Location: {SECOND}/download?token=SECRETTOKEN\r\n"),
                b"",
            ))
        } else {
            Reply::Hangup
        }
    })
    .await;
    let error = read(&proxy, &format!("{FIRST}/export"), 1 << 20)
        .await
        .expect_err("a dropped connection is no export");
    let seen = heads.lock().unwrap().clone();
    assert_eq!(
        seen.len(),
        2,
        "the download hop was not requested: {seen:?}"
    );
    assert!(seen[1].contains("SECRETTOKEN"), "{seen:?}");
    let text = format!("{error:#}");
    assert!(!text.contains("SECRETTOKEN"), "{text}");
}

/// A refused status for a signed address names the status, the host and the
/// path, and not the query: the address the caller passes in holds a token.
#[tokio::test]
async fn a_refused_status_for_a_signed_address_shows_no_token() {
    let (proxy, _) = scripted_proxy(|_| Reply::Whole(answer("403 Forbidden", "", b"no"))).await;
    let url = format!("{FIRST}/export/doc?sig=SECRETSTATUS(x)[y]&format=txt");
    assert!(url.contains("SECRETSTATUS"));
    let error = read(&proxy, &url, 1 << 20)
        .await
        .expect_err("a 403 is no export");
    let text = format!("{error:#}");
    assert!(text.contains("HTTP 403"), "{text}");
    assert!(text.contains("93.184.216.34/export/doc"), "{text}");
    assert!(!text.contains("SECRETSTATUS"), "{text}");
    assert!(!text.contains("format=txt"), "{text}");
}

/// An answer past the cap is still the typed refusal after every exit is
/// cleaned: the check callers make for it still finds it.
#[tokio::test]
async fn an_answer_past_the_cap_is_still_the_typed_refusal() {
    let (proxy, _) = scripted_proxy(|_| {
        let mut stalled =
            b"HTTP/1.1 200 OK\r\nContent-Length: 999999\r\nConnection: close\r\n\r\n".to_vec();
        stalled.extend_from_slice(&[b'x'; 2049]);
        Reply::Stalled(stalled)
    })
    .await;
    let error = read(&proxy, &format!("{FIRST}/export?sig=SECRETCAP"), 2048)
        .await
        .expect_err("the answer passed the cap");
    assert!(
        error.chain().any(|cause| cause
            .downcast_ref::<crate::http_client::BodyTooLarge>()
            .is_some()),
        "{error:#}"
    );
    // The truncated-body exit, not an earlier refusal by the client.
    assert!(
        format!("{error:#}").contains("Failed to read Google export response body"),
        "{error:#}"
    );
    assert!(!format!("{error:#}").contains("SECRETCAP"));
}

/// Only the document host to the download host is the expected hop.
#[test]
fn only_the_document_to_download_hop_is_expected() {
    use super::google_download_hop as expected;
    assert!(expected(
        "https://docs.google.com",
        "https://doc-0k-9c-docs.googleusercontent.com"
    ));
    assert!(expected(
        "https://drive.google.com",
        "https://drive.usercontent.google.com"
    ));
    // Another origin the cookie could leak to is not expected.
    assert!(!expected("https://docs.google.com", "https://evil.example"));
    assert!(!expected(
        "https://docs.google.com",
        "https://evilgoogleusercontent.com"
    ));
    assert!(!expected(
        "https://evil.example",
        "https://doc-0k.googleusercontent.com"
    ));
    assert!(!expected(
        "http://docs.google.com",
        "https://doc-0k.googleusercontent.com"
    ));
    assert!(!expected(
        "not an origin",
        "https://x.googleusercontent.com"
    ));
}
