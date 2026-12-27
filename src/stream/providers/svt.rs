// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! SVT Play (Swedish) streaming provider

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use reqwest::Client;
use serde::Deserialize;

use super::common::{last_path_segment_without_query, segment_after, strip_query};
use crate::stream::provider::{Access, EpisodeInfo, SeriesInfo, StreamInfo, StreamProvider};

const SVT_API_BASE: &str = "https://api.svt.se/video";
const SVT_GRAPHQL_BASE: &str = "https://api.svt.se/contento/graphql";

/// Episodes of a show (`TvShow`: a flat list) or a series (`TvSeries`: by
/// season). The API has no paging and returns every episode, including ones
/// not out yet or already expired.
const SERIES_QUERY: &str = r"query($slugs: [String!]!) { listablesBySlug(slugs: $slugs) { __typename slug name
  ... on TvShow { episodes { id svtId videoSvtId name slug duration validFrom validTo urls { svtplay } } }
  ... on TvSeries { seasons { id name number episodes { id svtId videoSvtId name slug duration validFrom validTo urls { svtplay } ... on Episode { number positionInSeason } } } } } }";

pub struct SvtProvider {
    client: Client,
}

impl SvtProvider {
    pub fn new() -> Result<Self> {
        let client = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
            .user_agent("nab/1.0")
            .build()?;
        Ok(Self { client })
    }

    /// Extract video ID from URL or return as-is if already an ID
    /// URLs: <https://www.svtplay.se/video/ABC123/title-slug>
    /// URLs: <https://www.svtplay.se/ABC123>
    fn extract_video_id(url_or_id: &str) -> String {
        if url_or_id.starts_with("http") {
            // Parse SVT Play URLs
            // Find the video ID - it's after /video/ or the path segment
            segment_after(url_or_id, "video")
                .or_else(|| last_path_segment_without_query(url_or_id))
                .unwrap_or(url_or_id)
                .to_string()
        } else {
            url_or_id.to_string()
        }
    }

    /// Extract series slug from URL
    /// URLs: <https://www.svtplay.se/rapport>
    fn extract_series_slug(url_or_id: &str) -> String {
        if url_or_id.starts_with("http") {
            url_or_id
                .split('/')
                .rfind(|p| !p.is_empty() && !p.starts_with('?') && *p != "www.svtplay.se")
                .map_or(url_or_id, strip_query)
                .to_string()
        } else {
            url_or_id.to_string()
        }
    }

    /// Whether SVT lets this network watch the video at `/video/<id>/…`.
    /// Metadata only: no manifest is read.
    pub(crate) async fn access(&self, url: &str) -> Result<Access> {
        let id = segment_after(url, "video").ok_or_else(|| anyhow!("not a SVT video URL"))?;
        Self::access_from_json(&self.fetch_video_text(id).await?)
    }

    pub(crate) fn access_from_json(json: &str) -> Result<Access> {
        let value: serde_json::Value =
            serde_json::from_str(json).context("Failed to parse SVT video API response")?;
        let blocked = value
            .pointer("/rights/geoBlockedSweden")
            .and_then(serde_json::Value::as_bool)
            .ok_or_else(|| anyhow!("SVT video API response has no rights.geoBlockedSweden"))?;
        Ok(if blocked {
            Access::GeoBlocked {
                country: "Sweden",
                source: "SVT answered geoBlockedSweden",
            }
        } else {
            let now = time::OffsetDateTime::now_utc();
            let at = |key: &str| parse_time(value.pointer(&format!("/rights/{key}")));
            // The same references `get_stream_info` would accept.
            let playable_reference = value
                .get("videoReferences")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|refs| {
                    refs.iter().any(|r| {
                        matches!(
                            r.get("format").and_then(serde_json::Value::as_str),
                            Some("hls" | "dash-avc")
                        )
                    })
                });
            if at("validTo").is_some_and(|to| to < now) {
                Access::Expired {
                    source: "SVT rights.validTo has passed",
                }
            } else if at("validFrom").is_some_and(|from| from > now) {
                Access::NotPlayable("SVT rights.validFrom is in the future".to_string())
            } else if !playable_reference {
                Access::NotPlayable("SVT lists no hls or dash-avc video reference".to_string())
            } else {
                Access::Streamable
            }
        })
    }

    async fn fetch_video_text(&self, video_id: &str) -> Result<String> {
        let url = format!("{SVT_API_BASE}/{video_id}");

        let resp = self
            .client
            .get(&url)
            .header("Accept", "application/json")
            .send()
            .await
            .with_context(|| format!("SVT video API request failed for {video_id}"))?;

        if !resp.status().is_success() {
            return Err(anyhow!(
                "SVT API error: {} for video {}",
                resp.status(),
                video_id
            ));
        }

        crate::http_client::read_json_text_capped(resp)
            .await
            .context("Failed to read SVT video API")
    }

    async fn fetch_video_info(&self, video_id: &str) -> Result<SvtVideoResponse> {
        serde_json::from_str(&self.fetch_video_text(video_id).await?)
            .context("Failed to parse SVT video API response")
    }

    async fn fetch_series_text(&self, slug: &str) -> Result<String> {
        let body = serde_json::json!({
            "query": SERIES_QUERY,
            "variables": { "slugs": [slug] }
        });

        let resp = self
            .client
            .post(SVT_GRAPHQL_BASE)
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .with_context(|| format!("SVT GraphQL request failed for series '{slug}'"))?;

        if !resp.status().is_success() {
            return Err(anyhow!(
                "SVT GraphQL error: {} for series '{}'",
                resp.status(),
                slug
            ));
        }

        crate::http_client::read_json_text_capped(resp)
            .await
            .context("Failed to read SVT GraphQL response")
    }
}

impl Default for SvtProvider {
    fn default() -> Self {
        Self::new().expect("Failed to create SvtProvider")
    }
}

#[async_trait]
impl StreamProvider for SvtProvider {
    fn name(&self) -> &'static str {
        "svt"
    }

    fn matches(&self, url: &str) -> bool {
        use crate::util::http_url_on_host;
        http_url_on_host(url, &["svtplay.se", "www.svtplay.se"]).is_some()
            || http_url_on_host(url, &["svt.se", "www.svt.se"])
                .is_some_and(|u| u.path().starts_with("/play"))
    }

    async fn get_stream_info(&self, id: &str) -> Result<StreamInfo> {
        let video_id = Self::extract_video_id(id);
        let video = self.fetch_video_info(&video_id).await?;

        // Find the best HLS manifest
        let manifest_url = video
            .video_references
            .iter()
            .find(|r| r.format == "hls" || r.format == "dash-avc")
            .map(|r| r.url.clone())
            .ok_or_else(|| anyhow!("No HLS manifest found"))?;

        // Sign loss acceptable: content duration in seconds is non-negative
        #[allow(clippy::cast_sign_loss)]
        let duration = video.content_duration.map(|d| d as u64);

        let thumbnail_url = video.poster.map(|p| {
            // SVT image service URL
            format!("https://www.svtstatic.se/image/wide/992/{p}")
        });

        Ok(StreamInfo {
            id: video_id,
            title: video
                .program_title
                .unwrap_or_else(|| video.episode_title.clone().unwrap_or_default()),
            description: video.description,
            duration_seconds: duration,
            manifest_url,
            is_live: video.live.unwrap_or(false),
            qualities: vec![],
            thumbnail_url,
        })
    }

    async fn list_series(&self, series_id: &str) -> Result<SeriesInfo> {
        let slug = Self::extract_series_slug(series_id);
        let json = self.fetch_series_text(&slug).await?;
        series_from_json(&slug, &json, time::OffsetDateTime::now_utc())
    }
}

// Serde structures for SVT API responses

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SvtVideoResponse {
    #[allow(dead_code)]
    svt_id: Option<String>,
    program_title: Option<String>,
    episode_title: Option<String>,
    description: Option<String>,
    content_duration: Option<i64>,
    live: Option<bool>,
    video_references: Vec<SvtVideoReference>,
    poster: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SvtVideoReference {
    url: String,
    format: String,
}

fn parse_time(value: Option<&serde_json::Value>) -> Option<time::OffsetDateTime> {
    time::OffsetDateTime::parse(
        value?.as_str()?,
        &time::format_description::well_known::Rfc3339,
    )
    .ok()
}

/// One episode object; `None` when it is not watchable at `now` or has no
/// name or id. `season` is the season number of a `TvSeries` entry.
fn episode_from_json(
    ep: &serde_json::Value,
    season: Option<u32>,
    now: time::OffsetDateTime,
) -> Option<(time::OffsetDateTime, EpisodeInfo)> {
    let from = parse_time(ep.get("validFrom"))?;
    // A missing or unparsable end means no known expiry.
    let expired = parse_time(ep.get("validTo")).is_some_and(|to| to < now);
    if from > now || expired {
        return None;
    }
    let text = |key: &str| ep.get(key).and_then(serde_json::Value::as_str);
    let number = |key: &str| {
        ep.get(key)
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
    };
    Some((
        from,
        EpisodeInfo {
            id: text("videoSvtId").or_else(|| text("svtId"))?.to_string(),
            title: text("name")?.to_string(),
            episode_number: number("number"),
            season_number: season,
            duration_seconds: ep.get("duration").and_then(serde_json::Value::as_u64),
            publish_date: text("validFrom").map(str::to_string),
        },
    ))
}

/// Episodes of the first show or series in a `listablesBySlug` response that
/// are watchable at `now`, newest first.
fn series_from_json(slug: &str, json: &str, now: time::OffsetDateTime) -> Result<SeriesInfo> {
    let value: serde_json::Value =
        serde_json::from_str(json).context("Failed to parse SVT GraphQL response")?;
    if let Some(errors) = value.get("errors") {
        return Err(anyhow!("SVT GraphQL rejected the query: {errors}"));
    }
    let show = value
        .pointer("/data/listablesBySlug/0")
        .ok_or_else(|| anyhow!("Series not found: {slug}"))?;

    let mut found: Vec<(time::OffsetDateTime, EpisodeInfo)> = Vec::new();
    for ep in show
        .get("episodes")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
    {
        found.extend(episode_from_json(ep, None, now));
    }
    for season in show
        .get("seasons")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
    {
        let number = season
            .get("number")
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        for ep in season
            .get("episodes")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
        {
            found.extend(episode_from_json(ep, number, now));
        }
    }
    found.sort_by_key(|(from, _)| std::cmp::Reverse(*from));

    Ok(SeriesInfo {
        id: slug.to_string(),
        title: show
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(slug)
            .to_string(),
        episodes: found.into_iter().map(|(_, ep)| ep).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shape of the live answer (2026-12-13, video 8opXPGG): `redirect` on a
    /// reference is a URL string, not the boolean it once was.
    #[test]
    fn video_answer_with_a_redirect_url_parses() {
        let json = r#"{"svtId":"8opXPGG","programTitle":"Nobel","contentDuration":2400,"videoReferences":[{"url":"https://switcher.cdn.svt.se/redirect/9d75e7c1/hls-cmaf-avc.m3u8","format":"hls","redirect":"https://switcher.cdn.svt.se/redirect/9d75e7c1/hls-cmaf-avc.m3u8"},{"url":"https://x.example/a.mpd","format":"dash","redirect":false}]}"#;
        let video: SvtVideoResponse = serde_json::from_str(json).unwrap();
        assert_eq!(video.video_references.len(), 2);
        assert_eq!(video.video_references[0].format, "hls");
    }

    fn now() -> time::OffsetDateTime {
        time::OffsetDateTime::parse(
            "2026-12-11T12:00:00+01:00",
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap()
    }

    #[test]
    fn show_lists_only_watchable_episodes_newest_first() {
        let json = include_str!("../../../tests/fixtures/nordic/svt-series-tvshow.json");
        let series = series_from_json("rapport", json, now()).unwrap();
        assert_eq!(series.title, "Rapport");
        let titles: Vec<&str> = series.episodes.iter().map(|e| e.title.as_str()).collect();
        // The 4 Dec episode expired on 10 Dec; the 15 Jan one is not out yet.
        assert_eq!(titles, ["Fre 11 dec 06:30", "Tors 10 dec 19:30"]);
        assert_eq!(series.episodes[0].id, "vId9999");
        assert_eq!(series.episodes[0].duration_seconds, Some(180));
        assert_eq!(
            series.episodes[0].publish_date.as_deref(),
            Some("2026-12-11T06:30:00+01:00")
        );
    }

    #[test]
    fn series_lists_episodes_with_season_and_number() {
        let json = include_str!("../../../tests/fixtures/nordic/svt-series-tvseries.json");
        let series = series_from_json("bonusfamiljen", json, now()).unwrap();
        assert_eq!(series.title, "Bonusfamiljen");
        assert_eq!(series.episodes.len(), 3);
        let newest = &series.episodes[0];
        assert_eq!(
            (newest.season_number, newest.episode_number),
            (Some(2), Some(1))
        );
    }

    #[test]
    fn unknown_slug_is_an_error() {
        let err =
            series_from_json("nope", r#"{"data":{"listablesBySlug":[]}}"#, now()).unwrap_err();
        assert!(err.to_string().contains("not found"), "{err}");
    }

    #[test]
    fn test_extract_video_id() {
        assert_eq!(SvtProvider::extract_video_id("ABC123"), "ABC123");
        assert_eq!(
            SvtProvider::extract_video_id("https://www.svtplay.se/video/ABC123/title-slug"),
            "ABC123"
        );
        assert_eq!(
            SvtProvider::extract_video_id("https://www.svtplay.se/video/ABC123?foo=bar"),
            "ABC123"
        );
    }

    #[test]
    fn test_extract_series_slug() {
        assert_eq!(SvtProvider::extract_series_slug("rapport"), "rapport");
        assert_eq!(
            SvtProvider::extract_series_slug("https://www.svtplay.se/rapport"),
            "rapport"
        );
        assert_eq!(
            SvtProvider::extract_series_slug("https://www.svtplay.se/rapport?foo=bar"),
            "rapport"
        );
    }

    #[test]
    fn test_matches() {
        let provider = SvtProvider::default();
        assert!(provider.matches("https://www.svtplay.se/video/ABC123"));
        assert!(provider.matches("https://svt.se/play/video/ABC123"));
        assert!(!provider.matches("https://example.com"));
        assert!(!provider.matches("https://evil.example/svtplay.se/video/X"));
        assert!(!provider.matches("https://notsvt.se/play/video/X"));
    }
}
