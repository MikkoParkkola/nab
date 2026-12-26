// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Native HLS streaming backend
//!
//! Fetches and concatenates HLS segments without external dependencies.
//! Supports:
//! - Multi-quality master playlists (quality selection)
//! - VOD playlists (finite segments)
//! - Live playlists (continuous refresh)
//! - Parallel segment fetching
//! - Retry on segment failure

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use reqwest::{Client, RequestBuilder};
use std::collections::HashMap;
use std::time::Duration;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tracing::{debug, info};

use super::super::StreamQuality;
use super::super::backend::{
    BackendType, ProgressCallback, StreamBackend, StreamConfig, StreamProgress, is_cookie_header,
};

/// Native HLS streaming backend
pub struct NativeHlsBackend {
    client: Client,
    /// Same guard, and it refuses an https to http redirect hop: used for a
    /// stream that carries a browser cookie.
    cookie_client: Client,
    /// Maximum concurrent segment downloads
    max_concurrent: usize,
    /// Retry count for failed segments
    max_retries: u32,
    /// The most bytes one media segment may have (MIK-11470); always
    /// [`MAX_SEGMENT_BYTES`] outside the tests, which name a small one.
    segment_cap: usize,
    /// The guard both clients are built with, kept to check each URL a
    /// request is about to go to (the playlist, a variant, a segment): a
    /// redirect hop is checked by the clients, but the first URL of a request
    /// is not. `None` only for the test backends on plain loopback clients.
    guard: Option<crate::http_client::SsrfGuard>,
}

/// The hard cap of one media segment: 128 MiB. A segment is seconds of video
/// and far smaller; the page cap (10 MiB) would break real streams, and a
/// segment read with no bound is memory the playlist's host chooses. A segment
/// over it is refused (`BodyTooLarge`) and nothing of it is kept. The cap
/// bounds ONE segment: a VOD stream downloads up to `max_concurrent` (8) at a
/// time, so with a hostile playlist about 1 GiB can be held at once (a live
/// stream holds one). Cheaper levers if that must come down: this cap, or
/// `max_concurrent`. A constant on purpose: not a flag, a setting or an
/// environment variable (MIK-11470).
const MAX_SEGMENT_BYTES: usize = 128 * 1024 * 1024;

/// Request headers for one stream. A `Cookie` entry (any letter case) is a
/// browser cookie looked up for the manifest's host (MIK-11441), and
/// `Authorization` and `Proxy-Authorization` are held to the same rule
/// (MIK-11526): it goes only
/// to a URL of the manifest's ORIGIN (scheme, host and port), never to a
/// sibling host, another port or an http downgrade. A manifest that does not
/// parse gives no cookie anywhere (fail closed). Redirect hops are checked by
/// the HTTP client, which drops `Cookie` when the host or port changes.
struct ScopedHeaders<'a> {
    headers: &'a HashMap<String, String>,
    manifest: Option<url::Url>,
}

impl<'a> ScopedHeaders<'a> {
    fn new(manifest_url: &str, headers: &'a HashMap<String, String>) -> Self {
        Self {
            headers,
            manifest: url::Url::parse(manifest_url).ok(),
        }
    }

    /// Whether any request of this stream can carry a login or authorization
    /// header: a manifest that parses and a `Cookie`, `Authorization` or
    /// `Proxy-Authorization` entry in any case. Such a stream uses the client
    /// that refuses a hop from https to http.
    fn carries_credentials(&self) -> bool {
        self.manifest.is_some() && self.headers.keys().any(|k| is_origin_scoped(k))
    }

    fn apply(&self, mut req: RequestBuilder, url: &str) -> RequestBuilder {
        let same_site = self
            .manifest
            .as_ref()
            .is_some_and(|manifest| same_origin(manifest, url));
        for (k, v) in self.headers {
            if same_site || !is_origin_scoped(k) {
                req = req.header(k.as_str(), v.as_str());
            }
        }
        req
    }
}

/// A header that proves who the user is and so goes only to the manifest's own
/// origin: the cookie and the two authorization headers (MIK-11526). Referer,
/// Origin and the rest are not scoped on purpose: the hosts that serve the
/// media often need them (Yle's do), and scoping them would break those streams.
fn is_origin_scoped(name: &str) -> bool {
    is_cookie_header(name)
        || name.eq_ignore_ascii_case("authorization")
        || name.eq_ignore_ascii_case("proxy-authorization")
}

/// Whether `url` has the same origin (scheme, host, port) as `manifest`.
/// An opaque origin (not http or https) is never the same.
fn same_origin(manifest: &url::Url, url: &str) -> bool {
    let origin = manifest.origin();
    origin.is_tuple() && url::Url::parse(url).is_ok_and(|u| u.origin() == origin)
}

/// Whether the URL's last path segment ends in `.m3u8`, in any case (not a
/// query, an authority or a directory name). A private twin of
/// `url_path_extension` in `cmd/stream.rs`: change both together.
fn is_hls_url(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|parsed| {
        parsed
            .path_segments()
            .and_then(|mut segments| segments.next_back())
            .is_some_and(|last| last.to_ascii_lowercase().ends_with(".m3u8"))
    })
}

impl NativeHlsBackend {
    pub fn new() -> Result<Self> {
        // Guarded (MIK-11358): playlists name segment URLs, so a remote
        // playlist chooses where this client connects.
        let guard = crate::http_client::SsrfGuard::new(
            crate::ssrf::SsrfPolicy::from_env(),
            &crate::http_client::Route::Environment,
        );
        let builder = || {
            crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
                .timeout(Duration::from_secs(30))
                .pool_max_idle_per_host(16) // Keep more connections alive for speed
                .pool_idle_timeout(Duration::from_mins(1))
                .tcp_nodelay(true) // Reduce latency
        };
        let client = guard.guarded(builder(), 10).build()?;
        // For a stream that carries a browser cookie: the same checks, and a
        // hop from https to http is refused (MIK-11441).
        let cookie_client = guard.guarded_refusing_downgrade(builder(), 10).build()?;

        Ok(Self {
            client,
            cookie_client,
            max_concurrent: 8, // Higher concurrency for faster VOD downloads
            max_retries: 3,
            segment_cap: MAX_SEGMENT_BYTES,
            guard: Some(guard),
        })
    }

    /// A GET for `url` with the stream's headers, on the client whose redirect
    /// policy fits whether a cookie or an authorization header can go out. The
    /// URL is checked first: its
    /// scheme, an IP-literal host, and a proxy's own name (the clients check
    /// redirect hops and, where this machine resolves a name, the connection
    /// itself, but not the first URL). The name's own address is not pinned
    /// here: a stated limit (MIK-11415), the clients' resolver vets it where
    /// this machine resolves names.
    fn get(&self, url: &str, headers: &ScopedHeaders<'_>) -> Result<RequestBuilder> {
        if let Some(guard) = &self.guard {
            let parsed = url::Url::parse(url).with_context(|| format!("not a URL: {url}"))?;
            guard.check_literals(&parsed)?;
        }
        let client = if headers.carries_credentials() {
            &self.cookie_client
        } else {
            &self.client
        };
        Ok(headers.apply(client.get(url), url))
    }

    #[must_use]
    pub fn with_concurrency(mut self, max: usize) -> Self {
        self.max_concurrent = max;
        self
    }

    /// Parse master playlist and return quality variants
    async fn parse_master_playlist(
        &self,
        url: &str,
        headers: &ScopedHeaders<'_>,
    ) -> Result<Vec<HlsVariant>> {
        let content = self.fetch_playlist(url, headers).await?;
        let base = &content.url;

        let mut variants = Vec::new();
        let mut lines = content.text.lines().peekable();

        while let Some(line) = lines.next() {
            if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
                let attrs = Self::parse_attributes(rest);
                let bandwidth = attrs
                    .get("BANDWIDTH")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                let resolution = attrs.get("RESOLUTION").cloned();
                let codecs = attrs.get("CODECS").cloned();

                // Blank lines before the address are skipped; a tag (or the end)
                // there means the variant has no address, and the tag is left
                // for the next turn of the loop.
                while lines.peek().is_some_and(|next| is_filler_line(next)) {
                    lines.next();
                }
                if let Some(uri_line) = lines.next_if(|next| is_entry_line(next)) {
                    let uri = resolve_entry(base, uri_line);
                    let height = resolution
                        .as_ref()
                        .and_then(|r| r.split('x').nth(1))
                        .and_then(|h| h.parse().ok())
                        .unwrap_or(0);

                    variants.push(HlsVariant {
                        bandwidth,
                        height,
                        codecs,
                        uri,
                    });
                }
            }
        }

        // Sort by bandwidth (quality) descending
        variants.sort_by_key(|v| std::cmp::Reverse(v.bandwidth));

        Ok(variants)
    }

    /// Parse media playlist and return segments
    async fn parse_media_playlist(
        &self,
        url: &str,
        headers: &ScopedHeaders<'_>,
    ) -> Result<HlsPlaylist> {
        let content = self.fetch_playlist(url, headers).await?;
        let base = &content.url;

        let mut segments = Vec::new();
        let mut is_live = true;
        let mut media_sequence = 0u64;
        let mut target_duration = 10.0f64;
        let mut current_duration = 0.0f64;

        for line in content.text.lines() {
            if line.starts_with("#EXT-X-ENDLIST") {
                is_live = false;
            } else if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
                media_sequence = rest.parse().unwrap_or(0);
            } else if let Some(rest) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
                target_duration = rest.parse().unwrap_or(10.0);
            } else if let Some(rest) = line.strip_prefix("#EXTINF:") {
                current_duration = rest
                    .split(',')
                    .next()
                    .and_then(|d| d.parse().ok())
                    .unwrap_or(target_duration);
            } else if is_entry_line(line) {
                let uri = resolve_entry(base, line);
                segments.push(HlsSegment {
                    sequence: media_sequence + segments.len() as u64,
                    duration: current_duration,
                    uri,
                });
            }
        }

        Ok(HlsPlaylist {
            segments,
            is_live,
            target_duration,
            media_sequence,
        })
    }

    async fn fetch_playlist(
        &self,
        url: &str,
        headers: &ScopedHeaders<'_>,
    ) -> Result<FetchedPlaylist> {
        let req = self.get(url, headers)?;

        let resp = req
            .send()
            .await
            .with_context(|| format!("Failed to fetch playlist from {url}"))?;
        if !resp.status().is_success() {
            return Err(anyhow!(
                "Playlist fetch returned HTTP {}: {}",
                resp.status(),
                url
            ));
        }

        // Where the answer came from after any redirect: its lines resolve here.
        let final_url = resp.url().clone();

        // Under the 10 MiB size cap (MIK-11469); a media segment has its own,
        // larger one (`MAX_SEGMENT_BYTES`, MIK-11470).
        let text = crate::http_client::read_text_capped(resp)
            .await
            .with_context(|| format!("Failed to read playlist body from {url}"))?;
        Ok(FetchedPlaylist {
            text,
            url: final_url,
        })
    }

    async fn fetch_segment(&self, url: &str, headers: &ScopedHeaders<'_>) -> Result<bytes::Bytes> {
        let mut last_error = None;

        for attempt in 0..self.max_retries {
            // A refused URL is not retried.
            let req = self.get(url, headers)?;

            match req.send().await {
                Ok(resp) if resp.status().is_success() => {
                    // Under the segment cap (MIK-11470): a body over it is
                    // refused whole, not kept in part, and not retried.
                    return crate::http_client::read_bytes_capped_to(resp, self.segment_cap)
                        .await
                        .with_context(|| format!("Failed to read segment body from {url}"));
                }
                Ok(resp) => {
                    last_error = Some(anyhow!(
                        "Segment fetch returned HTTP {}: {}",
                        resp.status(),
                        url
                    ));
                }
                Err(e) => {
                    last_error = Some(
                        anyhow::Error::new(e).context(format!("Segment request failed: {url}")),
                    );
                }
            }

            if attempt < self.max_retries - 1 {
                tokio::time::sleep(Duration::from_millis(500 * (u64::from(attempt) + 1))).await;
            }
        }

        Err(last_error.unwrap_or_else(|| anyhow!("Segment fetch exhausted all retries: {url}")))
    }

    fn parse_attributes(attr_str: &str) -> HashMap<String, String> {
        let mut attrs = HashMap::new();
        let mut chars = attr_str.chars().peekable();

        while chars.peek().is_some() {
            // Parse key
            let key: String = chars.by_ref().take_while(|&c| c != '=').collect();

            if key.is_empty() {
                break;
            }

            // Parse value (handle quoted values)
            let value = if chars.peek() == Some(&'"') {
                chars.next(); // consume opening quote
                let v: String = chars.by_ref().take_while(|&c| c != '"').collect();
                chars.next(); // consume comma if present
                v
            } else {
                chars.by_ref().take_while(|&c| c != ',').collect()
            };

            attrs.insert(key.trim().to_string(), value.trim().to_string());
        }

        attrs
    }

    fn select_variant(variants: &[HlsVariant], quality: StreamQuality) -> Option<&HlsVariant> {
        if variants.is_empty() {
            return None;
        }

        match quality {
            StreamQuality::Best => variants.first(),
            StreamQuality::Worst => variants.last(),
            StreamQuality::Specific(height) => {
                // Wrap acceptable: video heights are well within i32 range
                #[allow(clippy::cast_possible_wrap)]
                // Find closest match
                variants
                    .iter()
                    .min_by_key(|v| (v.height as i32 - height as i32).abs())
            }
        }
    }

    async fn stream_live_with_duration<W: AsyncWrite + Unpin + Send>(
        &self,
        playlist_url: &str,
        headers: &ScopedHeaders<'_>,
        output: &mut W,
        progress: Option<&ProgressCallback>,
        start_time: std::time::Instant,
        duration_secs: Option<u64>,
    ) -> Result<()> {
        let mut last_sequence = 0u64;
        let mut bytes_downloaded = 0u64;
        let mut segments_completed = 0u32;

        loop {
            // Check if we've reached duration limit
            if let Some(max_dur) = duration_secs
                && start_time.elapsed().as_secs() >= max_dur
            {
                info!("Duration limit reached ({max_dur}s), stopping live stream");
                break;
            }

            let playlist = self.parse_media_playlist(playlist_url, headers).await?;

            // Find new segments
            let new_segments: Vec<_> = playlist
                .segments
                .iter()
                .filter(|s| s.sequence > last_sequence)
                .collect();

            if !new_segments.is_empty() {
                debug!("Found {} new segments", new_segments.len());

                for seg in new_segments {
                    let data = self.fetch_segment(&seg.uri, headers).await?;
                    bytes_downloaded += data.len() as u64;
                    segments_completed += 1;
                    last_sequence = seg.sequence;

                    output.write_all(&data).await?;

                    if let Some(cb) = progress {
                        cb(StreamProgress {
                            bytes_downloaded,
                            segments_completed,
                            segments_total: None,
                            elapsed_seconds: start_time.elapsed().as_secs_f64(),
                        });
                    }

                    // Check duration limit after each segment
                    if let Some(max_dur) = duration_secs
                        && start_time.elapsed().as_secs() >= max_dur
                    {
                        info!("Duration limit reached ({max_dur}s), stopping live stream");
                        return Ok(());
                    }
                }
            }

            // Check if stream ended
            if !playlist.is_live {
                break;
            }

            // Wait before next poll (half of target duration is typical)
            tokio::time::sleep(Duration::from_secs_f64(playlist.target_duration / 2.0)).await;
        }

        Ok(())
    }

    /// Internal streaming with optional duration limit
    async fn stream_to_internal<W: AsyncWrite + Unpin + Send>(
        &self,
        manifest_url: &str,
        config: &StreamConfig,
        output: &mut W,
        progress: Option<ProgressCallback>,
        duration_secs: Option<u64>,
    ) -> Result<()> {
        let headers = &ScopedHeaders::new(manifest_url, &config.headers);
        let start_time = std::time::Instant::now();

        // Check if master playlist (has variants) or media playlist (has segments)
        let content = self.fetch_playlist(manifest_url, headers).await?;
        let is_master = content.text.contains("#EXT-X-STREAM-INF:");

        let media_url = if is_master {
            let variants = self.parse_master_playlist(manifest_url, headers).await?;
            debug!("Found {} quality variants", variants.len());

            let variant = Self::select_variant(&variants, config.quality)
                .ok_or_else(|| anyhow!("No suitable quality variant found"))?;

            info!(
                "Selected variant: {}p @ {} bps",
                variant.height, variant.bandwidth
            );
            variant.uri.clone()
        } else {
            manifest_url.to_string()
        };

        let playlist = self.parse_media_playlist(&media_url, headers).await?;
        info!(
            "Playlist: {} segments, live={}",
            playlist.segments.len(),
            playlist.is_live
        );

        let total_segments = if playlist.is_live {
            None
        } else {
            // Truncation acceptable: segment count fits comfortably in u32
            #[allow(clippy::cast_possible_truncation)]
            Some(playlist.segments.len() as u32)
        };
        let mut bytes_downloaded = 0u64;
        let mut segments_completed = 0u32;

        // For VOD: fetch all segments in order with limited concurrency
        // For live: continuously poll and fetch new segments
        if playlist.is_live {
            self.stream_live_with_duration(
                &media_url,
                headers,
                output,
                progress.as_ref(),
                start_time,
                duration_secs,
            )
            .await?;
        } else {
            // Calculate max segments if duration is limited
            let max_segments = duration_secs.and_then(|dur| {
                if playlist.segments.is_empty() {
                    None
                } else {
                    // Estimate segments from target duration
                    let avg_seg_duration = playlist.target_duration;
                    // Truncation/sign/precision acceptable: segment count is a finite non-negative value
                    #[allow(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        clippy::cast_precision_loss
                    )]
                    Some((dur as f64 / avg_seg_duration).ceil() as usize)
                }
            });

            let segments_to_fetch = if let Some(max) = max_segments {
                playlist.segments.iter().take(max).collect::<Vec<_>>()
            } else {
                playlist.segments.iter().collect::<Vec<_>>()
            };

            // Fetch segments with concurrency
            for chunk in segments_to_fetch.chunks(self.max_concurrent) {
                let futures: Vec<_> = chunk
                    .iter()
                    .map(|seg| self.fetch_segment(&seg.uri, headers))
                    .collect();

                let results = futures::future::join_all(futures).await;

                for result in results {
                    let data = result?;
                    bytes_downloaded += data.len() as u64;
                    segments_completed += 1;

                    output.write_all(&data).await?;

                    if let Some(cb) = &progress {
                        cb(StreamProgress {
                            bytes_downloaded,
                            segments_completed,
                            segments_total: total_segments,
                            elapsed_seconds: start_time.elapsed().as_secs_f64(),
                        });
                    }
                }
            }
        }

        output.flush().await?;
        Ok(())
    }
}

#[async_trait]
impl StreamBackend for NativeHlsBackend {
    fn backend_type(&self) -> BackendType {
        BackendType::Native
    }

    fn can_handle(&self, manifest_url: &str, encrypted: bool) -> bool {
        // Native backend handles unencrypted HLS only
        !encrypted && is_hls_url(manifest_url)
    }

    async fn stream_to<W: AsyncWrite + Unpin + Send>(
        &self,
        manifest_url: &str,
        config: &StreamConfig,
        output: &mut W,
        progress: Option<ProgressCallback>,
    ) -> Result<()> {
        self.stream_to_internal(manifest_url, config, output, progress, None)
            .await
    }

    async fn stream_to_file(
        &self,
        manifest_url: &str,
        config: &StreamConfig,
        path: &std::path::Path,
        progress: Option<ProgressCallback>,
        duration_secs: Option<u64>,
    ) -> Result<()> {
        let file = tokio::fs::File::create(path).await?;
        let mut writer = tokio::io::BufWriter::new(file);
        let streamed = self
            .stream_to_internal(manifest_url, config, &mut writer, progress, duration_secs)
            .await;
        // A `BufWriter` is not flushed when it is dropped, so on every error
        // return the tail of the segments already written would be lost with
        // it (a network error mid-stream, a refused segment: MIK-11470). Flush
        // after any outcome; the stream's own error stays the one returned, and a
        // flush error is surfaced when nothing else failed.
        let flushed = writer.flush().await;
        match (streamed, flushed) {
            (Err(error), Err(flush_error)) => Err(error.context(format!(
                "and the output file could not be flushed: {flush_error}"
            ))),
            (Err(error), Ok(())) => Err(error),
            (Ok(()), flushed) => Ok(flushed?),
        }
    }
}

/// A playlist as the server answered: its text, and the URL the answer came
/// from once redirects were followed (MIK-11526).
#[derive(Debug)]
struct FetchedPlaylist {
    text: String,
    url: url::Url,
}

/// Whether a playlist line is an entry: not a tag or comment, and not empty.
/// The URL parser strips spaces and control characters from both ends of a
/// link, so a line of blanks would read as a link to the playlist itself, and
/// so would a comment with blanks in front of its `#` (the playlist would then
/// be fetched as media). The blanks are skipped here before the test.
fn is_entry_line(line: &str) -> bool {
    let shown = line.trim_start_matches(|c: char| c <= ' ');
    !shown.is_empty() && !shown.starts_with('#')
}

/// A line the master parser passes over on the way from a variant tag to its
/// address: a blank line, or a comment (a `#` line that is not a tag). A tag
/// (`#EXT...`) is not filler: it ends the search and is left for the loop.
fn is_filler_line(line: &str) -> bool {
    let shown = line.trim_start_matches(|c: char| c <= ' ');
    shown.is_empty() || (shown.starts_with('#') && !shown.starts_with("#EXT"))
}

/// The address a playlist line names, read the way a browser reads a link (the
/// URL standard, not RFC 3986) against the URL the playlist came from. The line
/// goes to the parser untouched. A line that cannot be an address is kept as it
/// is, so the request for that one entry fails and names it; an entry that is
/// never requested (another variant, a segment already played) costs nothing.
fn resolve_entry(base: &url::Url, line: &str) -> String {
    base.join(line)
        .map_or_else(|_| line.to_owned(), String::from)
}

#[derive(Debug, Clone)]
struct HlsVariant {
    bandwidth: u64,
    height: u32,
    #[allow(dead_code)]
    codecs: Option<String>,
    uri: String,
}

#[derive(Debug)]
struct HlsPlaylist {
    segments: Vec<HlsSegment>,
    is_live: bool,
    target_duration: f64,
    #[allow(dead_code)]
    media_sequence: u64,
}

#[derive(Debug, Clone)]
struct HlsSegment {
    sequence: u64,
    #[allow(dead_code)]
    duration: f64,
    uri: String,
}

#[cfg(test)]
#[path = "native_hls_resolution_tests.rs"]
mod resolution_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// The cookie origin check: scheme, host and port must all match.
    #[test]
    fn same_origin_needs_scheme_host_and_port() {
        let manifest = url::Url::parse("https://areena.yle.fi/v/index.m3u8").unwrap();
        for (url, expect) in [
            ("https://areena.yle.fi/other/seg.ts", true),
            ("https://AREENA.yle.fi:443/seg.ts", true), // explicit default port
            ("http://areena.yle.fi/seg.ts", false),     // scheme downgrade
            ("https://areena.yle.fi:8443/seg.ts", false), // other port
            ("https://cdn.yle.fi/seg.ts", false),       // sibling host
            ("https://yle.fi/seg.ts", false),           // parent host
            ("not a url", false),
        ] {
            assert_eq!(same_origin(&manifest, url), expect, "{url}");
        }
        let opaque = url::Url::parse("data:text/plain,x").unwrap();
        assert!(!same_origin(&opaque, "data:text/plain,x"));
    }

    /// `apply` sends a `Cookie` header (any case) only to the manifest origin;
    /// the other headers this test uses are not scoped (the authorization
    /// headers have their own test); an unparseable manifest sends none.
    #[test]
    fn scoped_headers_gate_the_cookie_in_any_case() {
        let client = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
            .build()
            .unwrap();
        for name in ["Cookie", "cookie", "COOKIE"] {
            let mut map = HashMap::new();
            map.insert(name.to_string(), "sid=secret-11441".to_string());
            map.insert("Referer".to_string(), "https://areena.yle.fi".to_string());
            let scoped = ScopedHeaders::new("https://areena.yle.fi/v/index.m3u8", &map);
            let built =
                |h: &ScopedHeaders<'_>, url: &str| h.apply(client.get(url), url).build().unwrap();
            let same = built(&scoped, "https://areena.yle.fi/v/a.ts");
            assert_eq!(same.headers().len(), 2, "{name}: {:?}", same.headers());
            let other = built(&scoped, "https://cdn.example.com/a.ts");
            assert_eq!(other.headers().len(), 1, "{name}: {:?}", other.headers());
            assert!(other.headers().contains_key("referer"));
            let broken = ScopedHeaders::new("not a url", &map);
            let none = built(&broken, "https://areena.yle.fi/v/a.ts");
            assert_eq!(none.headers().len(), 1, "{name}: {:?}", none.headers());
        }
    }

    /// A stream uses the downgrade-refusing client only when a cookie can go
    /// out: not without a Cookie entry, not with a manifest that does not parse.
    /// RED before: the stub always says no.
    #[test]
    fn a_stream_carries_a_cookie_only_with_an_entry_and_a_manifest() {
        let mut with = HashMap::new();
        with.insert("cookie".to_string(), "sid=1".to_string());
        let mut without = HashMap::new();
        without.insert("Referer".to_string(), "https://a.test".to_string());
        assert!(ScopedHeaders::new("https://a.test/m.m3u8", &with).carries_credentials());
        assert!(!ScopedHeaders::new("https://a.test/m.m3u8", &without).carries_credentials());
        assert!(!ScopedHeaders::new("not a url", &with).carries_credentials());
    }

    /// HLS is the extension of the URL's last path segment, in any case: an
    /// upper-case `.M3U8` is handled, `.m3u8` in a query or a directory name
    /// is not. RED before: a case-sensitive substring test.
    #[test]
    fn can_handle_reads_the_path_extension() {
        let backend = NativeHlsBackend::new().unwrap();
        for (url, expect) in [
            ("https://h.test/v/index.m3u8", true),
            ("https://h.test/v/index.M3U8?x=.mpd", true),
            ("https://h.test/v/a.mpd?x=.m3u8", false),
            ("https://h.test/v.m3u8/seg.ts", false),
        ] {
            assert_eq!(backend.can_handle(url, false), expect, "{url}");
        }
    }

    #[test]
    fn test_parse_attributes() {
        let attrs = NativeHlsBackend::parse_attributes("BANDWIDTH=1280000,RESOLUTION=720x480");
        assert_eq!(attrs.get("BANDWIDTH"), Some(&"1280000".to_string()));
        assert_eq!(attrs.get("RESOLUTION"), Some(&"720x480".to_string()));
    }

    #[test]
    fn test_parse_attributes_quoted_codecs() {
        let attrs = NativeHlsBackend::parse_attributes(
            "CODECS=\"avc1.4d401f,mp4a.40.2\",BANDWIDTH=2000000",
        );
        assert_eq!(
            attrs.get("CODECS"),
            Some(&"avc1.4d401f,mp4a.40.2".to_string())
        );
        assert_eq!(attrs.get("BANDWIDTH"), Some(&"2000000".to_string()));
    }

    #[test]
    fn test_parse_attributes_empty() {
        let attrs = NativeHlsBackend::parse_attributes("");
        assert!(attrs.is_empty());
    }

    #[test]
    fn test_select_variant_best() {
        let variants = vec![
            HlsVariant {
                bandwidth: 5_000_000,
                height: 1080,
                codecs: None,
                uri: "1080p.m3u8".into(),
            },
            HlsVariant {
                bandwidth: 2_000_000,
                height: 720,
                codecs: None,
                uri: "720p.m3u8".into(),
            },
            HlsVariant {
                bandwidth: 500_000,
                height: 360,
                codecs: None,
                uri: "360p.m3u8".into(),
            },
        ];

        let best = NativeHlsBackend::select_variant(&variants, StreamQuality::Best).unwrap();
        assert_eq!(best.height, 1080);
    }

    #[test]
    fn test_select_variant_worst() {
        let variants = vec![
            HlsVariant {
                bandwidth: 5_000_000,
                height: 1080,
                codecs: None,
                uri: "1080p.m3u8".into(),
            },
            HlsVariant {
                bandwidth: 500_000,
                height: 360,
                codecs: None,
                uri: "360p.m3u8".into(),
            },
        ];

        let worst = NativeHlsBackend::select_variant(&variants, StreamQuality::Worst).unwrap();
        assert_eq!(worst.height, 360);
    }

    #[test]
    fn test_select_variant_specific() {
        let variants = vec![
            HlsVariant {
                bandwidth: 5_000_000,
                height: 1080,
                codecs: None,
                uri: "1080p.m3u8".into(),
            },
            HlsVariant {
                bandwidth: 2_000_000,
                height: 720,
                codecs: None,
                uri: "720p.m3u8".into(),
            },
            HlsVariant {
                bandwidth: 500_000,
                height: 360,
                codecs: None,
                uri: "360p.m3u8".into(),
            },
        ];

        let specific =
            NativeHlsBackend::select_variant(&variants, StreamQuality::Specific(700)).unwrap();
        assert_eq!(specific.height, 720, "should pick closest to 700p");
    }

    #[test]
    fn test_select_variant_empty() {
        let variants: Vec<HlsVariant> = vec![];
        assert!(NativeHlsBackend::select_variant(&variants, StreamQuality::Best).is_none());
    }

    #[test]
    fn test_can_handle_hls() {
        let backend = NativeHlsBackend::new().unwrap();
        assert!(backend.can_handle("https://example.com/stream.m3u8", false));
    }

    #[test]
    fn test_can_handle_encrypted_rejected() {
        let backend = NativeHlsBackend::new().unwrap();
        assert!(
            !backend.can_handle("https://example.com/stream.m3u8", true),
            "native backend should not handle encrypted streams"
        );
    }

    #[test]
    fn test_can_handle_non_hls() {
        let backend = NativeHlsBackend::new().unwrap();
        assert!(!backend.can_handle("https://example.com/stream.mpd", false));
        assert!(!backend.can_handle("https://example.com/video.mp4", false));
    }

    /// A backend on plain loopback clients (no proxy, no guard), one retry, and
    /// the given segment cap.
    pub(super) fn plain_backend(segment_cap: usize) -> NativeHlsBackend {
        let plain = || {
            crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
                .no_proxy()
                .build()
                .unwrap()
        };
        NativeHlsBackend {
            client: plain(),
            cookie_client: plain(),
            max_concurrent: 1,
            max_retries: 1,
            segment_cap,
            guard: None,
        }
    }

    /// A backend with the real clients' own guard replaced by `guard`, on the
    /// plain loopback clients, so a test can name the guard's proxies.
    pub(super) fn guarded_backend(guard: crate::http_client::SsrfGuard) -> NativeHlsBackend {
        NativeHlsBackend {
            guard: Some(guard),
            ..plain_backend(MAX_SEGMENT_BYTES)
        }
    }

    /// Nothing is requested for a first URL at a private or loopback IP
    /// literal: not a playlist, not a segment. RED before: the first URL of a
    /// request was not checked, only redirect hops, so the server is asked.
    #[tokio::test]
    async fn a_first_url_at_a_private_literal_is_not_requested() {
        use crate::test_loopback::{http_reply, serve_reply};

        let headers = HashMap::new();
        let backend = NativeHlsBackend::new().unwrap();

        let (port, heads) = serve_reply(http_reply("200 OK", "", b"#EXTM3U\n"));
        let url = format!("http://127.0.0.1:{port}/list.m3u8");
        let playlist = backend
            .fetch_playlist(&url, &ScopedHeaders::new(&url, &headers))
            .await
            .expect_err("a loopback playlist is refused");
        assert!(
            crate::http_client::is_ssrf_refusal(&playlist),
            "refused for another reason: {playlist:#}"
        );

        let (port, segment_heads) = serve_reply(http_reply("200 OK", "", b"segment"));
        let url = format!("http://127.0.0.1:{port}/seg.ts");
        let segment = backend
            .fetch_segment(&url, &ScopedHeaders::new(&url, &headers))
            .await
            .expect_err("a loopback segment is refused");
        assert!(
            crate::http_client::is_ssrf_refusal(&segment),
            "refused for another reason: {segment:#}"
        );
        assert!(
            heads.lock().unwrap().is_empty() && segment_heads.lock().unwrap().is_empty(),
            "a request reached the server: {:?} {:?}",
            heads.lock().unwrap(),
            segment_heads.lock().unwrap()
        );
    }

    /// A first URL named like a proxy of the client is refused, not requested:
    /// the proxy's own name is exempt from the address check at dial.
    /// RED before: nothing refuses it.
    #[tokio::test]
    async fn a_first_url_named_like_a_configured_proxy_is_refused() {
        let backend = guarded_backend(crate::http_client::SsrfGuard::exempting_for_test(&[
            "proxy.lan",
        ]));
        let headers = HashMap::new();
        for url in ["http://proxy.lan/list.m3u8", "http://PROXY.lan./seg.ts"] {
            let playlist = backend
                .fetch_playlist(url, &ScopedHeaders::new(url, &headers))
                .await
                .expect_err("the proxy's own name is refused");
            assert!(
                format!("{playlist:#}").contains("name of a configured proxy"),
                "{url}: refused for another reason: {playlist:#}"
            );
            let segment = backend
                .fetch_segment(url, &ScopedHeaders::new(url, &headers))
                .await
                .expect_err("the proxy's own name is refused");
            assert!(
                format!("{segment:#}").contains("name of a configured proxy"),
                "{url}: refused for another reason: {segment:#}"
            );
        }
    }

    /// A disallowed scheme in a playlist's segment line is refused before a
    /// request, not handed to the client.
    #[tokio::test]
    async fn a_segment_with_a_scheme_other_than_http_is_refused() {
        let backend = guarded_backend(crate::http_client::SsrfGuard::exempting_for_test(&[]));
        let headers = HashMap::new();
        let url = "file:///etc/hosts";
        let refused = backend
            .fetch_segment(url, &ScopedHeaders::new(url, &headers))
            .await
            .expect_err("a file URL is refused");
        assert!(
            crate::http_client::is_ssrf_refusal(&refused),
            "refused for another reason: {refused:#}"
        );
    }

    /// MIK-11469: the playlist is read under the 10 MiB cap. A playlist that
    /// size is not a playlist; read whole, it is memory the stream's server
    /// chose. A small playlist reads as before (the control).
    #[tokio::test]
    async fn a_playlist_over_the_cap_is_refused() {
        use crate::http_client::BodyTooLarge;
        use crate::test_loopback::{http_reply, serve_reply};

        let backend = plain_backend(MAX_SEGMENT_BYTES);
        let headers = HashMap::new();

        let (port, _) = serve_reply(http_reply("200 OK", "", b"#EXTM3U\n"));
        let url = format!("http://127.0.0.1:{port}/list.m3u8");
        let small = backend
            .fetch_playlist(&url, &ScopedHeaders::new(&url, &headers))
            .await
            .expect("a small playlist reads");
        assert_eq!(small.text, "#EXTM3U\n");

        let big = vec![b'#'; crate::ssrf::DEFAULT_MAX_BODY_SIZE + 1];
        let (port, _) = serve_reply(http_reply("200 OK", "", &big));
        let url = format!("http://127.0.0.1:{port}/list.m3u8");
        let refused = backend
            .fetch_playlist(&url, &ScopedHeaders::new(&url, &headers))
            .await
            .expect_err("a playlist over the cap is refused");
        assert!(
            refused
                .chain()
                .any(|cause| cause.downcast_ref::<BodyTooLarge>().is_some()),
            "not the typed refusal: {refused:#}"
        );
    }

    /// MIK-11470: a media segment has its own hard cap, 128 MiB, a constant.
    /// The real backend is built with exactly that number, so the path the
    /// stream takes cannot use another one while the tests below name a small
    /// cap to stay cheap.
    #[test]
    fn a_segment_is_capped_at_128_mib_by_the_real_backend() {
        assert_eq!(MAX_SEGMENT_BYTES, 128 * 1024 * 1024);
        let backend = NativeHlsBackend::new().unwrap();
        assert_eq!(backend.segment_cap, MAX_SEGMENT_BYTES);
    }

    /// MIK-11470: a segment over the cap is refused with the typed refusal that
    /// names the cap, and nothing of it is returned; one exactly at the cap, and
    /// one a byte under, come back whole (the controls).
    #[tokio::test]
    async fn a_segment_over_the_cap_is_refused_and_nothing_is_kept() {
        use crate::http_client::BodyTooLarge;
        use crate::test_loopback::{http_reply, serve_reply};

        let cap = 4096;
        let backend = plain_backend(cap);
        let headers = HashMap::new();
        let serve = |len: usize| {
            let (port, _) = serve_reply(http_reply("200 OK", "", &vec![b'v'; len]));
            format!("http://127.0.0.1:{port}/seg.ts")
        };

        for len in [cap - 1, cap] {
            let url = serve(len);
            let whole = backend
                .fetch_segment(&url, &ScopedHeaders::new(&url, &headers))
                .await
                .expect("a segment within the cap is read");
            assert_eq!(whole.len(), len);
        }

        let url = serve(cap + 1);
        let refused = backend
            .fetch_segment(&url, &ScopedHeaders::new(&url, &headers))
            .await
            .expect_err("a segment over the cap is refused");
        let typed = refused
            .chain()
            .find_map(|cause| cause.downcast_ref::<BodyTooLarge>());
        assert_eq!(typed.map(|refusal| refusal.cap), Some(cap), "{refused:#}");
    }

    /// MIK-11470: the hostile case the cap exists for: a chunked segment (no
    /// `Content-Length`) whose body never finishes. It is refused once the
    /// count of bytes read passes the cap, so no wait for a missing last chunk.
    #[tokio::test]
    async fn a_chunked_segment_that_never_ends_is_refused_at_the_cap() {
        use crate::http_client::BodyTooLarge;
        use crate::test_loopback::serve_stalling;

        let cap = 4096;
        let backend = plain_backend(cap);
        let headers = HashMap::new();
        let (port, _) = serve_stalling(cap + 1);
        let url = format!("http://127.0.0.1:{port}/seg.ts");
        let read = tokio::time::timeout(
            Duration::from_secs(20),
            backend.fetch_segment(&url, &ScopedHeaders::new(&url, &headers)),
        )
        .await
        .expect("the read hung: it waited for a body that has no end");
        let refused = read.expect_err("the body passed the cap");
        assert!(
            refused
                .chain()
                .any(|cause| cause.downcast_ref::<BodyTooLarge>().is_some()),
            "not the typed refusal: {refused:#}"
        );
    }

    /// MIK-11470: a refusal, like any other error, must not lose what was
    /// already streamed. Two segments: the first is whole in the output file
    /// when the second is refused. A buffered writer does not flush when it is
    /// dropped, so the bytes of the first segment, still in its buffer, were lost
    /// on every error return.
    #[tokio::test]
    async fn a_refused_segment_keeps_the_bytes_of_the_segments_before_it() {
        use crate::http_client::BodyTooLarge;
        use crate::test_loopback::{http_reply, serve_reply};

        let cap = 4096;
        let backend = plain_backend(cap);
        let first = vec![b'1'; 100];
        let serve_segment = |body: &[u8]| {
            let (port, _) = serve_reply(http_reply("200 OK", "", body));
            format!("http://127.0.0.1:{port}/seg.ts")
        };
        let playlist = format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:0\n\
             #EXTINF:4.0,\n{}\n#EXTINF:4.0,\n{}\n#EXT-X-ENDLIST\n",
            serve_segment(&first),
            serve_segment(&vec![b'2'; cap + 1]),
        );
        // The stream reads the manifest twice (the kind check, then the media
        // playlist parse); this server answers every request, and the count
        // below says it was asked exactly twice.
        let (port, manifest_requests) = serve_reply(http_reply("200 OK", "", playlist.as_bytes()));
        let url = format!("http://127.0.0.1:{port}/list.m3u8");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.ts");
        let config = StreamConfig {
            quality: StreamQuality::Best,
            headers: HashMap::new(),
            cookies: None,
        };

        let streamed = tokio::time::timeout(
            Duration::from_secs(20),
            backend.stream_to_file(&url, &config, &path, None, None),
        )
        .await
        .expect("the stream hung instead of ending with the refusal");
        let refused = streamed.expect_err("the second segment is over the cap");
        assert!(
            refused
                .chain()
                .any(|cause| cause.downcast_ref::<BodyTooLarge>().is_some()),
            "not the typed refusal: {refused:#}"
        );
        assert_eq!(manifest_requests.lock().unwrap().len(), 2);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            first,
            "the first segment is whole in the file"
        );
    }
}
