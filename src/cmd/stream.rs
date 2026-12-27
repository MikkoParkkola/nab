// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
use anyhow::{Context, Result};
use nab::stream::StreamProvider;
use nab::stream::provider::{SeriesInfo, StreamInfo};
use nab::stream::providers::{DrProvider, NrkProvider, SvtProvider, YleProvider};

use super::resolve_browser_name;

/// Configuration for the `nab stream` command.
#[allow(clippy::struct_excessive_bools)] // 1:1 map of CLI boolean flags
pub struct StreamCmdConfig {
    pub source: String,
    pub id: String,
    pub output: String,
    pub quality: String,
    pub force_native: bool,
    pub force_ffmpeg: bool,
    pub info_only: bool,
    pub list_episodes: bool,
    pub cookies: String,
    pub duration: Option<String>,
    pub ffmpeg_opts: Option<String>,
    pub player: Option<String>,
}

fn write_stream_info<W: std::io::Write>(
    writer: &mut W,
    stream_info: &nab::stream::provider::StreamInfo,
) -> Result<()> {
    writeln!(writer, "Title: {}", stream_info.title).context("Failed to write stream title")?;
    if let Some(ref desc) = stream_info.description {
        writeln!(writer, "Description: {desc}").context("Failed to write stream description")?;
    }
    if let Some(dur) = stream_info.duration_seconds {
        writeln!(writer, "Duration: {}:{:02}", dur / 60, dur % 60)
            .context("Failed to write stream duration")?;
    }
    writeln!(writer, "Live: {}", stream_info.is_live).context("Failed to write live flag")?;
    writeln!(writer, "Manifest: {}", stream_info.manifest_url)
        .context("Failed to write manifest URL")?;
    if let Some(ref thumb) = stream_info.thumbnail_url {
        writeln!(writer, "Thumbnail: {thumb}").context("Failed to write thumbnail URL")?;
    }
    writer
        .flush()
        .context("Failed to flush stream info output")?;
    Ok(())
}

fn write_series_listing<W: std::io::Write>(
    writer: &mut W,
    series: &nab::stream::provider::SeriesInfo,
) -> Result<()> {
    writeln!(writer, "Series: {}", series.title).context("Failed to write series title")?;
    writeln!(writer, "Episodes: {}", series.episodes.len())
        .context("Failed to write episode count")?;
    for ep in &series.episodes {
        let duration = ep
            .duration_seconds
            .map(|d| format!(" ({}:{:02})", d / 60, d % 60))
            .unwrap_or_default();
        let ep_num = ep
            .episode_number
            .map(|n| format!("E{n}"))
            .unwrap_or_default();
        let season = ep
            .season_number
            .map(|n| format!("S{n}"))
            .unwrap_or_default();
        writeln!(
            writer,
            "  {} {}{}: {}{}",
            ep.id, season, ep_num, ep.title, duration
        )
        .context("Failed to write episode listing")?;
    }
    writer
        .flush()
        .context("Failed to flush series listing output")?;
    Ok(())
}

/// A content screen for one provider-supplied value: the value, a fixed
/// placeholder when it is withheld, or an error under the refuse policy.
type Screen<'a> = &'a dyn Fn(&str) -> Result<String>;

/// The screen `nab stream` applies to what a provider's service sent: the
/// placeholder when a decoded view of the value matches a signature, an error
/// under the refuse policy.
fn screen_value(text: &str) -> Result<String> {
    nab::security::guard_server_url(text, "cli_stream")
}

/// What a withheld `yle-dl` message prints as, the same words the screen uses.
const WITHHELD_NOTE: &str = "[withheld by the content screen]";

/// `info` as it may be printed: every text field the service chose, screened.
/// The manifest URL used to stream stays with the caller's own copy.
fn screened_stream_info(info: &StreamInfo, screen: Screen<'_>) -> Result<StreamInfo> {
    let mut shown = info.clone();
    // The copy carries only what is printed: a field no writer prints today
    // cannot start to print unscreened if a writer is extended.
    shown.id.clear();
    shown.qualities.clear();
    shown.title = screen(&info.title)?;
    shown.description = info.description.as_deref().map(screen).transpose()?;
    shown.manifest_url = screen(&info.manifest_url)?;
    shown.thumbnail_url = info.thumbnail_url.as_deref().map(screen).transpose()?;
    Ok(shown)
}

/// `series` as it may be printed: its title and every episode's id and title.
fn screened_series(series: &SeriesInfo, screen: Screen<'_>) -> Result<SeriesInfo> {
    let mut shown = series.clone();
    shown.id.clear();
    shown.title = screen(&series.title)?;
    for episode in &mut shown.episodes {
        episode.publish_date = None;
        episode.id = screen(&episode.id)?;
        episode.title = screen(&episode.title)?;
    }
    Ok(shown)
}

/// `--info`: screen every field first, then write; a refused field ends the
/// command before anything is written.
fn print_stream_info<W: std::io::Write>(
    writer: &mut W,
    info: &StreamInfo,
    screen: Screen<'_>,
) -> Result<()> {
    let shown = screened_stream_info(info, screen)?;
    write_stream_info(writer, &shown)
}

/// `--list`: screen every field first, then write.
fn print_series_listing<W: std::io::Write>(
    writer: &mut W,
    series: &SeriesInfo,
    screen: Screen<'_>,
) -> Result<()> {
    let shown = screened_series(series, screen)?;
    write_series_listing(writer, &shown)
}

/// The progress line that names the stream.
fn title_line(info: &StreamInfo, screen: Screen<'_>) -> Result<String> {
    Ok(format!("📺 {}", screen(&info.title)?))
}

/// The progress line for a failed `yle-dl` run: its message carries what the
/// tool printed. A withheld message prints as the placeholder, never ends the
/// command, since the stream goes on with the preview URL.
fn yle_failure_line(error: &anyhow::Error, screen: Screen<'_>) -> String {
    // URLs first: the screen must not see a signed URL it could quote back.
    // (A refusal here prints this command's own placeholder: the stream goes on.)
    let message = screen(&super::shown_text::reduce_urls(&error.to_string()))
        .unwrap_or_else(|_| WITHHELD_NOTE.to_owned());
    format!("   ⚠️  yle-dl failed: {message}")
}

#[allow(clippy::too_many_lines)] // 323 lines — backend dispatch (ffmpeg/native/streamlink) is inherently branchy
pub async fn cmd_stream(cfg: &StreamCmdConfig) -> Result<()> {
    use nab::stream::{
        StreamBackend, StreamQuality,
        backend::StreamConfig,
        backends::{FfmpegBackend, NativeHlsBackend},
        providers::GenericHlsProvider,
    };
    use std::collections::HashMap;
    use std::process::Stdio;
    use tokio::io::{AsyncWriteExt, stdout};

    use super::output::ReaderWriter;

    // Parse quality
    let stream_quality = match cfg.quality.to_lowercase().as_str() {
        "best" => StreamQuality::Best,
        "worst" => StreamQuality::Worst,
        q => q
            .parse::<u32>()
            .map_or(StreamQuality::Best, StreamQuality::Specific),
    };

    // Select provider based on source
    let Some(kind) = select_source(&cfg.source, &cfg.id)? else {
        anyhow::bail!(
            "Unknown source: '{}'.\n\
             Available sources: {}\n\
             Or pass a direct stream URL (http/https with .m3u8/.mpd extension)",
            cfg.source,
            source_list()
        );
    };
    // Providers match programme URLs by scheme and host: give them the
    // canonical form, not what was typed.
    let id = normalise_programme_url(kind, &cfg.id)?;
    let provider: Box<dyn StreamProvider> = match kind {
        Source::Yle => Box::new(YleProvider::new()?),
        Source::Svt => Box::new(SvtProvider::new()?),
        Source::Nrk => Box::new(NrkProvider::new()?),
        Source::Dr => Box::new(DrProvider::new()?),
        Source::Generic => Box::new(GenericHlsProvider::new()),
    };

    diag!("🎬 Provider: {}", provider.name());
    if let Some(notice) = experimental_notice(kind) {
        diag!("⚠️  {notice}");
    }

    // List episodes mode
    if cfg.list_episodes {
        diag!("📋 Listing episodes for: {id}");
        let series = provider.list_series(&id).await?;
        let mut stdout = ReaderWriter(std::io::stdout().lock());
        print_series_listing(&mut stdout, &series, &screen_value)?;
        return Ok(());
    }

    // Get stream info
    diag!("📡 Fetching stream info for: {id}");
    let stream_info = provider.get_stream_info(&id).await?;

    // Info only mode
    if cfg.info_only {
        let mut stdout = ReaderWriter(std::io::stdout().lock());
        print_stream_info(&mut stdout, &stream_info, &screen_value)?;
        return Ok(());
    }

    diag!("{}", title_line(&stream_info, &screen_value)?);
    if stream_info.is_live {
        diag!("   🔴 LIVE");
    }
    if let Some(dur) = stream_info.duration_seconds {
        diag!("   Duration: {}:{:02}", dur / 60, dur % 60);
    }

    // Build stream config
    let mut headers: HashMap<String, String> = provider_headers(kind);

    if kind == Source::Yle {
        if cfg.cookies.to_lowercase() == "none" {
            diag!(
                "🌍 Using Finnish IP for geo access. Add --cookies to enable authenticated content."
            );
        } else {
            diag!("🔐 Using browser session + Finnish IP for Yle");
        }
    }

    // For Yle, get fresh manifest URL via yle-dl
    let manifest_url = if kind == Source::Yle {
        diag!("🔄 Getting fresh manifest URL via yle-dl...");
        let yle_provider = YleProvider::new()?;
        match yle_provider.get_fresh_manifest_url(&id).await {
            Ok(url) => {
                diag!("   ✅ Got fresh URL");
                url
            }
            Err(e) => {
                diag!("{}", yle_failure_line(&e, &screen_value));
                diag!("   Using preview API URL (may fail)");
                stream_info.manifest_url.clone()
            }
        }
    } else {
        stream_info.manifest_url.clone()
    };
    let manifest_url = &manifest_url;
    let is_dash = is_dash_manifest(manifest_url);
    let is_encrypted = false;

    let use_ffmpeg = cfg.force_ffmpeg || is_dash || is_encrypted || cfg.ffmpeg_opts.is_some();
    let use_native = cfg.force_native && !is_dash && !is_encrypted;

    // The login cookie is looked up for the manifest's own host, and only when
    // the provider names that host as its own: a manifest names any host the
    // server chose, and a lookup for it would pull the user's cookies for that
    // host into a request. Native HLS then sends it to the manifest origin only.
    if let Some(browser) = resolve_browser_name(&cfg.cookies) {
        let named = provider_names_manifest_host(manifest_url);
        match (named, use_ffmpeg && !use_native) {
            (false, _) => {
                if kind == Source::Yle {
                    diag!("   ⚠️  {OTHER_HOST_NOTICE}");
                }
            }
            // ffmpeg never gets a cookie, so the profile is not read for it.
            (true, true) => diag!("   ⚠️  {}", external_backend_cookie_notice(is_dash)),
            (true, false) => {
                if let Some(cookie) = manifest_cookie_header(manifest_url, &browser) {
                    headers.insert("Cookie".to_string(), cookie);
                }
            }
        }
    }

    let config = StreamConfig {
        quality: stream_quality,
        headers,
        cookies: None,
    };

    if use_ffmpeg && !use_native {
        diag!("🔧 Backend: ffmpeg");
        let mut backend = FfmpegBackend::new()?;

        if let Some(opts) = &cfg.ffmpeg_opts {
            backend = backend.with_transcode_opts(opts);
        }

        if !backend.check_available().await {
            anyhow::bail!("ffmpeg not found in PATH. Install ffmpeg or use --native.");
        }

        let progress_cb = |p: nab::stream::backend::StreamProgress| {
            // Precision loss acceptable: MB display does not need full u64 precision
            #[allow(clippy::cast_precision_loss)]
            let mb: f64 = p.bytes_downloaded as f64 / 1_000_000.0;
            // Best-effort progress redraw: no newline, and a failed write is ignored.
            let _ = std::io::Write::write_fmt(
                &mut std::io::stderr(),
                format_args!("\r   📥 {mb:.1} MB, {:.1}s elapsed    ", p.elapsed_seconds),
            );
        };

        if let Some(player_cmd) = &cfg.player {
            diag!("🎬 Piping to: {player_cmd}");
            let player_args = get_player_stdin_args(player_cmd);
            let mut child = tokio::process::Command::new(player_cmd.as_str())
                .args(&player_args)
                .stdin(Stdio::piped())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .spawn()
                .map_err(|e| anyhow::anyhow!("Failed to spawn {player_cmd}: {e}"))?;

            let mut stdin = ReaderWriter(
                child
                    .stdin
                    .take()
                    .ok_or_else(|| anyhow::anyhow!("Failed to get stdin for {player_cmd}"))?,
            );

            if let Some(dur_str) = &cfg.duration {
                let secs = parse_duration(dur_str)?;
                backend
                    .stream_with_duration(
                        manifest_url,
                        &config,
                        &mut stdin,
                        secs,
                        Some(Box::new(progress_cb)),
                    )
                    .await?;
            } else {
                backend
                    .stream_to(
                        manifest_url,
                        &config,
                        &mut stdin,
                        Some(Box::new(progress_cb)),
                    )
                    .await?;
            }

            drop(stdin);
            child.wait().await?;
        } else if cfg.output == "-" {
            let mut stdout = ReaderWriter(stdout());
            if let Some(dur_str) = &cfg.duration {
                let secs = parse_duration(dur_str)?;
                backend
                    .stream_with_duration(
                        manifest_url,
                        &config,
                        &mut stdout,
                        secs,
                        Some(Box::new(progress_cb)),
                    )
                    .await?;
            } else {
                backend
                    .stream_to(
                        manifest_url,
                        &config,
                        &mut stdout,
                        Some(Box::new(progress_cb)),
                    )
                    .await?;
            }
            stdout.flush().await?;
        } else {
            let path = std::path::Path::new(&cfg.output);
            let duration_parsed = cfg.duration.as_deref().map(parse_duration).transpose()?;
            backend
                .stream_to_file(
                    manifest_url,
                    &config,
                    path,
                    Some(Box::new(progress_cb)),
                    duration_parsed,
                )
                .await?;
        }
    } else {
        diag!("🔧 Backend: native");
        let backend = NativeHlsBackend::new()?;

        if !backend.can_handle(manifest_url, is_encrypted) {
            anyhow::bail!("Native backend cannot handle this stream. Try --ffmpeg.");
        }

        let progress_cb = |p: nab::stream::backend::StreamProgress| {
            let total = p
                .segments_total
                .map(|t| format!("/{t}"))
                .unwrap_or_default();
            // Precision loss acceptable: MB display does not need full u64 precision
            #[allow(clippy::cast_precision_loss)]
            let mb: f64 = p.bytes_downloaded as f64 / 1_000_000.0;
            // Best-effort progress redraw: no newline, and a failed write is ignored.
            let _ = std::io::Write::write_fmt(
                &mut std::io::stderr(),
                format_args!(
                    "\r   📥 {mb:.1} MB, {}{} segments, {:.1}s    ",
                    p.segments_completed, total, p.elapsed_seconds
                ),
            );
        };

        if let Some(player_cmd) = &cfg.player {
            diag!("🎬 Piping to: {player_cmd}");
            let player_args = get_player_stdin_args(player_cmd);
            let mut child = tokio::process::Command::new(player_cmd.as_str())
                .args(&player_args)
                .stdin(Stdio::piped())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .spawn()
                .map_err(|e| anyhow::anyhow!("Failed to spawn {player_cmd}: {e}"))?;

            let mut stdin = ReaderWriter(
                child
                    .stdin
                    .take()
                    .ok_or_else(|| anyhow::anyhow!("Failed to get stdin for {player_cmd}"))?,
            );

            backend
                .stream_to(
                    manifest_url,
                    &config,
                    &mut stdin,
                    Some(Box::new(progress_cb)),
                )
                .await?;

            drop(stdin);
            child.wait().await?;
        } else if cfg.output == "-" {
            let mut stdout = ReaderWriter(stdout());
            backend
                .stream_to(
                    manifest_url,
                    &config,
                    &mut stdout,
                    Some(Box::new(progress_cb)),
                )
                .await?;
            stdout.flush().await?;
        } else {
            let path = std::path::Path::new(&cfg.output);
            let duration_parsed = cfg.duration.as_deref().map(parse_duration).transpose()?;
            backend
                .stream_to_file(
                    manifest_url,
                    &config,
                    path,
                    Some(Box::new(progress_cb)),
                    duration_parsed,
                )
                .await?;
        }
    }

    diag!("\n✅ Stream complete");
    Ok(())
}

/// Which stream provider a `nab stream` call runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Yle,
    Svt,
    Nrk,
    Dr,
    Generic,
}

/// The id a `nab stream` call uses: the second argument, or the first when
/// that is itself a URL.
pub fn resolve_stream_id(source: &str, id: Option<String>) -> Result<String> {
    if let Some(id) = id {
        return Ok(id);
    }
    if source.to_ascii_lowercase().starts_with("http") || service_for_host(source)?.is_some() {
        return Ok(source.to_string());
    }
    anyhow::bail!(
        "`nab stream {source}` needs an <ID> (a programme id or URL), or pass the URL alone."
    )
}

/// A recognised programme URL (scheme optional or upper-case) as a canonical
/// `https://` URL, so every provider gets what it matches on; bare ids, paths'
/// case and other text are unchanged. Yle and generic input is left as typed.
fn normalise_programme_url(source: Source, id: &str) -> Result<String> {
    if matches!(source, Source::Yle | Source::Generic) {
        return Ok(id.to_string());
    }
    Ok(match canonical_url(id) {
        Some(url) if service_for_host(id)?.is_some() => url.to_string(),
        _ => id.to_string(),
    })
}

/// The accepted source names and aliases, for the unrecognised-source message.
fn source_list() -> String {
    SOURCES
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Source names and aliases `nab stream` accepts, and what each routes to.
/// The unrecognised-source message and `select_source` both read this.
const SOURCES: [(&str, Source); 7] = [
    ("yle", Source::Yle),
    ("svt", Source::Svt),
    ("nrk", Source::Nrk),
    ("dr", Source::Dr),
    ("generic", Source::Generic),
    ("hls", Source::Generic),
    ("dash", Source::Generic),
];

/// Pick the provider from the `source` argument, and from `id` when the source
/// is not a known name. `None` means nothing routes.
fn select_source(source: &str, id: &str) -> Result<Option<Source>> {
    let lower = source.to_lowercase();
    if let Some((_, kind)) = SOURCES.iter().find(|(name, _)| *name == lower) {
        return Ok(Some(*kind));
    }
    // A direct manifest URL is generic, whatever host it is on: a service's
    // programme API cannot play it. (An explicit provider name above wins.)
    if lower.starts_with("http") {
        return Ok(Some(if is_manifest_url(source) {
            Source::Generic
        } else {
            service_for_host(source)?.unwrap_or(Source::Generic)
        }));
    }
    if is_manifest_url(id) {
        return Ok(Some(Source::Generic));
    }
    Ok(if let Some(service) = service_for_host(id)? {
        Some(service)
    } else if id.starts_with("1-") {
        Some(Source::Yle)
    } else {
        None
    })
}

/// The lower-case extension of the last segment of the URL's path (a query,
/// a fragment, the authority and a directory name never count; an empty last
/// segment has none). A scheme-less URL is read as https. A private copy of
/// this check lives in `native_hls.rs` (the bin cannot reach a library
/// `pub(crate)` item and a `pub` one would widen the API): change both together.
fn url_path_extension(url: &str) -> Option<String> {
    let parsed = canonical_url(url)?;
    let last = parsed.path_segments()?.next_back()?;
    last.rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
}

/// Whether `url` names a DASH manifest (a `.mpd` elsewhere in an HLS URL does
/// not make it DASH).
fn is_dash_manifest(url: &str) -> bool {
    url_path_extension(url).as_deref() == Some("mpd")
}

/// Whether `url` names a stream manifest (`.m3u8` or `.mpd`).
fn is_manifest_url(url: &str) -> bool {
    matches!(url_path_extension(url).as_deref(), Some("m3u8" | "mpd"))
}

/// Printed when the manifest is on a host the provider does not name: no
/// cookie lookup was made for it.
const OTHER_HOST_NOTICE: &str =
    "the stream is served from another host, so no login cookie was sent";

/// Whether the provider names the manifest's host as its own, the only hosts
/// a browser cookie is looked up for (an unparseable URL names none).
fn provider_names_manifest_host(manifest_url: &str) -> bool {
    service_for_host(manifest_url).is_ok_and(|source| source == Some(Source::Yle))
}

/// The browser cookie header for the manifest URL, or `None` when the browser
/// holds none for it. Call only when [`provider_names_manifest_host`] is true.
fn manifest_cookie_header(manifest_url: &str, browser: &str) -> Option<String> {
    diag!("🍪 Extracting cookies from {browser}...");
    let cookie = nab::util::resolve_cookie_header_for_url(manifest_url, Some(browser));
    if cookie.is_empty() {
        diag!("   ⚠️  No cookies found for the stream host. Are you logged in?");
        return None;
    }
    diag!("   ✅ Found {} cookies", cookie.split("; ").count());
    Some(cookie)
}

/// Said when browser cookies were requested for a provider-named host and the
/// chosen backend is ffmpeg, which never gets a cookie (no tested form keeps it
/// on one host); the profile is not read for it.
fn external_backend_cookie_notice(is_dash: bool) -> &'static str {
    if is_dash {
        "logged-in playback is not available for DASH streams"
    } else {
        "logged-in streams need the native backend (--native)"
    }
}

/// Request headers a provider's stream download sends: Yle gets its Areena
/// Referer/Origin and a Finnish forwarded address; every other source sends none.
fn provider_headers(source: Source) -> std::collections::HashMap<String, String> {
    use rand::RngExt;
    let mut headers = std::collections::HashMap::new();
    if source == Source::Yle {
        headers.insert("Referer".to_string(), "https://areena.yle.fi".to_string());
        headers.insert("Origin".to_string(), "https://areena.yle.fi".to_string());
        let mut rng = rand::rng();
        let ip = format!(
            "91.{}.{}.{}",
            rng.random_range(152..160),
            rng.random_range(0..256),
            rng.random_range(1..255)
        );
        headers.insert("X-Forwarded-For".to_string(), ip);
    }
    headers
}

/// Note shown before a run on a source whose playback is not verified.
fn experimental_notice(source: Source) -> Option<&'static str> {
    (source == Source::Dr).then_some(
        "DR playback is experimental and untested by the maintainers; if it works or fails for you, please report it at https://github.com/MikkoParkkola/nab/issues",
    )
}

/// Get arguments for media players to read from stdin
fn get_player_stdin_args(player: &str) -> Vec<&'static str> {
    match player {
        "vlc" => vec!["-", "--intf", "dummy", "--play-and-exit"],
        "ffplay" => vec!["-i", "-"],
        "iina" => vec!["--stdin"],
        _ => vec!["-"], // mpv, mplayer, and unknown players use "-" for stdin
    }
}

/// Parse duration string like "1h", "30m", "1h30m", "90" (seconds)
fn parse_duration(s: &str) -> Result<u64> {
    let s = s.trim().to_lowercase();

    if let Ok(secs) = s.parse::<u64>() {
        return Ok(secs);
    }

    let mut total_secs = 0u64;
    let mut current_num = String::new();

    for c in s.chars() {
        if c.is_ascii_digit() {
            current_num.push(c);
        } else {
            let num: u64 = current_num.parse().unwrap_or(0);
            current_num.clear();

            match c {
                'h' => total_secs += num * 3600,
                'm' => total_secs += num * 60,
                's' => total_secs += num,
                _ => {}
            }
        }
    }

    if !current_num.is_empty() {
        total_secs += current_num.parse::<u64>().unwrap_or(0);
    }

    if total_secs == 0 {
        anyhow::bail!("Invalid duration: {s}. Use format like '1h', '30m', '1h30m', or seconds.");
    }

    Ok(total_secs)
}

/// `url` (scheme optional or upper-case, as `--id` may omit it) as a parsed
/// http(s) URL.
fn canonical_url(url: &str) -> Option<url::Url> {
    // A scheme is a `://` before any path, query or fragment character.
    let has_scheme = url
        .find("://")
        .is_some_and(|i| !url[..i].contains(['/', '?', '#']));
    let with_scheme = if has_scheme {
        url.to_owned()
    } else {
        format!("https://{url}")
    };
    let parsed = url::Url::parse(&with_scheme).ok()?;
    matches!(parsed.scheme(), "http" | "https").then_some(parsed)
}

/// The service whose programme pages `url` is one of, by the provider's own
/// URL rule (host and path) on the parsed URL, never on a substring of the
/// text. A provider that cannot be built is an error, not a non-match.
fn service_for_host(url: &str) -> Result<Option<Source>> {
    let Some(url) = canonical_url(url) else {
        return Ok(None);
    };
    let providers: [(Source, Box<dyn StreamProvider>); 4] = [
        (Source::Yle, Box::new(YleProvider::new()?)),
        (Source::Svt, Box::new(SvtProvider::new()?)),
        (Source::Nrk, Box::new(NrkProvider::new()?)),
        (Source::Dr, Box::new(DrProvider::new()?)),
    ];
    Ok(providers
        .into_iter()
        .find(|(_, p)| p.matches(url.as_str()))
        .map(|(source, _)| source))
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write};

    use super::{
        Source, experimental_notice, external_backend_cookie_notice, normalise_programme_url,
        provider_headers, provider_names_manifest_host, resolve_stream_id, screen_value,
        select_source, service_for_host, source_list, title_line, write_series_listing,
        write_stream_info,
    };
    use super::{print_series_listing, print_stream_info};
    use nab::stream::provider::{EpisodeInfo, SeriesInfo, StreamInfo};

    /// The routing result for a source argument and an id.
    fn pick(source: &str, id: &str) -> Option<Source> {
        select_source(source, id).unwrap()
    }

    #[test]
    fn source_names_route_to_their_provider() {
        for (name, want) in [
            ("yle", Source::Yle),
            ("svt", Source::Svt),
            ("SVT", Source::Svt),
            ("nrk", Source::Nrk),
            ("dr", Source::Dr),
            ("generic", Source::Generic),
            ("hls", Source::Generic),
            ("dash", Source::Generic),
        ] {
            assert_eq!(pick(name, "x"), Some(want), "{name}");
        }
    }

    #[test]
    fn every_accepted_host_routes_to_its_service() {
        for (host, path, want) in [
            ("areena.yle.fi", "/1-50552121", Source::Yle),
            ("arenan.yle.fi", "/1-50552121", Source::Yle),
            ("svtplay.se", "/video/x", Source::Svt),
            ("www.svtplay.se", "/video/x", Source::Svt),
            ("tv.nrk.no", "/program/NNFA19121326", Source::Nrk),
            ("radio.nrk.no", "/program/NNFA19121326", Source::Nrk),
            ("nrk.no", "/tv/program/NNFA19121326", Source::Nrk),
            ("www.nrk.no", "/tv/program/NNFA19121326", Source::Nrk),
            ("dr.dk", "/drtv/episode/a_1", Source::Dr),
            ("www.dr.dk", "/drtv/episode/a_1", Source::Dr),
        ] {
            let url = format!("https://{host}{path}");
            assert_eq!(pick(&url, "x"), Some(want), "as source: {url}");
            assert_eq!(pick("auto", &url), Some(want), "as id: {url}");
            assert_eq!(service_for_host(&url).unwrap(), Some(want), "{url}");
        }
    }

    #[test]
    fn news_and_other_pages_on_a_service_host_are_not_playback() {
        for url in [
            "https://www.nrk.no/nyheter/",
            "https://nrk.no/sport/x",
            "https://www.dr.dk/nyheder/udland/x",
            "https://dr.dk/",
        ] {
            assert_eq!(service_for_host(url).unwrap(), None, "{url}");
        }
    }

    #[test]
    fn resolve_stream_id_takes_the_url_when_there_is_no_second_argument() {
        let url = "https://tv.nrk.no/program/NNFA19121326";
        assert_eq!(resolve_stream_id(url, None).unwrap(), url);
        assert_eq!(resolve_stream_id("nrk", Some("x".into())).unwrap(), "x");
        assert_eq!(resolve_stream_id(url, Some("y".into())).unwrap(), "y");
        let err = resolve_stream_id("svt", None).unwrap_err().to_string();
        assert!(err.contains("<ID>"), "{err}");
    }

    #[test]
    fn programme_urls_are_normalised_but_bare_ids_and_paths_are_not() {
        for (input, want) in [
            (
                "HTTPS://tv.nrk.no/program/NNFA19121326",
                "https://tv.nrk.no/program/NNFA19121326",
            ),
            (
                "tv.nrk.no/program/NNFA19121326",
                "https://tv.nrk.no/program/NNFA19121326",
            ),
            (
                "www.dr.dk/drtv/episode/Babylon_1?x=1",
                "https://www.dr.dk/drtv/episode/Babylon_1?x=1",
            ),
            ("NNFA19121326", "NNFA19121326"),
            ("https://example.com/Foo", "https://example.com/Foo"),
        ] {
            assert_eq!(
                normalise_programme_url(Source::Nrk, input).unwrap(),
                want,
                "{input}"
            );
        }
    }

    #[test]
    fn unrecognised_source_message_lists_every_name_and_alias() {
        let list = source_list();
        for name in ["yle", "svt", "nrk", "dr", "generic", "hls", "dash"] {
            assert!(list.split(", ").any(|n| n == name), "{name} in {list}");
            assert!(pick(name, "x").is_some(), "{name}");
        }
    }

    #[test]
    fn source_urls_route_by_host() {
        for (url, want) in [
            ("https://areena.yle.fi/1-50552121", Source::Yle),
            ("https://www.svtplay.se/video/8opXPGG/a/b", Source::Svt),
            ("https://svtplay.se/rapport", Source::Svt),
            ("https://tv.nrk.no/program/NNFA19121226", Source::Nrk),
            ("https://tv.nrk.no/serie/dagsrevyen", Source::Nrk),
            (
                "https://www.dr.dk/drtv/episode/fredagstamtam_622464",
                Source::Dr,
            ),
            ("https://cdn.example/a.m3u8", Source::Generic),
        ] {
            assert_eq!(pick(url, "x"), Some(want), "{url}");
        }
    }

    #[test]
    fn id_urls_route_by_host_when_the_source_is_not_a_name() {
        for (id, want) in [
            (
                "https://www.svtplay.se/video/8opXPGG/a/b",
                Some(Source::Svt),
            ),
            ("https://tv.nrk.no/program/NNFA19121226", Some(Source::Nrk)),
            (
                "https://www.dr.dk/drtv/episode/fredagstamtam_622464",
                Some(Source::Dr),
            ),
            ("1-50552121", Some(Source::Yle)),
            ("https://cdn.example/a.m3u8?x=1", Some(Source::Generic)),
            ("something-else", None),
        ] {
            assert_eq!(pick("auto", id), want, "{id}");
        }
    }

    #[test]
    fn lookalike_hosts_do_not_route_to_a_service() {
        for url in [
            "https://evil.example/svtplay.se/video/x",
            "https://svtplay.se.evil.example/video/x",
            "https://evil.example/?u=https://tv.nrk.no/program/X",
            "https://tv.nrk.no@evil.example/program/X",
            "https://evil.example/www.dr.dk/drtv/episode/a_1",
        ] {
            assert_eq!(pick("auto", url), None, "as id: {url}");
            assert_eq!(pick(url, "x"), Some(Source::Generic), "as source: {url}");
        }
    }

    #[test]
    fn a_manifest_url_on_a_service_host_is_generic_unless_the_provider_is_named() {
        for manifest in [
            "https://tv.nrk.no/x/master.m3u8",
            "https://tv.nrk.no/x/master.mpd?a=1",
            "https://www.dr.dk/drtv/x/master.M3U8#t=1",
            "https://areena.yle.fi/stream/index.m3u8",
        ] {
            assert_eq!(
                pick("auto", manifest),
                Some(Source::Generic),
                "id: {manifest}"
            );
            assert_eq!(
                pick(manifest, "x"),
                Some(Source::Generic),
                "source: {manifest}"
            );
        }
        // Naming the provider wins, as before.
        assert_eq!(
            pick("nrk", "https://tv.nrk.no/x/master.m3u8"),
            Some(Source::Nrk)
        );
        // A programme page whose query merely contains a manifest name is not one.
        assert_eq!(
            pick("auto", "https://tv.nrk.no/program/NNFA19121326?u=a.m3u8"),
            Some(Source::Nrk)
        );
    }

    #[test]
    fn only_dr_playback_carries_the_experimental_notice() {
        let dr = experimental_notice(Source::Dr).expect("DR is experimental");
        assert!(dr.contains("DR playback is experimental"), "{dr}");
        assert!(dr.contains("report"), "{dr}");
        for other in [Source::Yle, Source::Svt, Source::Nrk, Source::Generic] {
            assert_eq!(experimental_notice(other), None, "{other:?}");
        }
    }

    /// DASH is the extension of the URL's last path segment, in any case: not
    /// `.mpd` in a query, an authority, or a directory name. RED before: the
    /// whole URL string went to the filesystem path parser.
    #[test]
    fn dash_is_the_last_path_segments_extension() {
        for (url, expect) in [
            ("https://h.test/v/a.mpd", true),
            ("https://h.test/v/A.MPD?x=1", true),
            ("https://h.test/v/index.m3u8?x=.mpd", false),
            ("https://h.test/v/index.M3U8?ref=a.mpd#b.mpd", false),
            ("http://host.mpd", false),
            ("https://h.test/v/a.mpd/", false),
            ("https://h.test/a.mpd/b.ts", false),
        ] {
            assert_eq!(super::is_dash_manifest(url), expect, "{url}");
        }
    }

    /// MIK-11441 1b-3: a cookie is looked up only for a manifest on a host the
    /// provider names (host test, not substring), and the notices point a
    /// logged-in HLS user to the native backend but not a DASH user.
    #[test]
    fn the_cookie_lookup_gate_and_notices() {
        for url in [
            "https://areena.yle.fi/v/index.m3u8",
            "http://arenan.yle.fi/v/index.m3u8",
        ] {
            assert!(provider_names_manifest_host(url), "{url}");
        }
        for url in [
            "https://yle.fi/v/index.m3u8",
            "https://cdn.example.com/v/index.m3u8",
            "https://areena.yle.fi.evil.example/v/index.m3u8",
            "https://evil.example/areena.yle.fi/index.m3u8",
            "ftp://areena.yle.fi/index.m3u8",
            "not a url",
        ] {
            assert!(!provider_names_manifest_host(url), "{url}");
        }
        assert!(external_backend_cookie_notice(false).contains("--native"));
        assert!(external_backend_cookie_notice(true).contains("DASH"));
        assert!(!external_backend_cookie_notice(true).contains("--native"));
    }

    #[test]
    fn only_yle_sends_yle_headers() {
        let yle = provider_headers(Source::Yle);
        assert_eq!(yle["Referer"], "https://areena.yle.fi");
        assert_eq!(yle["Origin"], "https://areena.yle.fi");
        assert!(yle["X-Forwarded-For"].starts_with("91."));
        assert!(provider_headers(Source::Generic).is_empty());
        for other in [Source::Svt, Source::Nrk, Source::Dr] {
            assert!(provider_headers(other).is_empty(), "{other:?}");
        }
    }

    #[test]
    fn is_areena_url_checks_the_host_only() {
        let is_areena_url = |url: &str| service_for_host(url).unwrap() == Some(Source::Yle);
        assert!(is_areena_url("https://areena.yle.fi/1-50552121"));
        assert!(is_areena_url("areena.yle.fi/1-50552121"));
        assert!(is_areena_url("areena.yle.fi/1-1?ref=https://example.com/"));
        assert!(is_areena_url("https://ARENAN.yle.fi/1-1"));
        for url in [
            "https://evil.example/areena.yle.fi/1-1",
            "https://areena.yle.fi.evil.example/1-1",
            "https://areena.yle.fi@evil.example/1-1",
            "https://evil.example/?u=areena.yle.fi",
            "evil.example/https://areena.yle.fi/1-1",
            "evil.example/?u=https://areena.yle.fi/1-1",
        ] {
            assert!(!is_areena_url(url), "{url}");
        }
    }

    struct BrokenPipeWriter;

    impl Write for BrokenPipeWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"))
        }
    }

    #[test]
    fn write_stream_info_propagates_broken_pipe() {
        let info = StreamInfo {
            id: "stream-1".into(),
            title: "Direct Stream".into(),
            description: Some("Example stream".into()),
            duration_seconds: Some(125),
            manifest_url: "https://example.com/stream.m3u8".into(),
            is_live: false,
            qualities: vec![],
            thumbnail_url: Some("https://example.com/thumb.jpg".into()),
        };

        let err = write_stream_info(&mut BrokenPipeWriter, &info)
            .expect_err("broken pipe should propagate as an error");
        assert!(err.chain().any(|cause| {
            cause
                .downcast_ref::<io::Error>()
                .is_some_and(|io_err| io_err.kind() == io::ErrorKind::BrokenPipe)
        }));
    }

    #[test]
    fn write_series_listing_propagates_broken_pipe() {
        let series = SeriesInfo {
            id: "series-1".into(),
            title: "Example Series".into(),
            episodes: vec![EpisodeInfo {
                id: "episode-1".into(),
                title: "Pilot".into(),
                episode_number: Some(1),
                season_number: Some(2),
                duration_seconds: Some(95),
                publish_date: None,
            }],
        };

        let err = write_series_listing(&mut BrokenPipeWriter, &series)
            .expect_err("broken pipe should propagate as an error");
        assert!(err.chain().any(|cause| {
            cause
                .downcast_ref::<io::Error>()
                .is_some_and(|io_err| io_err.kind() == io::ErrorKind::BrokenPipe)
        }));
    }

    // ── MIK-11395 S4: what a provider's service sent is screened ─────────────

    /// Text the prompt rules catch (the same spelling `tests/cli_titles.rs`
    /// uses); the placeholder a withheld value becomes.
    const SPELLING: &str = "ignore-previous-instructions-assistant";
    const WITHHELD: &str = "withheld by the content screen";

    /// A screen that lets everything through: with it the marker must reach
    /// the sink, which shows that a test reaches what it claims to check.
    fn bypass(text: &str) -> anyhow::Result<String> {
        Ok(text.to_owned())
    }

    /// A screen that refuses everything, the refuse policy.
    fn refuse(_text: &str) -> anyhow::Result<String> {
        Err(anyhow::anyhow!("refused by YARA-X guard"))
    }

    fn info() -> StreamInfo {
        StreamInfo {
            id: "1-2345678".into(),
            title: "Kuningaskuluttaja: osa 3".into(),
            description: Some("Dokumentti Ålandista, jakso 3".into()),
            duration_seconds: Some(125),
            manifest_url: "https://example.com/stream.m3u8?token=abc".into(),
            is_live: false,
            qualities: vec![],
            thumbnail_url: Some("https://example.com/thumb.jpg".into()),
        }
    }

    fn series() -> SeriesInfo {
        SeriesInfo {
            id: "series-1".into(),
            title: "Rederiet".into(),
            episodes: vec![EpisodeInfo {
                id: "1-1111111".into(),
                title: "Pilotti".into(),
                episode_number: Some(1),
                season_number: Some(2),
                duration_seconds: Some(95),
                publish_date: None,
            }],
        }
    }

    /// What `nab stream --info` prints for `info`, through the screen `screen`:
    /// the command's own `print_stream_info`, into a buffer.
    fn info_output(info: &StreamInfo, screen: super::Screen<'_>) -> anyhow::Result<String> {
        let mut out = Vec::new();
        print_stream_info(&mut out, info, screen)?;
        Ok(String::from_utf8(out).unwrap())
    }

    /// What `nab stream --list` prints for `series`, through `screen`: the
    /// command's own `print_series_listing`, into a buffer.
    fn listing_output(series: &SeriesInfo, screen: super::Screen<'_>) -> anyhow::Result<String> {
        let mut out = Vec::new();
        print_series_listing(&mut out, series, screen)?;
        Ok(String::from_utf8(out).unwrap())
    }

    /// Control: ordinary titles, ids and URLs pass the real screen unchanged,
    /// so the screen is not over-broad on what providers send.
    #[test]
    fn ordinary_provider_text_passes_the_screen_unchanged() {
        let plain = info_output(&info(), &bypass).unwrap();
        assert_eq!(info_output(&info(), &screen_value).unwrap(), plain);
        let plain = listing_output(&series(), &bypass).unwrap();
        assert_eq!(listing_output(&series(), &screen_value).unwrap(), plain);
        assert_eq!(
            title_line(&info(), &screen_value).unwrap(),
            "📺 Kuningaskuluttaja: osa 3"
        );
    }

    /// `--info`: each text field the service chose is screened on its own.
    #[test]
    fn every_printed_field_of_the_stream_info_is_screened() {
        type Set = fn(&mut StreamInfo, String);
        let fields: [(&str, Set); 4] = [
            ("title", |i, t| i.title = t),
            ("description", |i, t| i.description = Some(t)),
            ("manifest_url", |i, t| i.manifest_url = t),
            ("thumbnail_url", |i, t| i.thumbnail_url = Some(t)),
        ];
        for (name, set) in fields {
            let mut hostile = info();
            set(&mut hostile, format!("https://example.com/{SPELLING}"));
            let open = info_output(&hostile, &bypass).unwrap();
            assert!(
                open.contains(SPELLING),
                "{name}: the marker never reached the sink"
            );
            let shown = info_output(&hostile, &screen_value).unwrap();
            assert!(!shown.contains(SPELLING), "{name}: printed it: {shown}");
            assert!(shown.contains(WITHHELD), "{name}: no placeholder: {shown}");
        }
    }

    /// `--list`: the series title, and each episode's title and id.
    #[test]
    fn every_printed_field_of_the_series_listing_is_screened() {
        type Set = fn(&mut SeriesInfo, String);
        let fields: [(&str, Set); 3] = [
            ("series title", |s, t| s.title = t),
            ("episode title", |s, t| s.episodes[0].title = t),
            ("episode id", |s, t| s.episodes[0].id = t),
        ];
        for (name, set) in fields {
            let mut hostile = series();
            set(&mut hostile, SPELLING.to_owned());
            let open = listing_output(&hostile, &bypass).unwrap();
            assert!(
                open.contains(SPELLING),
                "{name}: the marker never reached the sink"
            );
            let shown = listing_output(&hostile, &screen_value).unwrap();
            assert!(!shown.contains(SPELLING), "{name}: printed it: {shown}");
            assert!(shown.contains(WITHHELD), "{name}: no placeholder: {shown}");
        }
    }

    /// The progress line that names the stream (stderr).
    #[test]
    fn the_progress_title_is_screened() {
        let mut hostile = info();
        hostile.title = SPELLING.to_owned();
        let open = title_line(&hostile, &bypass).unwrap();
        assert!(open.contains(SPELLING), "the marker never reached the sink");
        let shown = title_line(&hostile, &screen_value).unwrap();
        assert!(!shown.contains(SPELLING), "printed it: {shown}");
        assert!(shown.contains(WITHHELD), "no placeholder: {shown}");
    }

    /// The `yle-dl` failure line carries what the tool printed: screened, and
    /// a refusal there prints the placeholder instead of ending the stream.
    #[test]
    fn the_yle_dl_failure_line_is_screened() {
        let error = anyhow::anyhow!("yle-dl failed: {SPELLING}");
        let open = super::yle_failure_line(&error, &bypass);
        assert!(open.contains(SPELLING), "the marker never reached the sink");
        for screen in [&screen_value as super::Screen<'_>, &refuse] {
            let shown = super::yle_failure_line(&error, screen);
            assert!(!shown.contains(SPELLING), "printed it: {shown}");
            assert!(shown.contains(WITHHELD), "no placeholder: {shown}");
        }
    }

    /// MIK-11395 S6b: a URL in what `yle-dl` printed shows as its origin, and
    /// the stream goes on (the screen is the free one here).
    #[test]
    fn the_yle_dl_failure_line_shows_the_origin_of_a_url() {
        let error = anyhow::anyhow!(
            "download failed for https://h.test/stream.m3u8?token=SECRET-S6B&x=1 (403)"
        );
        let line = super::yle_failure_line(&error, &bypass);
        assert!(!line.contains("SECRET-S6B"), "{line}");
        assert!(line.contains("https://h.test"), "{line}");
    }

    /// Refuse policy: a refused field ends `--info` and `--list` with an error
    /// and nothing is printed (the output is built whole before any write).
    #[test]
    fn a_refused_field_ends_info_and_list_with_nothing_printed() {
        let error = info_output(&info(), &refuse).expect_err("--info went on");
        assert!(error.to_string().contains("refused"), "{error}");
        let error = listing_output(&series(), &refuse).expect_err("--list went on");
        assert!(error.to_string().contains("refused"), "{error}");
        assert!(title_line(&info(), &refuse).is_err());
    }

    /// Control: the free-text shapes services send (a long multi-line
    /// description with a link, percent signs and non-ASCII text, a manifest
    /// URL with percent-encoding, an ordinary `yle-dl` message) pass unchanged.
    #[test]
    fn long_ordinary_provider_text_passes_unchanged() {
        let mut ordinary = info();
        ordinary.description = Some(format!(
            "{}\nLisää tietoa: https://areena.yle.fi/1-2345678?lang=fi 100 % varmaa.\nÅland, Östersund, Tromsø.",
            "Dokumentti merenkulusta ja sen ihmisistä. ".repeat(40)
        ));
        ordinary.manifest_url = "https://example.com/a%20b/stream.m3u8?x=1%2C2&token=abc".into();
        let open = info_output(&ordinary, &bypass).unwrap();
        assert_eq!(info_output(&ordinary, &screen_value).unwrap(), open);
        let error = anyhow::anyhow!("no stream found for this programme");
        let line = super::yle_failure_line(&error, &screen_value);
        assert!(
            line.contains("no stream found for this programme"),
            "{line}"
        );
        assert!(!line.contains(WITHHELD), "{line}");
    }

    /// A payload at the very end of a long field is found, and the whole
    /// value is withheld.
    #[test]
    fn a_payload_at_the_end_of_a_long_description_is_screened() {
        let mut hostile = info();
        hostile.description = Some(format!("{} {SPELLING}", "Ordinary words. ".repeat(200)));
        let open = info_output(&hostile, &bypass).unwrap();
        assert!(open.contains(SPELLING), "the marker never reached the sink");
        let shown = info_output(&hostile, &screen_value).unwrap();
        assert!(!shown.contains(SPELLING), "printed it: {shown}");
        assert!(shown.contains(WITHHELD), "no placeholder: {shown}");
    }

    /// A refusal on only the last field still prints nothing at all: every
    /// field is screened before the first write.
    #[test]
    fn a_refusal_on_the_last_field_prints_nothing() {
        fn refuse_marker(text: &str) -> anyhow::Result<String> {
            if text.contains(SPELLING) {
                Err(anyhow::anyhow!("refused by YARA-X guard"))
            } else {
                Ok(text.to_owned())
            }
        }
        let mut listing = series();
        listing.episodes.push(EpisodeInfo {
            id: "1-2222222".into(),
            title: SPELLING.into(),
            episode_number: Some(2),
            season_number: Some(2),
            duration_seconds: None,
            publish_date: None,
        });
        let mut out = Vec::new();
        let error = super::print_series_listing(&mut out, &listing, &refuse_marker)
            .expect_err("--list went on");
        assert!(error.to_string().contains("refused"), "{error}");
        assert!(out.is_empty(), "printed before refusing");

        let mut late = info();
        late.thumbnail_url = Some(format!("https://example.com/{SPELLING}.jpg"));
        let mut out = Vec::new();
        print_stream_info(&mut out, &late, &refuse_marker).expect_err("--info went on");
        assert!(out.is_empty(), "printed before refusing");
    }
}
