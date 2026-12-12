//! DR (Danish) streaming provider

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use reqwest::Client;

use crate::stream::provider::{Access, EpisodeInfo, SeriesInfo, StreamInfo, StreamProvider};

/// The page API `dr.dk/drtv` itself calls; answers without login or token.
/// (The older `prod95-cdn.dr-massive.com` host answers 404 since late 2026.)
const DR_PAGE_API: &str = "https://api.drtv-platform.dr.dk/api/page";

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
        // The page API puts the item at the top level (current host) or under
        // the first entry (the older host's shape).
        let item = value
            .pointer("/item")
            .or_else(|| value.pointer("/entries/0/item"))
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
            item_id: text(item, "id").map(str::to_string),
            description: text(item, "description").map(str::to_string),
            duration_seconds: number(item, "duration"),
        })
    }

    /// The anonymous stream request for item `item_id`, shaped like the DRTV
    /// web player's own call. `geoLocation` is `dk`: the API takes only
    /// dk, eu or abroad, and DR serves most programmes in Denmark only.
    fn videos_url(item_id: &str) -> Result<url::Url> {
        let mut url = url::Url::parse(DR_PAGE_API)?;
        url.path_segments_mut()
            .map_err(|()| anyhow!("DR API URL cannot take a path"))?
            .pop()
            .extend(["items", item_id, "videos"]);
        url.query_pairs_mut()
            .append_pair("delivery", "stream")
            .append_pair("device", "web_browser")
            .append_pair("resolution", "HD-1080")
            .append_pair("sub", "Anonymous2")
            .append_pair("geoLocation", "dk")
            .append_pair("lang", "da");
        Ok(url)
    }

    /// The HLS stream URL to play from the `/items/<id>/videos` answer: the
    /// first clear (no DRM) standard-video HLS stream.
    fn stream_url_from_json(json: &str) -> Result<String> {
        let entries: serde_json::Value =
            serde_json::from_str(json).context("Failed to parse DR stream answer")?;
        entries
            .as_array()
            .into_iter()
            .flatten()
            .find(|e| {
                text(e, "accessService") == Some("StandardVideo")
                    && text(e, "deliveryType") == Some("Stream")
                    && text(e, "format") == Some("HLS")
                    && text(e, "drm").is_none_or(|d| d.eq_ignore_ascii_case("none"))
            })
            .and_then(|e| text(e, "url"))
            .map(str::to_string)
            .ok_or_else(|| anyhow!("DR listed no clear HLS stream for this programme"))
    }

    /// The named error for a refused stream request. DR answers 404 "Cannot
    /// find the free offer" when the programme is not offered to this network.
    fn is_item_id(_s: &str) -> bool {
        false
    }

    fn videos_error(status: u16, body: &str) -> anyhow::Error {
        if status == 404 {
            anyhow!(
                "DR has no stream for this programme here (DR answered 404: {}). This is likely a geo restriction: DR serves most programmes in Denmark only.",
                body.trim().trim_matches('"')
            )
        } else {
            anyhow!("DR stream request failed: HTTP {status}")
        }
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

    /// Experimental (owner decision 2026-12-12): the stream call is the DRTV
    /// web player's anonymous one, built from its bundle; it is untested by
    /// the maintainers outside Denmark, where it answered 404 "Cannot find the
    /// free offer". The title and length come from the page API.
    async fn get_stream_info(&self, id: &str) -> Result<StreamInfo> {
        let page = self.page(id).await?;
        let item_id = page
            .item_id
            .ok_or_else(|| anyhow!("DR page {id} has no programme id"))?;
        let resp = self
            .client
            .get(Self::videos_url(&item_id)?)
            .header("Accept", "application/json")
            .send()
            .await
            .context("DR stream request failed")?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .context("Failed to read DR stream answer")?;
        if !status.is_success() {
            return Err(Self::videos_error(status.as_u16(), &body));
        }
        Ok(StreamInfo {
            id: item_id,
            title: page.title.unwrap_or_default(),
            description: page.description,
            duration_seconds: page.duration_seconds,
            manifest_url: Self::stream_url_from_json(&body)?,
            is_live: false,
            qualities: vec![],
            thumbnail_url: None,
        })
    }

    async fn list_series(&self, series_id: &str) -> Result<SeriesInfo> {
        self.page(series_id)
            .await?
            .series
            .ok_or_else(|| anyhow!("DR page {series_id} is not a series"))
    }
}

/// Metadata of a DR TV page: its episode list (show pages only) and whether
/// DR limits it to Denmark.
pub(crate) struct DrPage {
    /// The page's own title (show or episode), for pages whose HTML has none.
    pub(crate) title: Option<String>,
    pub(crate) series: Option<SeriesInfo>,
    pub(crate) access: Access,
    /// The programme's own id, for the stream request.
    pub(crate) item_id: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) duration_seconds: Option<u64>,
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

    /// SYNTHETIC: built from the field names in the DRTV player bundle
    /// (`accessService`, `deliveryType`, `url`, `drm`, `format`), not recorded
    /// from a real answer; no stream could be fetched from outside Denmark.
    const VIDEOS_SYNTHETIC: &str = r#"[
        {"name":"AD","accessService":"AudioDescription","deliveryType":"Stream","url":"https://cdn.example/ad/master.m3u8","drm":"None","format":"HLS"},
        {"name":"dl","accessService":"StandardVideo","deliveryType":"Download","url":"https://cdn.example/dl.mp4","drm":"None","format":"MP4"},
        {"name":"drm","accessService":"StandardVideo","deliveryType":"Stream","url":"https://cdn.example/drm/master.mpd","drm":"Widevine","format":"DASH"},
        {"name":"std","accessService":"StandardVideo","deliveryType":"Stream","url":"https://cdn.example/std/master.m3u8","drm":"None","format":"HLS"}
    ]"#;

    #[test]
    fn stream_request_has_the_anonymous_player_shape() {
        let url = DrProvider::videos_url("8b1ddd83-c098-4d75-859e-3cdcb91df6e9").unwrap();
        assert_eq!(url.host_str(), Some("api.drtv-platform.dr.dk"));
        assert_eq!(
            url.path(),
            "/api/items/8b1ddd83-c098-4d75-859e-3cdcb91df6e9/videos"
        );
        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        for (k, v) in [
            ("delivery", "stream"),
            ("device", "web_browser"),
            ("resolution", "HD-1080"),
            ("sub", "Anonymous2"),
            ("geoLocation", "dk"),
        ] {
            assert_eq!(query.get(k).map(AsRef::as_ref), Some(v), "{k}");
        }
    }

    #[test]
    fn stream_entry_is_the_clear_standard_hls_stream() {
        assert_eq!(
            DrProvider::stream_url_from_json(VIDEOS_SYNTHETIC).unwrap(),
            "https://cdn.example/std/master.m3u8"
        );
    }

    #[test]
    fn no_clear_hls_entry_is_an_error_naming_dr() {
        let only_drm = r#"[{"accessService":"StandardVideo","deliveryType":"Stream","url":"https://cdn.example/x.mpd","drm":"Widevine","format":"DASH"}]"#;
        for json in [only_drm, "[]"] {
            let msg = format!("{:#}", DrProvider::stream_url_from_json(json).unwrap_err());
            assert!(msg.contains("DR"), "{msg}");
        }
    }

    #[test]
    fn a_missing_free_offer_is_reported_as_a_likely_geo_restriction() {
        let msg = DrProvider::videos_error(404, "\"Cannot find the free offer.\"").to_string();
        assert!(msg.contains("DR"), "{msg}");
        assert!(msg.contains("Denmark"), "{msg}");
        assert!(msg.contains("Cannot find the free offer"), "{msg}");
        let other = DrProvider::videos_error(500, "boom").to_string();
        assert!(
            other.contains("500") && !other.contains("Denmark"),
            "{other}"
        );
    }

    #[test]
    fn other_404s_are_not_called_geo_and_never_echo_the_body() {
        let msg = DrProvider::videos_error(404, "<html>secret-token-123</html>").to_string();
        assert!(msg.contains("404"), "{msg}");
        assert!(!msg.contains("Denmark"), "{msg}");
        assert!(!msg.contains("secret-token-123"), "{msg}");
        let geo =
            DrProvider::videos_error(404, "\"Cannot find the free offer.\" secret-9").to_string();
        assert!(!geo.contains("secret-9"), "{geo}");
    }

    #[test]
    fn protected_or_unusable_hls_entries_are_skipped() {
        let json = r#"[
            {"accessService":"StandardVideo","deliveryType":"Stream","format":"HLS","url":"https://cdn.example/obj.m3u8","drm":{"type":"Widevine"}},
            {"accessService":"StandardVideo","deliveryType":"Stream","format":"HLS","url":"https://cdn.example/num.m3u8","drm":1},
            {"accessService":"StandardVideo","deliveryType":"Stream","format":"HLS","url":"https://cdn.example/fp.m3u8","drm":"FairPlay"},
            {"accessService":"StandardVideo","deliveryType":"Stream","format":"HLS","url":"","drm":"None"},
            {"accessService":"StandardVideo","deliveryType":"Stream","format":"HLS","url":"ftp://cdn.example/x.m3u8","drm":null},
            {"accessService":"StandardVideo","deliveryType":"Stream","format":"HLS","url":"https://cdn.example/clear.m3u8"}
        ]"#;
        assert_eq!(
            DrProvider::stream_url_from_json(json).unwrap(),
            "https://cdn.example/clear.m3u8"
        );
    }

    #[test]
    fn canonical_item_ids_are_recognised() {
        assert!(DrProvider::is_item_id(
            "8b1ddd83-c098-4d75-859e-3cdcb91df6e9"
        ));
        for no in [
            "babylon-berlin_620935",
            "8b1ddd83c0984d75859e3cdcb91df6e9",
            "8b1ddd83-c098-4d75-859e-3cdcb91df6eZ",
            "",
        ] {
            assert!(!DrProvider::is_item_id(no), "{no}");
        }
    }

    #[test]
    fn a_null_top_level_item_falls_back_to_the_legacy_entry_item() {
        let json = r#"{"item":null,"entries":[{"item":{"id":"legacy","type":"episode","title":"L","customFields":{"IsGeoRestricted":"False"}}}]}"#;
        let page = DrProvider::page_from_json(json).unwrap();
        assert_eq!(page.item_id.as_deref(), Some("legacy"));
    }

    #[test]
    fn page_gives_the_programme_id_description_and_duration() {
        let json = r#"{"path":"/episode/x_1","item":{"id":"ep-1","type":"episode","title":"T","description":"D","duration":2459,"customFields":{"IsGeoRestricted":"False","AvailableFrom":"2020-01-01T00:00:00.0000000+00:00"}},"entries":[{"id":"e","type":"list","title":"l"}]}"#;
        let page = DrProvider::page_from_json(json).unwrap();
        assert_eq!(page.item_id.as_deref(), Some("ep-1"));
        assert_eq!(page.title.as_deref(), Some("T"));
        assert_eq!(page.description.as_deref(), Some("D"));
        assert_eq!(page.duration_seconds, Some(2459));
    }

    /// Shape of a real page-API series answer (trimmed from
    /// api.drtv-platform.dr.dk, 2026-12-12): the item is the season, episodes
    /// carry the show's UUID as `showId` and no season number of their own.
    #[test]
    fn series_page_lists_episodes_by_the_shows_uuid() {
        let json = r#"{"path":"/serie/babylon-berlin_620931","item":{"id":"747004fa","type":"season","title":"Babylon Berlin","showId":"be29d972","seasonId":"747004fa","seasonNumber":5,"customFields":{"IsGeoRestricted":"True"}},"entries":[{"id":"l","type":"list","items":[{"id":"ep1","type":"episode","title":"Babylon Berlin","showId":"be29d972","seasonId":"747004fa","episodeNumber":1,"duration":2459,"customFields":{"AvailableFrom":"2026-11-27T05:00:00.0000000+00:00"}},{"id":"other","type":"episode","title":"X","showId":"zzz","episodeNumber":1}]}]}"#;
        let series = DrProvider::page_from_json(json).unwrap().series.unwrap();
        assert_eq!(series.id, "babylon-berlin_620931");
        assert_eq!(series.episodes.len(), 1);
        let ep = &series.episodes[0];
        assert_eq!(ep.id, "ep1");
        assert_eq!(ep.season_number, Some(5));
        assert_eq!(ep.episode_number, Some(1));
        assert_eq!(ep.duration_seconds, Some(2459));
        assert_eq!(ep.publish_date.as_deref(), Some("2026-11-27"));
    }

    #[test]
    fn page_api_is_on_the_live_host() {
        assert!(DR_PAGE_API.starts_with("https://api.drtv-platform.dr.dk/api/"));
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
