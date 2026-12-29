// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! `YouTube` pages that list videos (a search, a channel, a playlist), read
//! through `yt-dlp`. They are lists of recordings, not one to transcribe.

use std::fmt::Write as _;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;

use super::media::ytdlp_output;

/// How many videos of a list are shown.
const LIMIT: usize = 30;

/// A list takes a second or two; a page that hangs is given up.
const TIME_LIMIT: Duration = Duration::from_secs(45);

#[derive(Debug, Deserialize)]
struct Entry {
    title: Option<String>,
    channel: Option<String>,
    uploader: Option<String>,
    playlist_title: Option<String>,
    /// The channel of the whole list: a channel's own videos do not name it.
    playlist_channel: Option<String>,
    duration_string: Option<String>,
    duration: Option<f64>,
    url: Option<String>,
}

/// The address `yt-dlp` lists for `url`, or `None` when `url` is no list. The
/// front page of a channel gives its videos.
#[must_use]
pub fn video_list_address(url: &str) -> Option<String> {
    let mut list =
        crate::util::http_url_on_host(url, &["youtube.com", "www.youtube.com", "m.youtube.com"])?;
    let has = |name: &str| list.query_pairs().any(|(k, v)| k == name && !v.is_empty());
    let path = list.path().trim_end_matches('/').to_owned();
    let parts: Vec<&str> = path.split('/').skip(1).collect();
    let tab = match parts.as_slice() {
        ["results"] if has("search_query") => return Some(list.into()),
        ["playlist"] if has("list") => return Some(list.into()),
        [handle] if handle.len() > 1 && handle.starts_with('@') => None,
        [handle, tab] if handle.len() > 1 && handle.starts_with('@') => Some(*tab),
        ["channel" | "c" | "user", _] => None,
        ["channel" | "c" | "user", _, tab] => Some(*tab),
        _ => return None,
    };
    match tab {
        None | Some("featured") => {
            let channel = path.trim_end_matches("/featured");
            list.set_path(&format!("{channel}/videos"));
        }
        Some("videos" | "shorts" | "streams") => {}
        // `/live` is one recording; the other tabs hold no videos.
        Some(_) => return None,
    }
    Some(list.into())
}

/// The videos of the list at `address` (from [`video_list_address`]).
///
/// # Errors
///
/// When `yt-dlp` is missing, fails, takes too long or lists nothing.
pub async fn fetch_video_list(address: &str) -> Result<String> {
    let end = LIMIT.to_string();
    let args = [
        "--ignore-config",
        "--flat-playlist",
        "--playlist-end",
        &end,
        "--dump-json",
        "--",
        address,
    ];
    let lines = tokio::time::timeout(TIME_LIMIT, ytdlp_output(&args))
        .await
        .context("the list of videos took too long")??;
    list_markdown(&lines, address)
}

/// `lines` holds one JSON object per video.
fn list_markdown(lines: &str, address: &str) -> Result<String> {
    let videos: Vec<Entry> = lines
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .filter(|video: &Entry| video.url.is_some())
        .collect();
    anyhow::ensure!(!videos.is_empty(), "no videos are listed there");
    let name = videos[0].playlist_title.as_deref().unwrap_or("Videos");
    let mut md = format!("# {name}\n\n{address}\n\n");
    for (i, video) in videos.iter().enumerate() {
        let title = video.title.as_deref().unwrap_or("(untitled)");
        let _ = write!(md, "{}. **{title}**", i + 1);
        let channel = [&video.channel, &video.uploader, &video.playlist_channel];
        if let Some(channel) = channel.into_iter().flatten().next() {
            let _ = write!(md, " — {channel}");
        }
        if let Some(length) = video.duration_string.clone().or_else(|| {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            video.duration.map(|s| clock(s.max(0.0) as u64))
        }) {
            let _ = write!(md, " ({length})");
        }
        let _ = writeln!(md, "\n   {}", video.url.as_deref().unwrap_or_default());
    }
    if videos.len() == LIMIT {
        let _ = writeln!(md, "\nThe first {LIMIT} are shown.");
    }
    Ok(md)
}

fn clock(seconds: u64) -> String {
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_are_told_from_single_videos() {
        for (url, address) in [
            (
                "https://www.youtube.com/results?search_query=rust+async",
                "https://www.youtube.com/results?search_query=rust+async",
            ),
            (
                "https://youtube.com/playlist?list=PL123",
                "https://youtube.com/playlist?list=PL123",
            ),
            (
                "https://www.youtube.com/@name",
                "https://www.youtube.com/@name/videos",
            ),
            (
                "https://www.youtube.com/@name/featured",
                "https://www.youtube.com/@name/videos",
            ),
            (
                "https://m.youtube.com/channel/UC1/shorts",
                "https://m.youtube.com/channel/UC1/shorts",
            ),
        ] {
            assert_eq!(video_list_address(url).as_deref(), Some(address), "{url}");
            assert!(!crate::content::media::is_media_url(url), "{url}");
        }
        for url in [
            "https://www.youtube.com/watch?v=abc",
            "https://www.youtube.com/watch?v=abc&list=PL123",
            "https://youtu.be/abc?list=PL123",
            "https://www.youtube.com/shorts/abc",
            "https://www.youtube.com/live/abc",
            "https://www.youtube.com/embed/abc",
            "https://www.youtube.com/@name/live",
        ] {
            assert_eq!(video_list_address(url), None, "{url}");
            assert!(crate::content::media::is_media_url(url), "{url}");
        }
        assert_eq!(
            video_list_address("https://example.com/results?search_query=a"),
            None
        );
    }

    #[test]
    fn a_list_shows_title_channel_length_and_address() {
        let lines = concat!(
            r#"{"title":"One","channel":"Ann","duration":1155.0,"url":"https://www.youtube.com/watch?v=1","playlist_title":"rust"}"#,
            "\nnot json\n",
            r#"{"title":"Two","playlist_channel":"Bo","duration":9241,"url":"https://www.youtube.com/watch?v=2"}"#,
        );
        assert_eq!(
            list_markdown(lines, "https://www.youtube.com/x").unwrap(),
            "# rust\n\nhttps://www.youtube.com/x\n\n\
             1. **One** — Ann (19:15)\n   https://www.youtube.com/watch?v=1\n\
             2. **Two** — Bo (2:34:01)\n   https://www.youtube.com/watch?v=2\n"
        );
        assert!(list_markdown("", "https://www.youtube.com/x").is_err());
    }
}
