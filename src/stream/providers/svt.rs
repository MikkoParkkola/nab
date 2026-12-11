//! SVT Play (Swedish) streaming provider

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use reqwest::Client;
use serde::Deserialize;

use super::common::{last_path_segment_without_query, segment_after, strip_query};
use crate::stream::provider::{EpisodeInfo, SeriesInfo, StreamInfo, StreamProvider};

const SVT_API_BASE: &str = "https://api.svt.se/video";
const SVT_GRAPHQL_BASE: &str = "https://api.svt.se/contento/graphql";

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

    async fn fetch_video_info(&self, video_id: &str) -> Result<SvtVideoResponse> {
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

        resp.json()
            .await
            .context("Failed to parse SVT video API response")
    }

    async fn fetch_series_info(&self, slug: &str) -> Result<SvtGraphQLResponse> {
        let query = r"
            query TitlePage($titleSlugs: [String!]) {
                listablesBySlug(slugs: $titleSlugs) {
                    ... on TvShow {
                        name
                        id
                        associatedContent(include: [EPISODE, CLIP]) {
                            items {
                                item {
                                    ... on Episode {
                                        id
                                        name
                                        positionInSeason
                                        parent {
                                            ... on Season {
                                                seasonNumber
                                            }
                                        }
                                        duration
                                        publishDate
                                        videoSvtId
                                    }
                                }
                            }
                        }
                    }
                }
            }
        ";

        let body = serde_json::json!({
            "query": query,
            "variables": {
                "titleSlugs": [slug]
            }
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

        resp.json()
            .await
            .context("Failed to parse SVT GraphQL response")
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
        let graphql_resp = self.fetch_series_info(&slug).await?;

        let show = graphql_resp
            .data
            .listables_by_slug
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("Series not found: {slug}"))?;

        let episodes = show
            .associated_content
            .unwrap_or_default()
            .into_iter()
            .flat_map(|ac| ac.items.unwrap_or_default())
            .filter_map(|item| {
                let ep = item.item?;
                // Sign loss acceptable: episode/season/duration values are non-negative
                #[allow(clippy::cast_sign_loss)]
                Some(EpisodeInfo {
                    id: ep.video_svt_id.unwrap_or(ep.id),
                    title: ep.name,
                    episode_number: ep.position_in_season.map(|p| p as u32),
                    season_number: ep.parent.and_then(|p| p.season_number).map(|s| s as u32),
                    duration_seconds: ep.duration.map(|d| d as u64),
                    publish_date: ep.publish_date,
                })
            })
            .collect();

        Ok(SeriesInfo {
            id: slug,
            title: show.name,
            episodes,
        })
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
    #[allow(dead_code)]
    redirect: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SvtGraphQLResponse {
    data: SvtGraphQLData,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SvtGraphQLData {
    listables_by_slug: Vec<SvtShow>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SvtShow {
    name: String,
    #[allow(dead_code)]
    id: String,
    associated_content: Option<Vec<SvtAssociatedContent>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SvtAssociatedContent {
    items: Option<Vec<SvtContentItem>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SvtContentItem {
    item: Option<SvtEpisode>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SvtEpisode {
    id: String,
    name: String,
    position_in_season: Option<i32>,
    parent: Option<SvtSeason>,
    duration: Option<i64>,
    publish_date: Option<String>,
    video_svt_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SvtSeason {
    season_number: Option<i32>,
}

/// Episodes of the first show or series in a `listablesBySlug` response that
/// are watchable at `now`, newest first.
fn series_from_json(
    _slug: &str,
    _json: &str,
    _now: time::OffsetDateTime,
) -> Result<SeriesInfo> {
    Err(anyhow!("not implemented"))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!((newest.season_number, newest.episode_number), (Some(2), Some(1)));
    }

    #[test]
    fn unknown_slug_is_an_error() {
        let err = series_from_json("nope", r#"{"data":{"listablesBySlug":[]}}"#, now())
            .unwrap_err();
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
