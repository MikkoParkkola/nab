// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! NRK (Norwegian) streaming provider

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use reqwest::Client;
use serde::Deserialize;

use super::common::{last_path_segment_without_query, segment_after, strip_query};
use crate::stream::provider::{Access, EpisodeInfo, SeriesInfo, StreamInfo, StreamProvider};

const NRK_PSAPI_BASE: &str = "https://psapi.nrk.no";
const NRK_PLAYBACK_BASE: &str = "https://psapi.nrk.no/playback";
/// Seasons fetched for one series before the rest are left out.
const MAX_SEASONS: usize = 20;

pub struct NrkProvider {
    client: Client,
}

impl NrkProvider {
    pub fn new() -> Result<Self> {
        let client = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
            .user_agent("nab/1.0")
            .build()?;
        Ok(Self { client })
    }

    /// Extract program ID from URL or return as-is if already an ID
    /// URLs: <https://tv.nrk.no/program/KMTE50001219>
    /// URLs: <https://tv.nrk.no/serie/nytt-paa-nytt/sesong/59/episode/7>
    fn extract_program_id(url_or_id: &str) -> String {
        if url_or_id.starts_with("http") {
            // Check for /program/ID pattern
            if let Some(program_id) = segment_after(url_or_id, "program") {
                return program_id.to_string();
            }

            // /serie/<series>/sesong/<n>/episode/<prfId>: the episode segment is
            // the programme id itself
            if let Some(id) = segment_after(url_or_id, "episode").filter(|s| is_prf_id(s)) {
                return id.to_string();
            }

            // For series URLs with an episode number, return the full path for later handling
            if url_or_id.contains("/serie/") && url_or_id.contains("/episode/") {
                // Return series-id/season/episode format
                let parts: Vec<&str> = url_or_id.split('/').collect();
                let serie_idx = parts.iter().position(|&p| p == "serie");
                if let Some(idx) = serie_idx
                    && idx + 5 < parts.len()
                {
                    return format!(
                        "{}/s{}/e{}",
                        parts[idx + 1],
                        parts[idx + 3],              // sesong number
                        strip_query(parts[idx + 5])  // episode number
                    );
                }
            }

            // Fallback: last path segment
            last_path_segment_without_query(url_or_id)
                .unwrap_or(url_or_id)
                .to_string()
        } else {
            url_or_id.to_string()
        }
    }

    /// Extract series ID from URL
    fn extract_series_id(url_or_id: &str) -> String {
        if url_or_id.starts_with("http") {
            segment_after(url_or_id, "serie")
                .or_else(|| last_path_segment_without_query(url_or_id))
                .unwrap_or(url_or_id)
                .to_string()
        } else {
            url_or_id.to_string()
        }
    }

    /// Why a programme with no playable stream cannot be played, from NRK's
    /// metadata answer for it; the generic message only when the answer does
    /// not say.
    fn no_playable_error(metadata_json: &str) -> anyhow::Error {
        match Self::access_from_json(metadata_json) {
            Ok(Access::GeoBlocked { country, source }) => {
                anyhow!("NRK: not streamable outside {country} ({source})")
            }
            Ok(Access::Expired { source }) => anyhow!("NRK: expired ({source})"),
            Ok(Access::NotPlayable(reason)) => anyhow!("NRK: not playable now ({reason})"),
            _ => anyhow!("No playable content found"),
        }
    }

    /// Whether NRK lets this network watch `/program/<id>`. Metadata only:
    /// no manifest is read.
    pub(crate) async fn access(&self, url: &str) -> Result<Access> {
        let id = segment_after(url, "program")
            .or_else(|| segment_after(url, "episode").filter(|s| is_prf_id(s)))
            .ok_or_else(|| anyhow!("not a NRK programme URL"))?;
        Self::access_from_json(
            &self
                .fetch_psapi_text(&format!("/playback/metadata/{id}"))
                .await?,
        )
    }

    pub(crate) fn access_from_json(json: &str) -> Result<Access> {
        let value: serde_json::Value =
            serde_json::from_str(json).context("Failed to parse NRK metadata response")?;
        let blocked = value
            .pointer("/availability/isGeoBlocked")
            .and_then(serde_json::Value::as_bool)
            .ok_or_else(|| anyhow!("NRK metadata has no availability.isGeoBlocked"))?;
        let playability = value.get("playability").and_then(serde_json::Value::as_str);
        Ok(if blocked {
            // NRK's own endUserMessage says "kun tilgjengelig innenfor EØS"
            // (only available inside the EEA); the data carries no country.
            Access::GeoBlocked {
                country: "Norway/EEA",
                source: "NRK answered isGeoBlocked",
            }
        } else if playability == Some("playable") {
            Access::Streamable
        } else if let Some(state) = playability {
            let message = value
                .pointer("/nonPlayable/endUserMessage")
                .and_then(serde_json::Value::as_str);
            Access::NotPlayable(match message {
                Some(m) => format!("NRK says {state}: {m}"),
                None => format!("NRK says {state}"),
            })
        } else {
            Access::Unknown("NRK metadata has no playability".to_string())
        })
    }

    async fn fetch_playback_manifest(&self, program_id: &str) -> Result<NrkPlaybackResponse> {
        let url = format!("{NRK_PLAYBACK_BASE}/manifest/program/{program_id}");

        let resp = self
            .client
            .get(&url)
            .header("Accept", "application/json")
            .send()
            .await
            .with_context(|| format!("NRK playback API request failed for {program_id}"))?;

        if !resp.status().is_success() {
            return Err(anyhow!(
                "NRK Playback API error: {} for program {}",
                resp.status(),
                program_id
            ));
        }

        crate::http_client::read_json_capped(resp)
            .await
            .context("Failed to parse NRK playback API response")
    }

    async fn fetch_program_metadata(&self, program_id: &str) -> Result<NrkProgramMetadata> {
        let url = format!("{NRK_PSAPI_BASE}/tv/catalog/programs/{program_id}");

        let resp = self
            .client
            .get(&url)
            .header("Accept", "application/json")
            .send()
            .await
            .with_context(|| format!("NRK PSAPI request failed for {program_id}"))?;

        if !resp.status().is_success() {
            return Err(anyhow!(
                "NRK PSAPI error: {} for program {}",
                resp.status(),
                program_id
            ));
        }

        crate::http_client::read_json_capped(resp)
            .await
            .context("Failed to parse NRK program metadata response")
    }

    async fn fetch_series_text(&self, series_id: &str) -> Result<String> {
        self.fetch_psapi_text(&format!("/tv/catalog/series/{series_id}"))
            .await
    }

    /// GET a `psapi` catalogue path and return the body.
    async fn fetch_psapi_text(&self, path: &str) -> Result<String> {
        let url = format!("{NRK_PSAPI_BASE}{path}");

        let resp = self
            .client
            .get(&url)
            .header("Accept", "application/json")
            .send()
            .await
            .with_context(|| format!("NRK API request failed for {path}"))?;

        if !resp.status().is_success() {
            return Err(anyhow!("NRK API error: {} for {}", resp.status(), path));
        }

        crate::http_client::read_json_text_capped(resp)
            .await
            .context("Failed to read NRK API response")
    }
}

impl Default for NrkProvider {
    fn default() -> Self {
        Self::new().expect("Failed to create NrkProvider")
    }
}

#[async_trait]
impl StreamProvider for NrkProvider {
    fn name(&self) -> &'static str {
        "nrk"
    }

    fn matches(&self, url: &str) -> bool {
        use crate::util::http_url_on_host;
        http_url_on_host(url, &["tv.nrk.no", "radio.nrk.no"]).is_some()
            || http_url_on_host(url, &["nrk.no", "www.nrk.no"])
                .is_some_and(|u| u.path() == "/tv" || u.path().starts_with("/tv/"))
    }

    async fn get_stream_info(&self, id: &str) -> Result<StreamInfo> {
        let program_id = Self::extract_program_id(id);

        // Fetch playback manifest
        let playback = self.fetch_playback_manifest(&program_id).await?;

        // Find the best playable asset
        let Some(playable) = playback.playable else {
            let metadata = match self
                .fetch_psapi_text(&format!("/playback/metadata/{program_id}"))
                .await
            {
                Ok(text) => text,
                Err(error) if is_cap_refusal(&error) => return Err(error),
                Err(_) => String::new(),
            };
            return Err(Self::no_playable_error(&metadata));
        };

        // Get HLS manifest URL
        let manifest_url = playable
            .assets
            .iter()
            .find(|a| a.format == "HLS")
            .map(|a| a.url.clone())
            .ok_or_else(|| anyhow!("No HLS manifest found"))?;

        // Try to get additional metadata
        let metadata = match self.fetch_program_metadata(&program_id).await {
            Ok(metadata) => Some(metadata),
            Err(error) if is_cap_refusal(&error) => return Err(error),
            Err(_) => None,
        };

        let title = metadata
            .as_ref()
            .map_or_else(|| program_id.clone(), |m| m.titles.title.clone());

        let description = metadata.as_ref().and_then(|m| m.titles.subtitle.clone());

        let duration = playable.duration.map(|d| {
            // Duration is in ISO 8601 format like "PT45M" or "PT1H30M"
            parse_iso8601_duration(&d).unwrap_or(0)
        });

        let thumbnail_url = metadata.as_ref().and_then(|m| {
            m.image.as_ref().and_then(|img| {
                img.web_images
                    .iter()
                    .find(|w| w.pixel_width >= 960)
                    .or(img.web_images.first())
                    .map(|w| w.image_url.clone())
            })
        });

        let is_live = playable.live.unwrap_or(false);

        Ok(StreamInfo {
            id: program_id,
            title,
            description,
            duration_seconds: duration,
            manifest_url,
            is_live,
            qualities: vec![],
            thumbnail_url,
        })
    }

    async fn list_series(&self, series_id: &str) -> Result<SeriesInfo> {
        let id = Self::extract_series_id(series_id);
        let text = self.fetch_series_text(&id).await?;
        let now = time::OffsetDateTime::now_utc();
        let mut series = series_from_json(&id, &text, now)?;
        if series.episodes.is_empty() {
            // A season-shaped series: one request per season.
            // ponytail: capped at MAX_SEASONS requests, so a series with more
            // seasons lists only the first ones.
            for link in season_links(&text).into_iter().take(MAX_SEASONS) {
                if !link.starts_with("/tv/catalog/") {
                    continue;
                }
                let body = self.fetch_psapi_text(&link).await?;
                series
                    .episodes
                    .extend(episodes_from_season_json(&body, now)?);
            }
            // Newest season and episode first.
            series
                .episodes
                .sort_by_key(|e| std::cmp::Reverse((e.season_number, e.episode_number)));
        }
        Ok(series)
    }
}

/// Parse ISO 8601 duration format (PT1H30M45S) to seconds
pub(super) fn parse_iso8601_duration(duration: &str) -> Option<u64> {
    let duration = duration.trim_start_matches("PT");
    let mut seconds: u64 = 0;
    let mut current_num = String::new();

    for c in duration.chars() {
        if c.is_ascii_digit() {
            current_num.push(c);
        } else {
            let num: u64 = current_num.parse().unwrap_or(0);
            current_num.clear();
            match c {
                'H' => seconds += num * 3600,
                'M' => seconds += num * 60,
                'S' => seconds += num,
                _ => {}
            }
        }
    }

    if seconds > 0 { Some(seconds) } else { None }
}

/// Whether `error` is the size-cap refusal. A lookup that may fail quietly
/// (extra metadata, a reason text) must not hide this one: the user needs to
/// hear that the answer was too large.
fn is_cap_refusal(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<crate::http_client::BodyTooLarge>()
            .is_some()
    })
}

/// Whether `segment` looks like an NRK programme id (`NNFA19121226`: four
/// capital letters, then letters or digits), as opposed to an episode number.
pub(crate) fn is_prf_id(segment: &str) -> bool {
    segment.len() >= 8
        && segment.bytes().all(|b| b.is_ascii_alphanumeric())
        && segment.bytes().take(4).all(|b| b.is_ascii_uppercase())
}

/// Relative `psapi` links of a series' seasons, in the order listed; seasons
/// marked as having no available episodes are left out.
fn season_links(series_json: &str) -> Vec<String> {
    serde_json::from_str::<serde_json::Value>(series_json)
        .ok()
        .and_then(|v| v.pointer("/_embedded/seasons")?.as_array().cloned())
        .into_iter()
        .flatten()
        .filter(|season| {
            season.get("hasAvailableEpisodes") != Some(&serde_json::Value::Bool(false))
        })
        .filter_map(|season| Some(season.pointer("/_links/self/href")?.as_str()?.to_string()))
        .collect()
}

/// One episode object; `None` when it has no playable id or title, or its
/// rights ended before `now`. A missing or null end date means no expiry.
fn episode_from_json(
    item: &serde_json::Value,
    season_number: Option<u32>,
    now: time::OffsetDateTime,
) -> Option<EpisodeInfo> {
    let text = |v: Option<&serde_json::Value>| v.and_then(|v| v.as_str()).map(str::to_string);
    let ended = text(item.pointer("/usageRights/to/date"))
        .and_then(|date| {
            time::OffsetDateTime::parse(&date, &time::format_description::well_known::Rfc3339).ok()
        })
        .is_some_and(|end| end < now);
    if ended {
        return None;
    }
    Some(EpisodeInfo {
        // The `prfId` is what the playback API takes (`id` is a catalogue
        // hash it cannot resolve), so a row without one is left out.
        id: text(item.get("prfId"))?,
        title: text(item.pointer("/titles/title"))?,
        episode_number: item
            .get("sequenceNumber")
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| u32::try_from(n).ok()),
        season_number,
        duration_seconds: item
            .get("durationInSeconds")
            .and_then(serde_json::Value::as_u64)
            .or_else(|| {
                item.get("duration")
                    .and_then(|d| d.as_str())
                    .and_then(parse_iso8601_duration)
            }),
        publish_date: text(item.get("releaseDateOnDemand")),
    })
}

/// Watchable episodes of one season response, tagged with its season number.
fn episodes_from_season_json(json: &str, now: time::OffsetDateTime) -> Result<Vec<EpisodeInfo>> {
    let value: serde_json::Value =
        serde_json::from_str(json).context("Failed to parse NRK season API response")?;
    let season = value
        .get("sequenceNumber")
        .and_then(serde_json::Value::as_u64)
        .and_then(|n| u32::try_from(n).ok());
    Ok(value
        .pointer("/_embedded/episodes")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| episode_from_json(item, season, now))
        .collect())
}

/// Series title and latest episodes from a `psapi` series response.
///
/// The series type (`news`, `standard`, …) names the key that holds the
/// series' own `titles`; the latest episodes are the `instalments`.
fn series_from_json(series_id: &str, json: &str, now: time::OffsetDateTime) -> Result<SeriesInfo> {
    let value: serde_json::Value =
        serde_json::from_str(json).context("Failed to parse NRK series API response")?;
    let text = |v: Option<&serde_json::Value>| v.and_then(|v| v.as_str()).map(str::to_string);

    let own_titles = value
        .get("seriesType")
        .and_then(serde_json::Value::as_str)
        .and_then(|kind| value.pointer(&format!("/{kind}/titles/title")));
    let title = text(own_titles)
        .or_else(|| text(value.pointer("/titles/title")))
        .unwrap_or_else(|| series_id.to_string());

    let episodes = value
        .pointer("/_embedded/instalments/_embedded/instalments")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| episode_from_json(item, None, now))
        .collect();

    Ok(SeriesInfo {
        id: series_id.to_string(),
        title,
        episodes,
    })
}

// Serde structures for NRK API responses

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NrkPlaybackResponse {
    playable: Option<NrkPlayable>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NrkPlayable {
    assets: Vec<NrkAsset>,
    duration: Option<String>,
    live: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NrkAsset {
    url: String,
    format: String,
    #[allow(dead_code)]
    mime_type: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NrkProgramMetadata {
    titles: NrkTitles,
    image: Option<NrkImage>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NrkTitles {
    title: String,
    subtitle: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NrkImage {
    web_images: Vec<NrkWebImage>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NrkWebImage {
    image_url: String,
    pixel_width: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A quiet-fallback lookup lets the cap refusal through, however much
    /// context is wrapped around it, and swallows any other failure.
    #[test]
    fn only_the_cap_refusal_is_not_swallowed() {
        let cap = anyhow::Error::new(crate::http_client::BodyTooLarge { cap: 10 })
            .context("Failed to read NRK API response");
        assert!(is_cap_refusal(&cap));
        assert!(!is_cap_refusal(&anyhow!("connection reset")));
    }

    /// Trimmed from NRK's real metadata answer for NNFA19121326 (2026-12-13):
    /// geo-blocked and not yet playable.
    const GEO_BLOCKED: &str = r#"{"id":"NNFA19121326","playability":"nonPlayable","availability":{"isGeoBlocked":true},"playable":null,"nonPlayable":{"reason":"blocked","endUserMessage":"Kommer i morgen kl. 18:59, men kun tilgjengelig innenfor EØS"}}"#;

    #[test]
    fn a_geo_blocked_programme_is_named_as_geo_blocked() {
        let msg = NrkProvider::no_playable_error(GEO_BLOCKED).to_string();
        assert!(msg.contains("NRK"), "{msg}");
        assert!(msg.contains("Norway/EEA"), "{msg}");
        assert!(!msg.contains("No playable content"), "{msg}");
    }

    #[test]
    fn other_reasons_are_passed_on_and_an_empty_answer_stays_generic() {
        let not_geo = r#"{"availability":{"isGeoBlocked":false},"playability":"nonPlayable","nonPlayable":{"endUserMessage":"Utløpt"}}"#;
        let msg = NrkProvider::no_playable_error(not_geo).to_string();
        assert!(msg.contains("Utløpt"), "{msg}");
        for empty in ["", "{}", "not json"] {
            let msg = NrkProvider::no_playable_error(empty).to_string();
            assert!(msg.contains("No playable content found"), "{msg}");
        }
    }

    #[test]
    fn test_extract_program_id() {
        assert_eq!(
            NrkProvider::extract_program_id("KMTE50001219"),
            "KMTE50001219"
        );
        assert_eq!(
            NrkProvider::extract_program_id("https://tv.nrk.no/program/KMTE50001219"),
            "KMTE50001219"
        );
        assert_eq!(
            NrkProvider::extract_program_id(
                "https://tv.nrk.no/serie/nytt-paa-nytt/sesong/59/episode/7?autoplay=false"
            ),
            "nytt-paa-nytt/s59/e7"
        );
        assert_eq!(
            NrkProvider::extract_program_id(
                "https://tv.nrk.no/serie/nytt-paa-nytt/sesong/59/episode"
            ),
            "episode"
        );
    }

    #[test]
    fn episode_url_with_a_programme_id_resolves_to_that_id() {
        assert_eq!(
            NrkProvider::extract_program_id(
                "https://tv.nrk.no/serie/dagsrevyen/sesong/2024/episode/NNFA19121226?autoplay=true"
            ),
            "NNFA19121226"
        );
        assert_eq!(
            NrkProvider::extract_program_id(
                "https://tv.nrk.no/serie/dagsrevyen/sesong/2024/episode/NNFA19121226"
            ),
            "NNFA19121226"
        );
    }

    #[test]
    fn test_extract_series_id() {
        assert_eq!(
            NrkProvider::extract_series_id("https://tv.nrk.no/serie/nytt-paa-nytt"),
            "nytt-paa-nytt"
        );
        assert_eq!(
            NrkProvider::extract_series_id("https://tv.nrk.no/serie/nytt-paa-nytt?autoplay=false"),
            "nytt-paa-nytt"
        );
        assert_eq!(
            NrkProvider::extract_series_id("https://radio.nrk.no/nytt-paa-nytt?autoplay=false"),
            "nytt-paa-nytt"
        );
    }

    #[test]
    fn test_parse_iso8601_duration() {
        assert_eq!(parse_iso8601_duration("PT1H"), Some(3600));
        assert_eq!(parse_iso8601_duration("PT30M"), Some(1800));
        assert_eq!(parse_iso8601_duration("PT1H30M"), Some(5400));
        assert_eq!(parse_iso8601_duration("PT45M30S"), Some(2730));
    }

    #[test]
    fn test_parse_iso8601_duration_seconds_only() {
        assert_eq!(parse_iso8601_duration("PT90S"), Some(90));
    }

    #[test]
    fn test_parse_iso8601_duration_full() {
        assert_eq!(parse_iso8601_duration("PT2H15M30S"), Some(8130));
    }

    #[test]
    fn test_parse_iso8601_duration_empty() {
        assert_eq!(parse_iso8601_duration("PT"), None);
        assert_eq!(parse_iso8601_duration("PT0S"), None);
    }

    fn now() -> time::OffsetDateTime {
        time::OffsetDateTime::parse(
            "2026-12-11T12:00:00+01:00",
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap()
    }

    #[test]
    fn news_series_lists_its_instalments() {
        let json = include_str!("../../../tests/fixtures/nordic/nrk-series-news.json");
        let series = series_from_json("dagsrevyen", json, now()).unwrap();
        assert_eq!(series.title, "Dagsrevyen");
        assert_eq!(series.episodes.len(), 5);
        let first = &series.episodes[0];
        // The playable id is the `prfId`, not the catalogue hash.
        assert_eq!(first.id, "NNFA19121226");
        assert_eq!(first.title, "12. desember");
        assert_eq!(first.duration_seconds, Some(2640));
        assert_eq!(
            first.publish_date.as_deref(),
            Some("2026-12-12T18:59:50+01:00")
        );
    }

    #[test]
    fn news_instalments_whose_rights_ended_are_dropped() {
        let json = r#"{"seriesType":"news","news":{"titles":{"title":"N"}},"_embedded":{"instalments":{"_embedded":{"instalments":[
            {"prfId":"A","titles":{"title":"gone"},"usageRights":{"to":{"date":"2020-01-01T00:00:00+01:00"}}},
            {"prfId":"B","titles":{"title":"here"},"usageRights":{"to":{"date":null}}}]}}}}"#;
        let series = series_from_json("n", json, now()).unwrap();
        let ids: Vec<&str> = series.episodes.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["B"]);
    }

    #[test]
    fn seasons_without_available_episodes_are_not_fetched() {
        let json = r#"{"_embedded":{"seasons":[
            {"hasAvailableEpisodes":false,"_links":{"self":{"href":"/tv/catalog/series/x/seasons/1"}}},
            {"hasAvailableEpisodes":true,"_links":{"self":{"href":"/tv/catalog/series/x/seasons/2"}}}]}}"#;
        assert_eq!(season_links(json), ["/tv/catalog/series/x/seasons/2"]);
    }

    #[test]
    fn sequential_series_links_its_seasons() {
        let json = include_str!("../../../tests/fixtures/nordic/nrk-series-sequential.json");
        assert_eq!(
            season_links(json),
            [
                "/tv/catalog/series/skam/seasons/1",
                "/tv/catalog/series/skam/seasons/2"
            ]
        );
        // The series' own title sits under its series type, and it has no
        // latest-episodes block.
        let series = series_from_json("skam", json, now()).unwrap();
        assert_eq!(series.title, "SKAM");
        assert!(series.episodes.is_empty());
    }

    #[test]
    fn season_lists_watchable_episodes_with_season_number() {
        let json = include_str!("../../../tests/fixtures/nordic/nrk-season-1.json");
        let episodes = episodes_from_season_json(json, now()).unwrap();
        // Episode 3 expired in 2020; episode 2 has no end date ("Alltid").
        let ids: Vec<&str> = episodes.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["MSUB19120116", "MSUB19120117"]);
        assert_eq!(episodes[0].title, "1. episode");
        assert_eq!(episodes[0].season_number, Some(1));
        assert_eq!(episodes[0].episode_number, Some(1));
        assert_eq!(episodes[0].duration_seconds, Some(1169));
    }

    #[test]
    fn test_matches() {
        let provider = NrkProvider::default();
        assert!(provider.matches("https://tv.nrk.no/program/KMTE50001219"));
        assert!(provider.matches("https://nrk.no/tv/program/KMTE50001219"));
        assert!(provider.matches("https://radio.nrk.no/program/ABC123"));
        assert!(!provider.matches("https://example.com"));
        assert!(!provider.matches("https://evil.example/tv.nrk.no/program/X"));
        assert!(!provider.matches("https://evil.example/nrk.no/tv/program/X"));
        assert!(!provider.matches("https://notnrk.no/tv/program/X"));
        assert!(!provider.matches("https://nrk.no/nyheter/tv"));
    }
}
