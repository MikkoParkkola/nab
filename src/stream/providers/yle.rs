// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Yle Areena streaming provider

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use reqwest::Client;
use serde::Deserialize;

use super::common::last_path_segment_without_query;
use super::nrk::parse_iso8601_duration;
use crate::stream::provider::{Access, EpisodeInfo, SeriesInfo, StreamInfo, StreamProvider};

const YLE_APP_ID: &str = "player_static_prod";
const YLE_APP_KEY: &str = "8930d72170e48303cf5f3867780d549b";
const YLE_API_BASE: &str = "https://player.api.yle.fi/v1/preview";
/// The only origin the app id and key are sent to when following a list URL
/// from a page.
const YLE_LIST_BASE: &str = "https://areena.api.yle.fi/v1/ui/content/list?";
/// Seasons fetched for one series before the rest are left out.
const MAX_SEASONS: usize = 20;

/// What Yle's preview API says about playing a programme from here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum YleAvailability {
    /// An on-demand, channel or event stream is playable.
    Streamable,
    /// Yle answered `not_allowed`: the programme is not playable from this
    /// network (it is limited to Finland).
    NotAllowed,
    /// Yle answered `gone`: the programme has expired.
    Gone,
}

pub struct YleProvider {
    client: Client,
}

impl From<YleAvailability> for Access {
    fn from(value: YleAvailability) -> Self {
        match value {
            YleAvailability::Streamable => Self::Streamable,
            YleAvailability::NotAllowed => Self::GeoBlocked {
                country: "Finland",
                source: "Yle answered not_allowed",
            },
            YleAvailability::Gone => Self::Expired {
                source: "Yle answered gone",
            },
        }
    }
}

impl YleProvider {
    /// Classify a preview API body.
    pub(crate) fn availability_from_json(json: &str) -> Result<YleAvailability> {
        let value: serde_json::Value =
            serde_json::from_str(json).context("Failed to parse Yle preview API response")?;
        let data = value
            .get("data")
            .ok_or_else(|| anyhow!("Yle preview API response has no data"))?;
        let has = |key: &str| data.get(key).is_some_and(|v| !v.is_null());
        if has("ongoing_ondemand") || has("ongoing_channel") || has("ongoing_event") {
            Ok(YleAvailability::Streamable)
        } else if has("not_allowed") {
            Ok(YleAvailability::NotAllowed)
        } else if has("gone") {
            Ok(YleAvailability::Gone)
        } else {
            Err(anyhow!("Yle preview API answered with no known state"))
        }
    }

    pub fn new() -> Result<Self> {
        let client = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
            .user_agent("nab/1.0")
            .build()?;
        Ok(Self { client })
    }

    fn preview_url(program_id: &str) -> String {
        format!(
            "{YLE_API_BASE}/{program_id}.json?language=fin&ssl=true&countryCode=FI&host=areenaylefi&app_id={YLE_APP_ID}&app_key={YLE_APP_KEY}&isPortabilityRegion=true"
        )
    }

    fn extract_program_id(url_or_id: &str) -> String {
        // Raw IDs, full URLs and scheme-less URLs (`areena.yle.fi/1-X`, which
        // `nab stream` routes here) all reduce to the last path segment; a
        // `#fragment` or `?query` never belongs to the ID.
        let without_fragment = url_or_id.split('#').next().unwrap_or(url_or_id);
        last_path_segment_without_query(without_fragment)
            .unwrap_or(without_fragment)
            .to_string()
    }

    fn select_ongoing(data: YlePreviewData) -> Result<(YleOngoing, bool)> {
        if let Some(ongoing) = data.ongoing_ondemand {
            Ok((ongoing, false))
        } else if let Some(ongoing) = data.ongoing_channel {
            Ok((ongoing, true))
        } else if let Some(ongoing) = data.ongoing_event {
            Ok((ongoing, true))
        } else {
            Err(anyhow!(
                "No active stream found (may be expired or pending)"
            ))
        }
    }

    async fn fetch_preview_text(&self, program_id: &str) -> Result<String> {
        let url = Self::preview_url(program_id);
        let resp = self
            .client
            .get(&url)
            .header("Referer", "https://areena.yle.fi")
            .header("Origin", "https://areena.yle.fi")
            .send()
            .await
            .with_context(|| format!("Yle preview API request failed for {program_id}"))?;

        if !resp.status().is_success() {
            return Err(anyhow!(
                "Yle API error: {} for program {}",
                resp.status(),
                program_id
            ));
        }

        crate::http_client::read_json_text_capped(resp)
            .await
            .context("Failed to read Yle preview API response")
    }

    async fn fetch_preview(&self, program_id: &str) -> Result<YlePreviewResponse> {
        serde_json::from_str(&self.fetch_preview_text(program_id).await?)
            .context("Failed to parse Yle preview API response")
    }

    /// Ask the preview API whether `url_or_id` can be played from here.
    /// Metadata only: no manifest is read.
    pub(crate) async fn availability(&self, url_or_id: &str) -> Result<YleAvailability> {
        let id = Self::extract_program_id(url_or_id);
        Self::availability_from_json(&self.fetch_preview_text(&id).await?)
    }

    /// The list in a series page's `__NEXT_DATA__` that carries the episodes:
    /// its source is an Areena list URL with a `path.season` parameter.
    fn episode_list(next_data: &serde_json::Value) -> Option<&serde_json::Value> {
        next_data
            .pointer("/props/pageProps/view/tabs")?
            .as_array()?
            .iter()
            .filter_map(|tab| tab.get("content")?.as_array())
            .flatten()
            .find(|item| {
                item.pointer("/source/uri")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|uri| {
                        uri.starts_with(YLE_LIST_BASE) && uri.contains("path.season=")
                    })
            })
    }

    /// The episode-list API URL that a series page's `__NEXT_DATA__` points at.
    pub(crate) fn episode_list_uri(next_data: &serde_json::Value) -> Option<String> {
        Some(
            Self::episode_list(next_data)?
                .pointer("/source/uri")?
                .as_str()?
                .to_string(),
        )
    }

    /// Season ids offered by the episode list's season dropdown, in page
    /// order, each once.
    pub(crate) fn season_ids(next_data: &serde_json::Value) -> Vec<String> {
        let mut ids: Vec<String> = Self::episode_list(next_data)
            .and_then(|list| list.get("filters")?.as_array())
            .into_iter()
            .flatten()
            .filter_map(|filter| filter.get("options")?.as_array())
            .flatten()
            .filter_map(|option| {
                Some(
                    option
                        .pointer("/parameters/path.season")?
                        .as_str()?
                        .to_string(),
                )
            })
            .collect();
        let mut seen = std::collections::HashSet::new();
        ids.retain(|id| seen.insert(id.clone()));
        ids
    }

    /// `uri` with its `path.season` parameter set to `season` (added when
    /// the URL has none).
    pub(crate) fn list_uri_for_season(uri: &str, season: &str) -> Option<String> {
        let url = url::Url::parse(uri).ok()?;
        let mut replaced = false;
        let mut pairs: Vec<(String, String)> = url
            .query_pairs()
            .map(|(key, value)| {
                let value = if key == "path.season" {
                    replaced = true;
                    season.to_string()
                } else {
                    value.into_owned()
                };
                (key.into_owned(), value)
            })
            .collect();
        if !replaced {
            pairs.push(("path.season".to_string(), season.to_string()));
        }
        let mut swapped = url.clone();
        swapped.query_pairs_mut().clear().extend_pairs(pairs);
        Some(swapped.into())
    }

    /// The page to read for a program id or URL: the Swedish Arenan host
    /// when the caller named it, else Areena.
    fn page_url(series_id: &str) -> String {
        let id = Self::extract_program_id(series_id);
        let host = if crate::util::http_url_on_host(series_id, &["arenan.yle.fi"]).is_some() {
            "arenan.yle.fi"
        } else {
            "areena.yle.fi"
        };
        format!("https://{host}/{id}")
    }

    /// Episodes from an Areena list API response (`data[]` cards). Cards
    /// without an id or title are left out; a title is never made up.
    pub(crate) fn episodes_from_list_json(json: &str) -> Result<Vec<EpisodeInfo>> {
        let value: serde_json::Value =
            serde_json::from_str(json).context("Failed to parse Yle episode list response")?;
        let cards = value
            .get("data")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| anyhow!("Yle episode list response has no data"))?;
        Ok(cards
            .iter()
            .filter_map(|card| {
                let labels = card.get("labels")?.as_array()?;
                let raw = |label_type: &str| {
                    labels
                        .iter()
                        .find(|l| l.get("type").and_then(|t| t.as_str()) == Some(label_type))
                        .and_then(|l| l.get("raw")?.as_str())
                };
                Some(EpisodeInfo {
                    id: raw("itemId")?.to_string(),
                    title: card
                        .get("title")?
                        .as_str()
                        .map(str::trim)
                        .filter(|t| !t.is_empty())?
                        .to_string(),
                    episode_number: None,
                    season_number: None,
                    duration_seconds: raw("generic").and_then(parse_iso8601_duration),
                    publish_date: None,
                })
            })
            .collect())
    }

    /// The `__NEXT_DATA__` JSON embedded in a page.
    fn next_data_from_html(html: &str) -> Option<serde_json::Value> {
        let tag = html.find("__NEXT_DATA__")?;
        let start = tag + html[tag..].find('>')? + 1;
        let end = start + html[start..].find("</script>")?;
        serde_json::from_str(&html[start..end]).ok()
    }
}

impl Default for YleProvider {
    fn default() -> Self {
        Self::new().expect("Failed to create YleProvider")
    }
}

impl YleProvider {
    /// Get fresh, playable manifest URL using yle-dl as fallback
    /// The preview API returns short-lived Akamai tokens that expire quickly.
    /// yle-dl uses the Kaltura API to get fresh, long-lived URLs.
    pub async fn get_fresh_manifest_url(&self, program_id: &str) -> Result<String> {
        use tokio::process::Command;

        let id = Self::extract_program_id(program_id);
        let url = format!("https://areena.yle.fi/{id}");

        let output = Command::new("yle-dl")
            .arg("--showurl")
            .arg(&url)
            .output()
            .await?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(anyhow!("yle-dl failed: {stderr}"));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let urls: Vec<&str> = stdout.lines().collect();

        // yle-dl returns multiple quality options, pick the best (last is usually highest quality)
        urls.last()
            .map(std::string::ToString::to_string)
            .ok_or_else(|| anyhow!("No manifest URL returned by yle-dl"))
    }

    /// Check if yle-dl is available
    pub async fn yle_dl_available() -> bool {
        use tokio::process::Command;

        Command::new("yle-dl")
            .arg("--version")
            .output()
            .await
            .is_ok_and(|o| o.status.success())
    }
}

#[async_trait]
impl StreamProvider for YleProvider {
    fn name(&self) -> &'static str {
        "yle"
    }

    fn matches(&self, url: &str) -> bool {
        crate::util::http_url_on_host(url, &["areena.yle.fi", "arenan.yle.fi"]).is_some()
    }

    async fn get_stream_info(&self, id: &str) -> Result<StreamInfo> {
        let program_id = Self::extract_program_id(id);
        let preview = self.fetch_preview(&program_id).await?;

        let (ongoing, is_live) = Self::select_ongoing(preview.data)?;

        let manifest_url = ongoing
            .manifest_url
            .ok_or_else(|| anyhow!("No manifest URL in response"))?;

        let title = ongoing
            .title
            .and_then(|t| t.fin.or(t.swe).or(t.eng))
            .unwrap_or_else(|| program_id.clone());

        let description = ongoing.description.and_then(|d| d.fin.or(d.swe));

        let duration = ongoing.duration.map(|d| d.duration_in_seconds);

        let thumbnail_url = ongoing.image.map(|img| {
            format!(
                "https://images.cdn.yle.fi/image/upload/f_auto,c_limit,w_1080,q_auto/v{}/{}",
                img.version.unwrap_or(1),
                img.id
            )
        });

        Ok(StreamInfo {
            id: program_id,
            title,
            description,
            duration_seconds: duration,
            manifest_url,
            is_live,
            qualities: vec![], // Will be parsed from manifest
            thumbnail_url,
        })
    }

    async fn list_series(&self, series_id: &str) -> Result<SeriesInfo> {
        let id = Self::extract_program_id(series_id);
        let page_url = Self::page_url(series_id);
        let page = self
            .client
            .get(&page_url)
            .send()
            .await
            .with_context(|| format!("Yle page request failed for {id}"))?;
        let html = crate::http_client::read_text_capped(page)
            .await
            .with_context(|| format!("Yle page body failed for {id}"))?;
        let next_data = Self::next_data_from_html(&html)
            .ok_or_else(|| anyhow!("Yle page {id} has no __NEXT_DATA__"))?;

        let title = next_data
            .pointer("/props/pageProps/view/title")
            .and_then(|v| v.as_str())
            .unwrap_or(&id)
            .to_string();

        // A programme without an episode tab (a film, a one-off) has no list.
        let Some(uri) = Self::episode_list_uri(&next_data) else {
            return Ok(SeriesInfo {
                id,
                title,
                episodes: vec![],
            });
        };
        // The page's URL carries a short-lived token; one token serves every
        // season, by swapping `path.season`.
        // ponytail: capped at MAX_SEASONS requests, so a series with more
        // seasons lists only the first ones.
        let seasons = Self::season_ids(&next_data);
        let mut episodes = Vec::new();
        if seasons.is_empty() {
            episodes = self.fetch_list(&uri, &id).await?;
        } else {
            for (index, season) in seasons.iter().take(MAX_SEASONS).enumerate() {
                let season_uri = Self::list_uri_for_season(&uri, season)
                    .ok_or_else(|| anyhow!("Yle season list URL for {id} could not be built"))?;
                let number = u32::try_from(index + 1).ok();
                for mut episode in self.fetch_list(&season_uri, &id).await? {
                    episode.season_number = number;
                    episodes.push(episode);
                }
            }
            // Newest first: the seasons and their episodes come oldest first.
            episodes.reverse();
        }
        Ok(SeriesInfo {
            id,
            title,
            episodes,
        })
    }
}

impl YleProvider {
    /// One page of an Areena list API response, with the static app id and key.
    async fn fetch_list(&self, uri: &str, id: &str) -> Result<Vec<EpisodeInfo>> {
        // The app id and key go only to the Areena list API.
        if !uri.starts_with(YLE_LIST_BASE) {
            return Err(anyhow!(
                "Yle episode list URL for {id} is not an Areena list URL"
            ));
        }
        let url = format!("{uri}&app_id={YLE_APP_ID}&app_key={YLE_APP_KEY}");
        // The URL carries the page's short-lived token, so request errors drop it.
        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("Yle episode list request failed for {id}"))?;
        if !resp.status().is_success() {
            return Err(anyhow!(
                "Yle episode list error: {} for {}",
                resp.status(),
                id
            ));
        }
        let body = crate::http_client::read_json_text_capped(resp)
            .await
            .context("Failed to read Yle episode list response")?;
        Self::episodes_from_list_json(&body)
    }
}

// Serde structures for Yle API response
#[derive(Debug, Deserialize)]
struct YlePreviewResponse {
    data: YlePreviewData,
}

#[derive(Debug, Deserialize)]
struct YlePreviewData {
    ongoing_ondemand: Option<YleOngoing>,
    ongoing_channel: Option<YleOngoing>,
    ongoing_event: Option<YleOngoing>,
    #[allow(dead_code)]
    pending_event: Option<YleOngoing>,
    #[allow(dead_code)]
    gone: Option<YleGone>,
}

#[derive(Debug, Deserialize)]
struct YleOngoing {
    #[allow(dead_code)]
    media_id: Option<String>,
    manifest_url: Option<String>,
    title: Option<LocalizedText>,
    description: Option<LocalizedText>,
    duration: Option<YleDuration>,
    #[allow(dead_code)]
    start_time: Option<String>,
    image: Option<YleImage>,
    #[allow(dead_code)]
    content_type: Option<String>,
    #[allow(dead_code)]
    region: Option<String>,
}

#[derive(Debug, Deserialize)]
struct YleGone {
    #[allow(dead_code)]
    title: Option<LocalizedText>,
    #[allow(dead_code)]
    description: Option<LocalizedText>,
}

#[derive(Debug, Deserialize)]
struct LocalizedText {
    fin: Option<String>,
    swe: Option<String>,
    eng: Option<String>,
}

#[derive(Debug, Deserialize)]
struct YleDuration {
    duration_in_seconds: u64,
}

#[derive(Debug, Deserialize)]
struct YleImage {
    id: String,
    version: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ongoing(manifest_url: &str) -> YleOngoing {
        YleOngoing {
            media_id: None,
            manifest_url: Some(manifest_url.to_string()),
            title: None,
            description: None,
            duration: None,
            start_time: None,
            image: None,
            content_type: None,
            region: None,
        }
    }

    #[test]
    fn test_extract_program_id() {
        assert_eq!(YleProvider::extract_program_id("1-50552121"), "1-50552121");
        assert_eq!(
            YleProvider::extract_program_id("https://areena.yle.fi/1-50552121"),
            "1-50552121"
        );
        assert_eq!(
            YleProvider::extract_program_id("https://areena.yle.fi/1-50552121?foo=bar"),
            "1-50552121"
        );
        // Scheme-less Areena inputs reach the provider whole.
        assert_eq!(
            YleProvider::extract_program_id("areena.yle.fi/1-50552121"),
            "1-50552121"
        );
        assert_eq!(
            YleProvider::extract_program_id("arenan.yle.fi/1-50552121"),
            "1-50552121"
        );
        assert_eq!(
            YleProvider::extract_program_id("areena.yle.fi/1-50552121?foo=bar"),
            "1-50552121"
        );
        assert_eq!(
            YleProvider::extract_program_id("1-50552121?foo=bar"),
            "1-50552121"
        );
        assert_eq!(
            YleProvider::extract_program_id("https://areena.yle.fi/1-50552121#jakso"),
            "1-50552121"
        );
        assert_eq!(
            YleProvider::extract_program_id("areena.yle.fi/1-50552121?a=b#c/d"),
            "1-50552121"
        );
    }

    #[test]
    fn series_page_points_at_its_season_episode_list() {
        let next: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/nordic/yle-next-data.json"
        ))
        .unwrap();
        let uri = YleProvider::episode_list_uri(&next).expect("episode list uri");
        assert!(uri.starts_with("https://areena.api.yle.fi/v1/ui/content/list?"));
        assert!(uri.contains("path.season=1-2642057"), "{uri}");
        // Not the recommendations list on the same page.
        assert!(!uri.contains("recommendations"));
    }

    #[test]
    fn episode_list_response_gives_real_titles_and_ids() {
        let json = include_str!("../../../tests/fixtures/nordic/yle-episodes.json");
        let episodes = YleProvider::episodes_from_list_json(json).unwrap();
        assert_eq!(episodes.len(), 19);
        assert_eq!(episodes[0].id, "1-2642056");
        assert_eq!(episodes[0].title, "1. Isän isäntä");
        assert_eq!(episodes[0].duration_seconds, Some(1757));
        assert!(
            episodes
                .iter()
                .all(|e| !e.title.is_empty() && e.title != "Episode")
        );
    }

    #[test]
    fn multi_season_page_lists_every_season_id_in_order() {
        let next: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/nordic/yle-next-multiseason.json"
        ))
        .unwrap();
        assert_eq!(
            YleProvider::season_ids(&next),
            ["1-3995049", "1-4565061", "1-50366517"]
        );
    }

    #[test]
    fn list_uri_swaps_only_the_season() {
        let uri = "https://areena.api.yle.fi/v1/ui/content/list?token=T&path.season=1-3995049&language=fi&v=10";
        let swapped = YleProvider::list_uri_for_season(uri, "1-4565061").unwrap();
        assert!(swapped.contains("path.season=1-4565061"), "{swapped}");
        assert!(!swapped.contains("1-3995049"), "{swapped}");
        assert!(swapped.contains("token=T"), "{swapped}");
        assert!(swapped.contains("language=fi"), "{swapped}");
    }

    #[test]
    fn list_uri_without_a_season_gets_one() {
        let uri = "https://areena.api.yle.fi/v1/ui/content/list?token=T&language=fi";
        let swapped = YleProvider::list_uri_for_season(uri, "1-4565061").unwrap();
        assert!(swapped.contains("path.season=1-4565061"), "{swapped}");
        assert!(swapped.contains("token=T"), "{swapped}");
    }

    #[test]
    fn arenan_urls_stay_on_arenan() {
        assert_eq!(
            YleProvider::page_url("https://arenan.yle.fi/1-50552121"),
            "https://arenan.yle.fi/1-50552121"
        );
        assert_eq!(
            YleProvider::page_url("https://areena.yle.fi/1-50552121?autoplay=true"),
            "https://areena.yle.fi/1-50552121"
        );
        assert_eq!(
            YleProvider::page_url("1-50552121"),
            "https://areena.yle.fi/1-50552121"
        );
    }

    #[test]
    fn test_preview_url() {
        let url = YleProvider::preview_url("1-50552121");
        assert!(url.contains("player.api.yle.fi"));
        assert!(url.contains("app_key="));
        assert!(url.contains("1-50552121"));
    }

    #[test]
    fn test_matches() {
        let provider = YleProvider::default();
        assert!(provider.matches("https://areena.yle.fi/1-50552121"));
        assert!(provider.matches("https://arenan.yle.fi/1-50552121"));
        assert!(!provider.matches("https://example.com"));
        assert!(!provider.matches("https://evil.example/areena.yle.fi/1-50552121"));
        assert!(!provider.matches("https://areena.yle.fi.evil.example/1-50552121"));
    }

    #[test]
    fn test_select_ongoing_prefers_ondemand_and_marks_not_live() {
        let (ongoing, is_live) = YleProvider::select_ongoing(YlePreviewData {
            ongoing_ondemand: Some(test_ongoing("https://vod.example/manifest.m3u8")),
            ongoing_channel: Some(test_ongoing("https://live.example/channel.m3u8")),
            ongoing_event: Some(test_ongoing("https://live.example/event.m3u8")),
            pending_event: None,
            gone: None,
        })
        .expect("ondemand variant should be selected");

        assert_eq!(
            ongoing.manifest_url.as_deref(),
            Some("https://vod.example/manifest.m3u8")
        );
        assert!(!is_live);
    }

    #[test]
    fn test_select_ongoing_marks_live_when_channel_selected() {
        let (ongoing, is_live) = YleProvider::select_ongoing(YlePreviewData {
            ongoing_ondemand: None,
            ongoing_channel: Some(test_ongoing("https://live.example/channel.m3u8")),
            ongoing_event: None,
            pending_event: None,
            gone: None,
        })
        .expect("channel variant should be selected");

        assert_eq!(
            ongoing.manifest_url.as_deref(),
            Some("https://live.example/channel.m3u8")
        );
        assert!(is_live);
    }
}
