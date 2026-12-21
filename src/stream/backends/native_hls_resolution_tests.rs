//! MIK-11526: how the entries of a playlist resolve. A playlist line is an
//! address read the way a browser reads it, against the URL the playlist
//! came from (after any redirect). Each test starts its own small servers.

use super::tests::{guarded_backend, plain_backend};
use super::*;
use crate::test_loopback::{http_reply, serve_reply};

fn backend_for_loopback() -> NativeHlsBackend {
    plain_backend(MAX_SEGMENT_BYTES)
}

const MASTER_PREFIX: &str = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\n";

/// Starts a server that sends `body` to every caller; returns its port.
fn playlist_server(body: &str) -> u16 {
    serve_reply(http_reply("200 OK", "", body.as_bytes())).0
}

/// Starts a server that sends every caller on to `location`; returns its port.
fn redirect_server(location: &str) -> u16 {
    let headers = format!("Location: {location}\r\n");
    serve_reply(http_reply("302 Found", &headers, b"")).0
}

async fn master_variants(url: &str) -> Vec<HlsVariant> {
    let headers = HashMap::new();
    backend_for_loopback()
        .parse_master_playlist(url, &ScopedHeaders::new(url, &headers))
        .await
        .expect("the master playlist parses")
}

async fn media_segments(url: &str) -> Vec<HlsSegment> {
    let headers = HashMap::new();
    backend_for_loopback()
        .parse_media_playlist(url, &ScopedHeaders::new(url, &headers))
        .await
        .expect("the media playlist parses")
        .segments
}

/// Control: a plain relative line with no redirect lands beside the playlist,
/// as it always has.
#[tokio::test]
async fn a_relative_line_resolves_next_to_the_playlist() {
    let port = playlist_server(&format!("{MASTER_PREFIX}low/v.m3u8\n"));
    let variants = master_variants(&format!("http://127.0.0.1:{port}/a/master.m3u8")).await;
    assert_eq!(
        variants[0].uri,
        format!("http://127.0.0.1:{port}/a/low/v.m3u8")
    );
}

/// A line that starts with two slashes is a protocol-relative address: the
/// host comes from the line, the scheme from the playlist.
#[tokio::test]
async fn a_line_starting_with_two_slashes_names_its_own_host() {
    let port = playlist_server(&format!("{MASTER_PREFIX}//cdn.example/hi/v.m3u8\n"));
    let variants = master_variants(&format!("http://127.0.0.1:{port}/a/master.m3u8")).await;
    assert_eq!(variants[0].uri, "http://cdn.example/hi/v.m3u8");
}

/// A master playlist that was sent on to another host and directory resolves
/// its relative lines against where the response came from.
#[tokio::test]
async fn a_redirected_master_playlist_resolves_against_its_final_url() {
    let final_port = playlist_server(&format!("{MASTER_PREFIX}v1.m3u8\n"));
    let first_port = redirect_server(&format!(
        "http://127.0.0.1:{final_port}/other/dir/master.m3u8"
    ));
    let variants = master_variants(&format!("http://127.0.0.1:{first_port}/a/master.m3u8")).await;
    assert_eq!(
        variants[0].uri,
        format!("http://127.0.0.1:{final_port}/other/dir/v1.m3u8")
    );
}

/// The same holds for a media playlist and its segments.
#[tokio::test]
async fn a_redirected_media_playlist_resolves_its_segments_against_its_final_url() {
    let final_port =
        playlist_server("#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nseg1.ts\n#EXT-X-ENDLIST\n");
    let first_port = redirect_server(&format!(
        "http://127.0.0.1:{final_port}/other/dir/media.m3u8"
    ));
    let segments = media_segments(&format!("http://127.0.0.1:{first_port}/a/media.m3u8")).await;
    assert_eq!(
        segments[0].uri,
        format!("http://127.0.0.1:{final_port}/other/dir/seg1.ts")
    );
}

/// The names of the headers in a request head, lowercased (whole names, so
/// `proxy-authorization` is never taken for `authorization`).
fn header_names(head: &str) -> Vec<String> {
    head.lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .map(|(name, _)| name.trim().to_ascii_lowercase())
        .collect()
}

/// Where the stream's manifest is, relative to the server a request goes to.
enum Manifest {
    OnTheSameServer,
    OnAnotherServer,
}

/// Credentials follow the manifest's origin. The stream carries a login
/// cookie, two authorization headers and a Referer; `fetch_segment` asks a
/// server for a segment. Returns the request head that server saw, lowercased.
async fn head_seen_by_the_segment_server(manifest: Manifest) -> String {
    let headers: HashMap<String, String> = [
        ("Cookie", "session=1"),
        ("Authorization", "Bearer t0ken"),
        ("Proxy-Authorization", "Basic cHJveHk="),
        ("Referer", "https://areena.example/"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let (port, seen) = serve_reply(http_reply("200 OK", "", b"x"));
    let manifest_port = match manifest {
        Manifest::OnTheSameServer => port,
        Manifest::OnAnotherServer => playlist_server("#EXTM3U\n"),
    };
    let manifest_url = format!("http://127.0.0.1:{manifest_port}/a/master.m3u8");
    let url = format!("http://127.0.0.1:{port}/seg.ts");
    backend_for_loopback()
        .fetch_segment(&url, &ScopedHeaders::new(&manifest_url, &headers))
        .await
        .expect("the segment is served");
    let head = seen.lock().unwrap().first().cloned().unwrap_or_default();
    head.to_ascii_lowercase()
}

/// A request to the manifest's own origin carries every header.
#[tokio::test]
async fn a_same_origin_request_carries_the_cookie_and_the_authorization_headers() {
    let head = head_seen_by_the_segment_server(Manifest::OnTheSameServer).await;
    let names = header_names(&head);
    for name in ["cookie", "authorization", "proxy-authorization", "referer"] {
        assert!(names.iter().any(|n| n == name), "{name} missing: {names:?}");
    }
}

/// An address on another origin (a CDN host a playlist names) gets no cookie
/// and no authorization header. Referer and Origin-style headers still go
/// there on purpose: content hosts often need them (Yle does).
#[tokio::test]
async fn another_origin_gets_no_cookie_and_no_authorization_but_still_the_referer() {
    let head = head_seen_by_the_segment_server(Manifest::OnAnotherServer).await;
    let names = header_names(&head);
    for name in ["cookie", "authorization", "proxy-authorization"] {
        assert!(
            !names.iter().any(|n| n == name),
            "{name} reached another origin: {names:?}"
        );
    }
    assert!(
        names.iter().any(|n| n == "referer"),
        "referer kept: {names:?}"
    );
}

/// The cases the old string function stated, and the ones it got wrong, now
/// through the URL parser: each line is `(playlist URL, line, address)`.
#[test]
fn a_line_resolves_the_way_a_browser_resolves_a_link() {
    let cases = [
        (
            "https://media.test/p/l.m3u8",
            "clip.ts",
            "https://media.test/p/clip.ts",
        ),
        (
            "https://media.test/p/l.m3u8",
            "/clip.ts",
            "https://media.test/clip.ts",
        ),
        (
            "https://media.test",
            "/clip.ts",
            "https://media.test/clip.ts",
        ),
        (
            "https://media.test/p/l.m3u8",
            "https://edge.test/clip.ts",
            "https://edge.test/clip.ts",
        ),
        (
            "http://media.test/p/l.m3u8",
            "http://edge.test/clip.ts",
            "http://edge.test/clip.ts",
        ),
        (
            "https://media.test/a/b/l.m3u8",
            "../seg/1.ts",
            "https://media.test/a/seg/1.ts",
        ),
        (
            "https://media.test/a/b/l.m3u8",
            "seg.ts?token=x/y",
            "https://media.test/a/b/seg.ts?token=x/y",
        ),
        (
            "https://media.test/a/l.m3u8?next=x/y",
            "seg.ts",
            "https://media.test/a/seg.ts",
        ),
        (
            "https://media.test/a/l.m3u8",
            "//edge.test/x.ts",
            "https://edge.test/x.ts",
        ),
    ];
    for (playlist, line, address) in cases {
        let base = url::Url::parse(playlist).unwrap();
        assert_eq!(resolve_entry(&base, line), address, "{line} in {playlist}");
    }
}

/// A line that cannot be an address is kept as written, so only the request
/// for that entry fails, and the error names it. An entry nobody asks for
/// costs nothing: the other variant of the same playlist is still usable.
#[tokio::test]
async fn a_bad_line_fails_only_the_entry_that_is_used() {
    let port = playlist_server(&format!(
        "{MASTER_PREFIX}http://[bad/v.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=500\nlow.m3u8\n"
    ));
    let variants = master_variants(&format!("http://127.0.0.1:{port}/a/master.m3u8")).await;
    assert_eq!(variants.len(), 2);
    assert_eq!(
        variants[1].uri,
        format!("http://127.0.0.1:{port}/a/low.m3u8")
    );
    assert_eq!(variants[0].uri, "http://[bad/v.m3u8");

    let headers = HashMap::new();
    let bad = &variants[0].uri;
    let error = backend_for_loopback()
        .fetch_playlist(bad, &ScopedHeaders::new(bad, &headers))
        .await
        .expect_err("the entry that is used fails");
    assert!(
        format!("{error:#}").contains("http://[bad/v.m3u8"),
        "{error:#}"
    );
}

/// A relative entry of a playlist that was sent to another origin resolves
/// there, and gets neither the cookie nor an authorization header.
#[tokio::test]
async fn a_redirected_playlists_relative_entry_gets_no_credentials() {
    let (final_port, seen) = serve_reply(http_reply(
        "200 OK",
        "",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nseg1.ts\n#EXT-X-ENDLIST\n",
    ));
    let first_port = redirect_server(&format!("http://127.0.0.1:{final_port}/o/media.m3u8"));
    let manifest = format!("http://127.0.0.1:{first_port}/a/media.m3u8");
    let headers: HashMap<String, String> = [("Cookie", "session=1"), ("Authorization", "Bearer t")]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let scoped = ScopedHeaders::new(&manifest, &headers);
    let backend = backend_for_loopback();
    let playlist = backend
        .parse_media_playlist(&manifest, &scoped)
        .await
        .unwrap();
    backend
        .fetch_segment(&playlist.segments[0].uri, &scoped)
        .await
        .expect("the segment is served");
    let heads = seen.lock().unwrap().join("\n").to_ascii_lowercase();
    assert!(heads.contains("get /o/seg1.ts"), "{heads}");
    assert!(!heads.contains("cookie:"), "{heads}");
    assert!(!heads.contains("authorization:"), "{heads}");
}

/// A line of blanks is not an entry. Without the trim the old code applied,
/// the parser would read it as an empty link to the playlist itself, and the
/// playlist text would be downloaded as a segment (design seat CRITICAL).
#[tokio::test]
async fn a_line_of_blanks_is_no_segment_and_no_variant() {
    let media = playlist_server(
        "#EXTM3U\n#EXTINF:4,\none.ts\n   \t\n#EXTINF:4,\ntwo.ts\n\x01\n#EXT-X-ENDLIST\n",
    );
    let segments = media_segments(&format!("http://127.0.0.1:{media}/a/media.m3u8")).await;
    let uris: Vec<_> = segments.iter().map(|s| s.uri.as_str()).collect();
    assert_eq!(
        uris,
        [
            format!("http://127.0.0.1:{media}/a/one.ts"),
            format!("http://127.0.0.1:{media}/a/two.ts"),
        ]
    );

    let master = playlist_server(&format!("{MASTER_PREFIX} \t\n{MASTER_PREFIX}low.m3u8\n"));
    let variants = master_variants(&format!("http://127.0.0.1:{master}/a/master.m3u8")).await;
    assert_eq!(variants.len(), 1);
    assert_eq!(
        variants[0].uri,
        format!("http://127.0.0.1:{master}/a/low.m3u8")
    );
}

/// The backend with the production redirect rules (the guard's hop check and
/// the refusal of an https to http hop) on both clients, local addresses
/// allowed so the tests can reach their own servers.
fn production_rules_backend() -> NativeHlsBackend {
    let policy = crate::ssrf::SsrfPolicy::from_env().with_allow_private(true);
    let guard = crate::http_client::SsrfGuard::new(policy, &crate::http_client::Route::Environment);
    let builder = || crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2).no_proxy();
    NativeHlsBackend {
        client: guard.guarded(builder(), 10).build().unwrap(),
        cookie_client: guard
            .guarded_refusing_downgrade(builder(), 10)
            .build()
            .unwrap(),
        max_concurrent: 1,
        max_retries: 1,
        segment_cap: MAX_SEGMENT_BYTES,
        guard: Some(guard),
    }
}

/// What the destination of a redirect saw when the stream, carrying a cookie
/// and both authorization headers, was sent on to `destination`.
async fn names_after_redirect_to(destination: impl Fn(u16) -> String) -> Vec<String> {
    let (final_port, seen) = serve_reply(http_reply("200 OK", "", b"x"));
    let first_port = redirect_server(&destination(final_port));
    let manifest = format!("http://127.0.0.1:{first_port}/a/master.m3u8");
    let headers: HashMap<String, String> = [
        ("Cookie", "session=1"),
        ("Authorization", "Bearer t"),
        ("Proxy-Authorization", "Basic cHJveHk="),
        ("Referer", "https://areena.example/"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    production_rules_backend()
        .fetch_segment(
            &format!("http://127.0.0.1:{first_port}/seg.ts"),
            &ScopedHeaders::new(&manifest, &headers),
        )
        .await
        .expect("the redirect is followed");
    let head = seen.lock().unwrap().first().cloned().unwrap_or_default();
    header_names(&head.to_ascii_lowercase())
}

/// A redirect that changes only the port, or only the host name, hands the
/// request to another origin: the production clients drop the cookie and both
/// authorization headers there. (A change of scheme alone needs a TLS server,
/// which these tests do not have; the https to http refusal has its own tests
/// in the http client.)
#[tokio::test]
async fn a_redirect_to_another_port_or_host_name_drops_the_credentials() {
    let port_only = names_after_redirect_to(|port| format!("http://127.0.0.1:{port}/seg.ts")).await;
    let host_only = names_after_redirect_to(|port| format!("http://localhost:{port}/seg.ts")).await;
    for (case, names) in [("port only", port_only), ("host only", host_only)] {
        for name in ["cookie", "authorization", "proxy-authorization"] {
            assert!(
                !names.iter().any(|n| n == name),
                "{name} survived a {case} redirect: {names:?}"
            );
        }
        assert!(names.iter().any(|n| n == "referer"), "{case}: {names:?}");
    }
}

/// A server that answers by path: the first route whose path the request line
/// contains, else a 404. Returns the port.
fn routed_server(routes: Vec<(&'static str, &'static str)>) -> u16 {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { return };
            let mut buf = [0u8; 2048];
            let n = conn.read(&mut buf).unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]);
            let first = request.lines().next().unwrap_or("");
            let reply = routes
                .iter()
                .find(|(path, _)| first.contains(path))
                .map_or_else(
                    || http_reply("404 Not Found", "", b""),
                    |(_, body)| http_reply("200 OK", "", body.as_bytes()),
                );
            let _ = conn.write_all(&reply);
        }
    });
    port
}

/// One master playlist with a malformed entry and a usable one, played end to
/// end: choosing the usable quality plays it; choosing the malformed one stops
/// with an error that names the entry.
#[tokio::test]
async fn a_malformed_entry_only_stops_the_stream_that_chooses_it() {
    let port = routed_server(vec![
        (
            "/master.m3u8",
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nhttp://[bad/v.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=500\nlow.m3u8\n",
        ),
        (
            "/low.m3u8",
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\ns1.ts\n#EXT-X-ENDLIST\n",
        ),
        ("/s1.ts", "SEGMENT"),
    ]);
    let manifest = format!("http://127.0.0.1:{port}/master.m3u8");
    let backend = backend_for_loopback();

    let worst = StreamConfig {
        quality: StreamQuality::Worst,
        ..StreamConfig::default()
    };
    let mut played = Vec::new();
    backend
        .stream_to_internal(&manifest, &worst, &mut played, None, None)
        .await
        .expect("the usable quality plays");
    assert_eq!(played, b"SEGMENT");

    let best = StreamConfig {
        quality: StreamQuality::Best,
        ..StreamConfig::default()
    };
    let mut nothing = Vec::new();
    let error = backend
        .stream_to_internal(&manifest, &best, &mut nothing, None, None)
        .await
        .expect_err("the malformed entry is chosen");
    assert!(
        format!("{error:#}").contains("http://[bad/v.m3u8"),
        "{error:#}"
    );
    assert!(nothing.is_empty());
}

/// The address checks of MIK-11415 apply to what a line resolves to. A line
/// that starts with two slashes names a host of its own; when that host is a
/// loopback literal, the guarded backend refuses it before any request, and
/// a line with another scheme (`file:`) is refused the same way.
#[tokio::test]
async fn a_line_that_resolves_to_a_loopback_or_file_address_is_refused_unrequested() {
    let (target_port, seen) = serve_reply(http_reply("200 OK", "", b"x"));
    let list = playlist_server(&format!(
        "#EXTM3U\n#EXTINF:4,\n//127.0.0.1:{target_port}/a.ts\n#EXTINF:4,\nfile:///etc/hosts\n#EXT-X-ENDLIST\n"
    ));
    let segments = media_segments(&format!("http://127.0.0.1:{list}/a/media.m3u8")).await;
    assert_eq!(segments.len(), 2);
    assert_eq!(
        segments[0].uri,
        format!("http://127.0.0.1:{target_port}/a.ts")
    );
    assert_eq!(segments[1].uri, "file:///etc/hosts");

    let backend = guarded_backend(crate::http_client::SsrfGuard::exempting_for_test(&[]));
    let headers = HashMap::new();
    for segment in &segments {
        let refused = backend
            .fetch_segment(&segment.uri, &ScopedHeaders::new(&segment.uri, &headers))
            .await
            .expect_err("the resolved address is refused");
        assert!(
            crate::http_client::is_ssrf_refusal(&refused),
            "{}: refused for another reason: {refused:#}",
            segment.uri
        );
    }
    assert!(seen.lock().unwrap().is_empty(), "the target was requested");
}
