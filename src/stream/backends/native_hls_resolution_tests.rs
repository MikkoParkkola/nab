//! MIK-11526: how the entries of a playlist resolve. A playlist line is an
//! address read the way a browser reads it, against the URL the playlist
//! came from (after any redirect). Each test starts its own small servers.

use super::*;
use crate::test_loopback::{http_reply, serve_reply};

fn loopback_client() -> Client {
    crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .no_proxy()
        .build()
        .expect("a client for local servers")
}

fn backend_for_loopback() -> NativeHlsBackend {
    NativeHlsBackend {
        segment_cap: MAX_SEGMENT_BYTES,
        max_retries: 1,
        max_concurrent: 1,
        cookie_client: loopback_client(),
        client: loopback_client(),
    }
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
