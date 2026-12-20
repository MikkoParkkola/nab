//! MIK-11526: how the entries of a playlist resolve. A playlist line is an
//! address read the way a browser reads it, against the URL the playlist
//! came from (after any redirect). Each test starts its own small servers.

use super::tests::plain_backend;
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
    for name in [
        "cookie:",
        "authorization:",
        "proxy-authorization:",
        "referer:",
    ] {
        assert!(head.contains(name), "{name} missing from {head}");
    }
}

/// An address on another origin (a CDN host a playlist names) gets no cookie
/// and no authorization header. Referer and Origin-style headers still go
/// there on purpose: content hosts often need them (Yle does).
#[tokio::test]
async fn another_origin_gets_no_cookie_and_no_authorization_but_still_the_referer() {
    let head = head_seen_by_the_segment_server(Manifest::OnAnotherServer).await;
    for name in ["cookie:", "authorization:", "proxy-authorization:"] {
        assert!(
            !head.contains(name),
            "{name} reached another origin: {head}"
        );
    }
    assert!(head.contains("referer:"), "the referer is kept: {head}");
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
