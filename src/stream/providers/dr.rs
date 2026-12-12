//! DR (Danish) streaming provider

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use reqwest::Client;
use serde::Deserialize;

use super::common::last_path_segment_without_query;
use crate::stream::provider::{Access, EpisodeInfo, SeriesInfo, StreamInfo, StreamProvider};

const DR_MU_API_BASE: &str = "https://www.dr.dk/mu-online/api/1.4";
const DR_TOKEN_API: &str = "https://www.dr.dk/mu-online/api/1.4/bar";
/// The page API `dr.dk/drtv` itself calls; answers without login or token.
const DR_PAGE_API: &str = "https://prod95-cdn.dr-massive.com/api/page";

pub struct DrProvider {
    client: Client,
}

impl DrProvider {
    pub fn new() -> Result<Self> {
        let client = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
            .user_agent("nab/1.0")
            .build()?;
        Ok(Self { client })
    }

    /// Extract program URN from URL or return as-is if already an ID
    /// URLs: <https://www.dr.dk/drtv/episode/gintberg-til-gaes_363891>
    /// URLs: <https://www.dr.dk/drtv/se/gintberg-til-gaes_363891>
    fn extract_program_id(url_or_id: &str) -> String {
        if url_or_id.starts_with("http") {
            // Extract the ID with underscore (slug_id format)
            // Return the full slug_id for MU API lookup
            last_path_segment_without_query(url_or_id)
                .unwrap_or(url_or_id)
                .to_string()
        } else {
            url_or_id.to_string()
        }
    }

    /// Get the numeric ID from a `slug_id` format
    fn get_numeric_id(slug_id: &str) -> String {
        // Format: title-slug_12345
        if let Some(pos) = slug_id.rfind('_') {
            slug_id[pos + 1..].to_string()
        } else {
            slug_id.to_string()
        }
    }

    async fn fetch_program_card(&self, product_number: &str) -> Result<DrProgramCard> {
        let url = format!("{DR_MU_API_BASE}/programcard/{product_number}");

        let resp = self
            .client
            .get(&url)
            .header("Accept", "application/json")
            .send()
            .await
            .with_context(|| format!("DR MU API request failed for {product_number}"))?;

        if !resp.status().is_success() {
            return Err(anyhow!(
                "DR MU API error: {} for program {}",
                resp.status(),
                product_number
            ));
        }

        resp.json()
            .await
            .context("Failed to parse DR program card response")
    }

    /// Page-API path for a programme URL (`/drtv/serie/x_1` → `/serie/x_1`,
    /// `/drtv/se/x_1` → `/episode/x_1`; the older `/tv/...` prefix is read the
    /// same way; `/drtv/x_1` and a bare `x_1` are read as series). Errors for
    /// URLs that name no programme (home, category pages).
    pub(crate) fn page_path(url_or_id: &str) -> Result<String> {
        let path = if url_or_id.starts_with("http") {
            let url = url::Url::parse(url_or_id).context("not a DR URL")?;
            let full = url.path().trim_end_matches('/');
            ["/drtv", "/tv"]
                .iter()
                .find_map(|p| {
                    full.strip_prefix(p)
                        .filter(|r| r.is_empty() || r.starts_with('/'))
                })
                .unwrap_or_default()
                .to_string()
        } else {
            format!("/serie/{url_or_id}")
        };
        let last = path.rsplit('/').next().unwrap_or_default();
        if (!last.contains('_') && !last.bytes().all(|b| b.is_ascii_digit())) || last.is_empty() {
            return Err(anyhow!("DR URL has no programme path: {url_or_id}"));
        }
        if let Some(rest) = path.strip_prefix("/se/") {
            Ok(format!("/episode/{rest}"))
        } else if ["/serie/", "/episode/", "/program/"]
            .iter()
            .any(|k| path.starts_with(k))
        {
            Ok(path)
        } else if path.matches('/').count() == 1 {
            // The flat `/drtv/<slug_id>` form is a series.
            Ok(format!("/serie/{last}"))
        } else {
            Err(anyhow!("DR URL is not a programme page: {url_or_id}"))
        }
    }

    /// Title, episodes and geo restriction of a DR TV page, from the page API
    /// the site itself uses. No login or token is needed. Metadata only.
    pub(crate) async fn page(&self, url_or_id: &str) -> Result<DrPage> {
        let path = Self::page_path(url_or_id)?;
        let api = url::Url::parse_with_params(
            DR_PAGE_API,
            [
                ("path", path.as_str()),
                ("device", "web_browser"),
                ("item_detail_expand", "all"),
                ("lang", "da"),
            ],
        )?;
        let resp = self
            .client
            .get(api)
            .header("Accept", "application/json")
            .send()
            .await
            .with_context(|| format!("DR page API request failed for {path}"))?;
        if !resp.status().is_success() {
            return Err(anyhow!("DR page API error: {} for {path}", resp.status()));
        }
        Self::page_from_json(&resp.text().await.context("Failed to read DR page API")?)
    }

    pub(crate) fn page_from_json(json: &str) -> Result<DrPage> {
        let value: serde_json::Value =
            serde_json::from_str(json).context("Failed to parse DR page API response")?;
        let item = value
            .pointer("/entries/0/item")
            .ok_or_else(|| anyhow!("DR page API response has no item"))?;
        let flag = item.pointer("/customFields/IsGeoRestricted");
        let restricted = flag.and_then(|f| {
            f.as_bool()
                .or_else(|| match f.as_str()?.to_ascii_lowercase().as_str() {
                    "true" => Some(true),
                    "false" => Some(false),
                    _ => None,
                })
        });
        let raw_from = item
            .pointer("/customFields/AvailableFrom")
            .and_then(serde_json::Value::as_str);
        let from = raw_from.and_then(|d| {
            time::OffsetDateTime::parse(d, &time::format_description::well_known::Rfc3339).ok()
        });
        let access = match restricted {
            Some(true) => Access::GeoBlocked {
                country: "Denmark",
                source: "DR marked it IsGeoRestricted",
            },
            Some(false) if raw_from.is_some() && from.is_none() => {
                Access::Unknown("DR AvailableFrom is not a date".to_string())
            }
            Some(false) if from.is_some_and(|f| f > time::OffsetDateTime::now_utc()) => {
                Access::NotPlayable("DR AvailableFrom is in the future".to_string())
            }
            Some(false) => Access::Streamable,
            None => Access::Unknown("DR page has no usable IsGeoRestricted flag".to_string()),
        };
        // The series id is the `slug_id` the page path ends in, so it can be
        // handed back to `list_series`. A show page's first item can be its
        // latest season (live: type `season`), so the show id is the numeric
        // end of that slug, not the item's own id.
        let path = text(&value, "path").unwrap_or_default();
        let slug = path
            .rsplit('/')
            .next()
            .unwrap_or_else(|| text(item, "id").unwrap_or_default());
        let is_show_page = path.starts_with("/serie/");
        let show_id = if is_show_page {
            slug.rsplit('_').next().unwrap_or(slug)
        } else {
            text(item, "id").unwrap_or_default()
        };
        let mut episodes = Vec::new();
        collect_episodes(&value, show_id, &mut episodes);
        episodes.sort_by_key(|e| (e.season_number, e.episode_number));
        let series = (is_show_page || text(item, "type") == Some("show")).then(|| SeriesInfo {
            id: slug.to_string(),
            title: text(item, "title").unwrap_or_default().to_string(),
            episodes,
        });
        Ok(DrPage {
            title: text(item, "title").map(str::to_string),
            series,
            access,
        })
    }

    async fn fetch_manifest(&self, program_id: &str) -> Result<DrManifestResponse> {
        // First get an anonymous token (best-effort, not required)
        let token_resp = self
            .client
            .get(DR_TOKEN_API)
            .send()
            .await
            .context("DR token API request failed")?;

        let _token: Option<String> = if token_resp.status().is_success() {
            token_resp.json().await.ok()
        } else {
            None
        };

        // Fetch the manifest
        let url = format!("{DR_MU_API_BASE}/programcard/{program_id}/manifest");

        let resp = self
            .client
            .get(&url)
            .header("Accept", "application/json")
            .send()
            .await
            .with_context(|| format!("DR manifest API request failed for {program_id}"))?;

        if !resp.status().is_success() {
            return Err(anyhow!(
                "DR Manifest API error: {} for program {}",
                resp.status(),
                program_id
            ));
        }

        resp.json()
            .await
            .context("Failed to parse DR manifest response")
    }
}

impl Default for DrProvider {
    fn default() -> Self {
        Self::new().expect("Failed to create DrProvider")
    }
}

#[async_trait]
impl StreamProvider for DrProvider {
    fn name(&self) -> &'static str {
        "dr"
    }

    fn matches(&self, url: &str) -> bool {
        crate::util::http_url_on_host(url, &["dr.dk", "www.dr.dk"]).is_some_and(|u| {
            let path = u.path();
            path.starts_with("/drtv") || path.starts_with("/tv")
        })
    }

    async fn get_stream_info(&self, id: &str) -> Result<StreamInfo> {
        let slug_id = Self::extract_program_id(id);
        let product_number = Self::get_numeric_id(&slug_id);

        // Fetch program card for metadata
        let program = self.fetch_program_card(&product_number).await?;

        // Fetch manifest for streaming URL
        let manifest = self.fetch_manifest(&product_number).await?;

        // Find HLS manifest URL
        let manifest_url = manifest
            .links
            .iter()
            .find(|l| l.target == "HLS")
            .map(|l| l.uri.clone())
            .ok_or_else(|| anyhow!("No HLS manifest found"))?;

        let duration = program
            .primary_asset
            .as_ref()
            .and_then(|a| a.duration_in_milliseconds)
            .map(|ms| ms / 1000);

        let thumbnail_url = program.primary_image_uri.map(|uri| {
            // DR image URLs need resolution suffix
            format!("{}/{}x{}", uri, 960, 540)
        });

        let is_live = program
            .primary_asset
            .as_ref()
            .is_some_and(|a| a.kind == "VideoLive");

        Ok(StreamInfo {
            id: product_number,
            title: program.title,
            description: program.description,
            duration_seconds: duration,
            manifest_url,
            is_live,
            qualities: vec![],
            thumbnail_url,
        })
    }

    async fn list_series(&self, series_id: &str) -> Result<SeriesInfo> {
        self.page(series_id)
            .await?
            .series
            .ok_or_else(|| anyhow!("DR page {series_id} is not a series"))
    }
}

// Serde structures for DR API responses

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DrProgramCard {
    #[allow(dead_code)]
    product_number: String,
    title: String,
    description: Option<String>,
    primary_asset: Option<DrAsset>,
    primary_image_uri: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DrAsset {
    #[allow(dead_code)]
    kind: String,
    duration_in_milliseconds: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DrManifestResponse {
    links: Vec<DrLink>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DrLink {
    uri: String,
    target: String,
}

/// Metadata of a DR TV page: its episode list (show pages only) and whether
/// DR limits it to Denmark.
pub(crate) struct DrPage {
    /// The page's own title (show or episode), for pages whose HTML has none.
    pub(crate) title: Option<String>,
    pub(crate) series: Option<SeriesInfo>,
    pub(crate) access: Access,
}

fn text<'a>(item: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    item.get(key)?.as_str()
}

fn number(item: &serde_json::Value, key: &str) -> Option<u64> {
    item.get(key)?.as_u64()
}

/// Every `episode` object of show `show_id` below `value`, once each. Related
/// and recommended lists on the page carry other shows' episodes; their
/// `showId` tells them apart.
fn collect_episodes(value: &serde_json::Value, show_id: &str, out: &mut Vec<EpisodeInfo>) {
    match value {
        serde_json::Value::Object(map) => {
            if text(value, "type") == Some("episode")
                && text(value, "showId") == Some(show_id)
                && let (Some(id), Some(title)) = (text(value, "id"), text(value, "title"))
                && !out.iter().any(|e| e.id == id)
            {
                out.push(EpisodeInfo {
                    id: id.to_string(),
                    title: title.to_string(),
                    episode_number: number(value, "episodeNumber")
                        .and_then(|n| u32::try_from(n).ok()),
                    season_number: number(value, "seasonNumber")
                        .and_then(|n| u32::try_from(n).ok()),
                    duration_seconds: number(value, "duration"),
                    publish_date: value
                        .pointer("/customFields/AvailableFrom")
                        .and_then(serde_json::Value::as_str)
                        .and_then(|d| d.get(..10))
                        .map(str::to_string),
                });
            }
            for v in map.values() {
                collect_episodes(v, show_id, out);
            }
        }
        serde_json::Value::Array(items) => {
            for v in items {
                collect_episodes(v, show_id, out);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_program_id() {
        assert_eq!(DrProvider::extract_program_id("363891"), "363891");
        assert_eq!(
            DrProvider::extract_program_id(
                "https://www.dr.dk/drtv/episode/gintberg-til-gaes_363891"
            ),
            "gintberg-til-gaes_363891"
        );
        assert_eq!(
            DrProvider::extract_program_id("https://www.dr.dk/drtv/se/gintberg-til-gaes_363891"),
            "gintberg-til-gaes_363891"
        );
    }

    #[test]
    fn test_get_numeric_id() {
        assert_eq!(
            DrProvider::get_numeric_id("gintberg-til-gaes_363891"),
            "363891"
        );
        assert_eq!(DrProvider::get_numeric_id("363891"), "363891");
    }

    #[test]
    fn test_matches() {
        let provider = DrProvider::default();
        assert!(provider.matches("https://www.dr.dk/drtv/episode/test_123"));
        assert!(provider.matches("https://dr.dk/tv/live"));
        assert!(!provider.matches("https://example.com"));
        assert!(!provider.matches("https://evil.example/dr.dk/drtv/episode/x_1"));
        assert!(!provider.matches("https://handr.dk/tv/live"));
    }
}
