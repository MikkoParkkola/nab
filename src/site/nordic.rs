// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Nordic public-broadcaster pages: Yle Areena, SVT Play and NRK TV.
//!
//! These sites are JavaScript shells, so the generic HTML path reports thin
//! output. Their page heads still carry the programme title, description and
//! image (Open Graph tags), and the existing stream providers list episodes.
//! This reader joins the two for `fetch`; it never touches a stream manifest.

use std::fmt::Write as _;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use scraper::{Html, Selector};

use super::{SiteContent, SiteMetadata, SiteProvider};
use crate::http_client::AcceleratedClient;
use crate::stream::provider::{Access, SeriesInfo, StreamProvider};
use crate::stream::providers::nrk::is_prf_id;
use crate::stream::providers::{DrProvider, NrkProvider, SvtProvider, YleProvider};
use crate::util::http_url_on_host;
use crate::{SafeFetchConfig, SafeRequestOptions};

/// Episodes listed per page; the rest are summarised as a count.
const MAX_EPISODES: usize = 20;

/// Markdown header row and separator of the episode table.
const EPISODE_TABLE_HEAD: &str = "| Season | Episode | Title | Length | Published |
|---|---|---|---|---|
";

/// Which broadcaster a URL belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Service {
    Yle,
    Svt,
    Nrk,
    Dr,
}

/// Reader for Yle Areena, SVT Play and NRK TV pages.
pub(crate) struct NordicTvProvider;

impl Service {
    fn platform(self) -> &'static str {
        match self {
            Self::Yle => "Yle Areena",
            Self::Svt => "SVT Play",
            Self::Nrk => "NRK TV",
            Self::Dr => "DR TV",
        }
    }

    /// Prefix the site puts before `og:title` (DR: "DRTV - Show").
    fn title_prefix(self) -> &'static str {
        match self {
            Self::Dr => "DRTV - ",
            Self::Yle | Self::Svt | Self::Nrk => "",
        }
    }

    /// Suffix the site appends to `og:title`.
    fn title_suffix(self) -> &'static str {
        match self {
            Self::Yle => " | Yle Areena",
            Self::Svt => " | SVT Play",
            Self::Nrk => " - NRK TV",
            Self::Dr => " | DRTV",
        }
    }
}

fn service_for(url: &str) -> Option<Service> {
    if http_url_on_host(url, &["areena.yle.fi", "arenan.yle.fi"]).is_some() {
        Some(Service::Yle)
    } else if http_url_on_host(url, &["svtplay.se", "www.svtplay.se"]).is_some() {
        Some(Service::Svt)
    } else if http_url_on_host(url, &["tv.nrk.no"]).is_some() {
        Some(Service::Nrk)
    } else if http_url_on_host(url, &["dr.dk", "www.dr.dk"])
        .is_some_and(|u| u.path() == "/drtv" || u.path().starts_with("/drtv/"))
    {
        Some(Service::Dr)
    } else {
        None
    }
}

/// Content of a `<meta property=…>` tag.
fn og(doc: &Html, property: &str) -> Option<String> {
    let selector = Selector::parse(&format!("meta[property=\"{property}\"]")).ok()?;
    let text = doc
        .select(&selector)
        .next()?
        .value()
        .attr("content")?
        .trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn page_title(doc: &Html) -> Option<String> {
    let selector = Selector::parse("title").ok()?;
    let text = doc.select(&selector).next()?.text().collect::<String>();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn minutes(seconds: u64) -> String {
    format!("{} min", seconds.div_ceil(60))
}

/// Text for one markdown table cell: line breaks become spaces, `|` is escaped.
fn table_text(text: &str) -> String {
    text.replace(['\n', '\r'], " ").replace('|', "\\|")
}

/// Build the markdown for one page from its HTML head, an optional playback
/// answer and an optional episode list. `api_title` is used when the head has
/// no title.
pub(crate) fn render_with(
    service: Service,
    url: &str,
    html: &str,
    availability: Option<Access>,
    series: Option<&SeriesInfo>,
    api_title: Option<&str>,
) -> Result<SiteContent> {
    let doc = Html::parse_document(html);
    let Some(raw_title) = og(&doc, "og:title")
        .or_else(|| page_title(&doc))
        .or_else(|| api_title.filter(|t| !t.is_empty()).map(str::to_string))
        .or_else(|| series.map(|s| s.title.clone()).filter(|t| !t.is_empty()))
    else {
        bail!("{} page has no title in its head", service.platform());
    };
    let title = raw_title
        .strip_suffix(service.title_suffix())
        .unwrap_or(&raw_title);
    let title = title.strip_prefix(service.title_prefix()).unwrap_or(title);
    let title = title.to_string();
    let description = og(&doc, "og:description");
    let image = og(&doc, "og:image");

    let mut md = format!("# {title}\n\n");
    if let Some(description) = &description {
        let _ = write!(md, "{description}\n\n");
    }
    let _ = writeln!(md, "- Service: {}", service.platform());
    match availability {
        Some(Access::GeoBlocked { country, source }) => {
            let _ = writeln!(
                md,
                "- Availability: not streamable outside {country} ({source})"
            );
        }
        Some(Access::Expired { source }) => {
            let _ = writeln!(md, "- Availability: expired ({source})");
        }
        Some(Access::Streamable) => md.push_str("- Availability: streamable\n"),
        Some(Access::NotPlayable(reason)) => {
            let _ = writeln!(md, "- Availability: not playable now ({reason})");
        }
        Some(Access::Unknown(reason)) => {
            let _ = writeln!(md, "- Availability: unknown ({reason})");
        }
        None => {}
    }
    if let Some(image) = &image {
        let _ = writeln!(md, "- Image: {image}");
    }

    let mut media_urls: Vec<String> = image.into_iter().collect();
    if let Some(series) = series.filter(|s| !s.episodes.is_empty()) {
        let total = series.episodes.len();
        let _ = write!(md, "\n## Episodes ({total})\n\n{EPISODE_TABLE_HEAD}");
        for ep in series.episodes.iter().take(MAX_EPISODES) {
            let cell = |n: Option<u32>| n.map_or_else(String::new, |n| n.to_string());
            let _ = writeln!(
                md,
                "| {} | {} | {} | {} | {} |",
                cell(ep.season_number),
                cell(ep.episode_number),
                table_text(&ep.title),
                ep.duration_seconds.map_or_else(String::new, minutes),
                table_text(ep.publish_date.as_deref().unwrap_or(""))
            );
        }
        if total > MAX_EPISODES {
            let _ = writeln!(md, "\nShowing {MAX_EPISODES} of {total} episodes.");
        }
    }
    media_urls.dedup();

    Ok(SiteContent {
        markdown: md,
        metadata: SiteMetadata {
            author: None,
            title: Some(title),
            published: None,
            platform: service.platform().to_string(),
            canonical_url: url.to_string(),
            media_urls,
            engagement: None,
        },
    })
}

async fn fetch_html(client: &AcceleratedClient, url: &str) -> Result<String> {
    let response = client
        .request_safe(
            url,
            SafeRequestOptions {
                config: SafeFetchConfig::default(),
                ..SafeRequestOptions::default()
            },
        )
        .await
        .with_context(|| format!("failed to fetch '{url}'"))?;
    Ok(String::from_utf8_lossy(&response.body).into_owned())
}

/// Yle's playability answer for `url`.
async fn yle_access(url: &str) -> Access {
    match YleProvider::new() {
        Ok(p) => p.availability(url).await.map(Access::from),
        Err(e) => Err(e),
    }
    .unwrap_or_else(|e| Access::Unknown(format!("metadata request failed: {e:#}")))
}

/// What the service's metadata API said about one page.
#[derive(Default)]
struct Meta {
    access: Option<Access>,
    series: Option<SeriesInfo>,
    /// The page's own title, for heads that have none.
    title: Option<String>,
    /// Why the episode list is missing, when its call failed.
    episode_error: Option<String>,
}

/// Which metadata calls a page gets, from its service and URL path alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lookup {
    /// DR page API: title, episodes, availability.
    DrPage,
    /// SVT video API availability.
    SvtVideo,
    /// NRK playback metadata availability.
    NrkProgramme,
    /// Yle preview availability and episode list.
    YleProgramme,
    /// Episode list only (SVT `/<slug>`, NRK `/serie/<id>`).
    SeriesList,
    /// No per-page call: home and category pages.
    Nothing,
}

fn lookup(service: Service, url: &str) -> Lookup {
    let Ok(parsed) = url::Url::parse(url) else {
        return Lookup::Nothing;
    };
    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|s| s.filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    match (service, segments.as_slice()) {
        (Service::Dr, _) if DrProvider::page_path(url).is_ok() => Lookup::DrPage,
        (Service::Svt, ["video", _, ..]) => Lookup::SvtVideo,
        (Service::Svt, ["video"]) => Lookup::Nothing,
        (Service::Svt, [_]) | (Service::Nrk, ["serie", _]) => Lookup::SeriesList,
        (Service::Nrk, ["program", _, ..]) => Lookup::NrkProgramme,
        (Service::Nrk, ["serie", _, "sesong", _, "episode", id, ..]) if is_prf_id(id) => {
            Lookup::NrkProgramme
        }
        (Service::Yle, [_]) => Lookup::YleProgramme,
        _ => Lookup::Nothing,
    }
}

/// Playability and episode list from the service's metadata API. A failed
/// call becomes `Access::Unknown` so the output says so instead of looking
/// thin. Pages with no per-page call give no access line.
async fn metadata(service: Service, url: &str) -> Meta {
    let unknown = |e: anyhow::Error| Access::Unknown(format!("metadata request failed: {e:#}"));
    let access_only = |access| Meta {
        access: Some(access),
        ..Meta::default()
    };
    let lookup = lookup(service, url);
    match lookup {
        Lookup::Nothing => Meta::default(),
        Lookup::DrPage => match DrProvider::new() {
            Ok(p) => match p.page(url).await {
                Ok(page) => Meta {
                    access: Some(page.access),
                    series: page.series,
                    title: page.title,
                    episode_error: None,
                },
                Err(e) => access_only(unknown(e)),
            },
            Err(e) => access_only(unknown(e)),
        },
        Lookup::SvtVideo => access_only(match SvtProvider::new() {
            Ok(p) => p.access(url).await.unwrap_or_else(unknown),
            Err(e) => unknown(e),
        }),
        Lookup::NrkProgramme => access_only(match NrkProvider::new() {
            Ok(p) => p.access(url).await.unwrap_or_else(unknown),
            Err(e) => unknown(e),
        }),
        Lookup::YleProgramme | Lookup::SeriesList => {
            let access = if lookup == Lookup::YleProgramme {
                Some(yle_access(url).await)
            } else {
                None
            };
            match episodes(service, url).await {
                Ok(series) => Meta {
                    access,
                    series,
                    ..Meta::default()
                },
                Err(e) => Meta {
                    access,
                    episode_error: Some(format!("{e:#}")),
                    ..Meta::default()
                },
            }
        }
    }
}

/// Episode list from the existing stream provider for a page that is (or may
/// be) a series; a provider failure is an error the caller reports.
async fn episodes(service: Service, url: &str) -> Result<Option<SeriesInfo>> {
    let series = match service {
        Service::Yle => YleProvider::new()?.list_series(url).await?,
        Service::Svt => SvtProvider::new()?.list_series(url).await?,
        Service::Nrk => NrkProvider::new()?.list_series(url).await?,
        Service::Dr => return Ok(None),
    };
    Ok(Some(series))
}

#[async_trait]
impl SiteProvider for NordicTvProvider {
    fn name(&self) -> &'static str {
        "nordic-tv"
    }

    fn matches(&self, url: &str) -> bool {
        service_for(url).is_some()
    }

    async fn extract(
        &self,
        url: &str,
        client: &AcceleratedClient,
        _cookies: Option<&str>,
        prefetched_html: Option<&[u8]>,
    ) -> Result<SiteContent> {
        let service = service_for(url).context("not a Nordic broadcaster URL")?;
        let html = match prefetched_html {
            Some(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            None => fetch_html(client, url).await?,
        };
        let meta = metadata(service, url).await;
        let mut content = render_with(
            service,
            url,
            &html,
            meta.access,
            meta.series.as_ref(),
            meta.title.as_deref(),
        )?;
        if let Some(error) = meta.episode_error {
            let _ = writeln!(content.markdown, "\n- Episode list: unavailable ({error})");
        }
        Ok(content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::provider::{Access, EpisodeInfo};
    use crate::stream::providers::yle::YleProvider;

    const YLE_HEAD: &str = include_str!("../../tests/fixtures/nordic/yle-head.html");
    const SVT_HEAD: &str = include_str!("../../tests/fixtures/nordic/svt-head.html");
    const NRK_HEAD: &str = include_str!("../../tests/fixtures/nordic/nrk-head.html");
    const YLE_NOT_ALLOWED: &str =
        include_str!("../../tests/fixtures/nordic/yle-preview-not-allowed.json");
    const DR_SHOW: &str = include_str!("../../tests/fixtures/nordic/dr-show.json");
    const DR_EPISODE: &str = include_str!("../../tests/fixtures/nordic/dr-episode.json");
    const DR_HEAD: &str = include_str!("../../tests/fixtures/nordic/dr-head.html");
    const NRK_GEO: &str = include_str!("../../tests/fixtures/nordic/nrk-metadata-geoblocked.json");
    const SVT_GEO: &str = include_str!("../../tests/fixtures/nordic/svt-video-geoblocked.json");

    /// `render_with` without an API title.
    fn render(
        service: Service,
        url: &str,
        html: &str,
        availability: Option<Access>,
        series: Option<&SeriesInfo>,
    ) -> Result<SiteContent> {
        render_with(service, url, html, availability, series, None)
    }

    fn episode(id: &str, title: &str, season: u32, number: u32) -> EpisodeInfo {
        EpisodeInfo {
            id: id.to_string(),
            title: title.to_string(),
            episode_number: Some(number),
            season_number: Some(season),
            duration_seconds: Some(2640),
            publish_date: Some("2026-12-11".to_string()),
        }
    }

    fn series(title: &str, episodes: Vec<EpisodeInfo>) -> SeriesInfo {
        SeriesInfo {
            id: "s".to_string(),
            title: title.to_string(),
            episodes,
        }
    }

    #[test]
    fn matches_only_the_three_hosts() {
        let p = NordicTvProvider;
        assert!(p.matches("https://areena.yle.fi/1-50552121"));
        assert!(p.matches("https://www.svtplay.se/rapport"));
        assert!(p.matches("https://tv.nrk.no/serie/dagsrevyen"));
        assert!(p.matches("https://www.dr.dk/drtv/serie/simon-superkanin_350268"));
        assert!(!p.matches("https://www.dr.dk/nyheder"));
        assert!(!p.matches("https://evil.example/areena.yle.fi/1-1"));
        assert!(!p.matches("https://example.com"));
    }

    #[test]
    fn yle_geo_blocked_page_keeps_metadata_and_says_where_it_plays() {
        let availability = YleProvider::availability_from_json(YLE_NOT_ALLOWED).unwrap();
        let out = render(
            Service::Yle,
            "https://areena.yle.fi/1-50552121",
            YLE_HEAD,
            Some(Access::from(availability)),
            None,
        )
        .unwrap();
        assert!(out.markdown.contains("Kyllä isä osaa"), "{}", out.markdown);
        assert!(out.markdown.contains("Tamperelaisen taksikuskin"));
        assert!(
            out.markdown.contains(
                "Availability: not streamable outside Finland (Yle answered not_allowed)"
            ),
            "{}",
            out.markdown
        );
        assert_eq!(out.metadata.platform, "Yle Areena");
    }

    #[test]
    fn svt_programme_page_lists_episodes() {
        let list = series(
            "Rapport",
            vec![
                episode("a1", "Rapport 19.30", 2026, 1),
                episode("a2", "Rapport 21.00", 2026, 2),
            ],
        );
        let out = render(
            Service::Svt,
            "https://www.svtplay.se/rapport",
            SVT_HEAD,
            None,
            Some(&list),
        )
        .unwrap();
        assert!(out.markdown.starts_with("# Rapport"), "{}", out.markdown);
        assert!(out.markdown.contains("Sveriges största nyhetsprogram"));
        assert!(out.markdown.contains("Rapport 21.00"));
        assert_eq!(out.metadata.platform, "SVT Play");
    }

    #[test]
    fn nrk_series_page_drops_site_suffix_and_lists_episodes() {
        let list = series("Dagsrevyen", vec![episode("e1", "12. desember", 1, 1)]);
        let out = render(
            Service::Nrk,
            "https://tv.nrk.no/serie/dagsrevyen",
            NRK_HEAD,
            None,
            Some(&list),
        )
        .unwrap();
        assert!(
            out.markdown.starts_with("# Dagsrevyen\n"),
            "{}",
            out.markdown
        );
        assert!(!out.markdown.lines().next().unwrap().contains("NRK TV"));
        assert!(out.markdown.contains("12. desember"));
        assert_eq!(out.metadata.platform, "NRK TV");
    }

    #[test]
    fn geo_block_line_names_the_country_for_each_service() {
        let svt = SvtProvider::access_from_json(SVT_GEO).unwrap();
        let out = render(
            Service::Svt,
            "https://www.svtplay.se/video/eQn5PMk/x",
            SVT_HEAD,
            Some(svt),
            None,
        )
        .unwrap();
        assert!(
            out.markdown
                .contains("- Availability: not streamable outside Sweden"),
            "{}",
            out.markdown
        );
        let nrk = NrkProvider::access_from_json(NRK_GEO).unwrap();
        let out = render(
            Service::Nrk,
            "https://tv.nrk.no/program/NNFA19121226",
            NRK_HEAD,
            Some(nrk),
            None,
        )
        .unwrap();
        assert!(
            out.markdown
                .contains("- Availability: not streamable outside Norway"),
            "{}",
            out.markdown
        );
    }

    #[test]
    fn failed_metadata_call_is_said_plainly() {
        let out = render(
            Service::Svt,
            "https://www.svtplay.se/rapport",
            SVT_HEAD,
            Some(Access::Unknown(
                "metadata request failed: SVT API error: 401".to_string(),
            )),
            None,
        )
        .unwrap();
        assert!(
            out.markdown
                .contains("- Availability: unknown (metadata request failed: SVT API error: 401)"),
            "{}",
            out.markdown
        );
    }

    #[test]
    fn dr_show_page_lists_episodes_and_names_the_country() {
        let page = DrProvider::page_from_json(DR_SHOW).unwrap();
        let out = render(
            Service::Dr,
            "https://www.dr.dk/drtv/serie/simon-superkanin_350268",
            DR_HEAD,
            Some(page.access),
            page.series.as_ref(),
        )
        .unwrap();
        assert_eq!(out.metadata.platform, "DR TV");
        assert!(
            out.markdown.starts_with("# Simon Superkanin\n"),
            "{}",
            out.markdown
        );
        assert!(out.markdown.contains("## Episodes (2)"), "{}", out.markdown);
        assert!(!out.markdown.contains("En helt anden serie"));
        assert!(out.markdown.contains("Spisetid hos Bedstemor Ulv"));
        assert!(
            out.markdown.contains(
                "| 1 | 48 | Simon Superkanin: Vi har mistet mega uret | 6 min | 2023-03-02"
            )
        );
        assert!(out.markdown.contains("not streamable outside Denmark"));
    }

    #[test]
    fn dr_episode_page_is_open_and_has_no_episode_table() {
        let page = DrProvider::page_from_json(DR_EPISODE).unwrap();
        assert_eq!(page.access, Access::Streamable);
        assert!(page.series.is_none());
    }

    #[test]
    fn dr_series_id_round_trips_and_home_pages_have_no_path() {
        let page = DrProvider::page_from_json(DR_SHOW).unwrap();
        let id = page.series.unwrap().id;
        assert_eq!(id, "simon-superkanin_350268");
        assert_eq!(
            DrProvider::page_path(&id).unwrap(),
            "/serie/simon-superkanin_350268"
        );
        assert_eq!(
            DrProvider::page_path("https://www.dr.dk/drtv/serie/simon-superkanin_350268?x=1")
                .unwrap(),
            "/serie/simon-superkanin_350268"
        );
        assert_eq!(
            DrProvider::page_path("https://www.dr.dk/drtv/episode/a-b_580972").unwrap(),
            "/episode/a-b_580972"
        );
        assert!(DrProvider::page_path("https://www.dr.dk/drtv/").is_err());
        assert!(DrProvider::page_path("https://www.dr.dk/drtv/kategori/krimi").is_err());
    }

    #[test]
    fn dr_show_without_episodes_keeps_its_title_and_has_no_table() {
        let json = r#"{"path":"/serie/tom_1","entries":[{"item":{"id":"1","type":"show","title":"Tom serie","customFields":{"IsGeoRestricted":false}}}]}"#;
        let page = DrProvider::page_from_json(json).unwrap();
        let series = page.series.as_ref().unwrap();
        assert!(series.episodes.is_empty());
        let out = render(
            Service::Dr,
            "https://www.dr.dk/drtv/serie/tom_1",
            "<html><head></head></html>",
            Some(page.access.clone()),
            page.series.as_ref(),
        )
        .unwrap();
        assert!(
            out.markdown.starts_with("# Tom serie\n"),
            "{}",
            out.markdown
        );
        assert!(!out.markdown.contains("## Episodes"));
    }

    #[test]
    fn dr_page_without_a_geo_flag_is_unknown_not_streamable() {
        let json = r#"{"entries":[{"item":{"id":"1","type":"episode","customFields":{}}}]}"#;
        let page = DrProvider::page_from_json(json).unwrap();
        assert!(
            matches!(page.access, Access::Unknown(_)),
            "{:?}",
            page.access
        );
    }

    #[test]
    fn nrk_and_svt_not_blocked_still_check_playability_and_window() {
        let nrk = r#"{"availability":{"isGeoBlocked":false},"playability":"nonPlayable","nonPlayable":{"endUserMessage":"Utløpt"}}"#;
        assert!(matches!(
            NrkProvider::access_from_json(nrk).unwrap(),
            Access::NotPlayable(m) if m.contains("Utløpt")
        ));
        let nrk = r#"{"availability":{"isGeoBlocked":false}}"#;
        assert!(matches!(
            NrkProvider::access_from_json(nrk).unwrap(),
            Access::Unknown(_)
        ));
        let nrk = r#"{"availability":{"isGeoBlocked":false},"playability":"playable"}"#;
        assert_eq!(
            NrkProvider::access_from_json(nrk).unwrap(),
            Access::Streamable
        );
        let svt = r#"{"rights":{"geoBlockedSweden":false,"validTo":"2001-01-01T00:00:00+01:00"}}"#;
        assert!(matches!(
            SvtProvider::access_from_json(svt).unwrap(),
            Access::Expired { .. }
        ));
        let svt = r#"{"rights":{"geoBlockedSweden":false,"validFrom":"2999-01-01T00:00:00+01:00"},"videoReferences":[{"format":"hls"}]}"#;
        assert!(matches!(
            SvtProvider::access_from_json(svt).unwrap(),
            Access::NotPlayable(_)
        ));
        let svt = r#"{"rights":{"geoBlockedSweden":false,"validTo":"2999-01-01T00:00:00+01:00"},"videoReferences":[]}"#;
        assert!(matches!(
            SvtProvider::access_from_json(svt).unwrap(),
            Access::NotPlayable(m) if m.contains("no hls")
        ));
        let svt = r#"{"rights":{"geoBlockedSweden":false,"validTo":"2999-01-01T00:00:00+01:00"},"videoReferences":[{"format":"hls"}]}"#;
        assert_eq!(
            SvtProvider::access_from_json(svt).unwrap(),
            Access::Streamable
        );
    }

    #[test]
    fn lookup_picks_calls_from_service_and_path_alone() {
        let l = lookup;
        assert_eq!(
            l(Service::Svt, "https://www.svtplay.se/video/eQn5PMk/x"),
            Lookup::SvtVideo
        );
        assert_eq!(
            l(Service::Svt, "https://www.svtplay.se/rapport"),
            Lookup::SeriesList
        );
        assert_eq!(l(Service::Svt, "https://www.svtplay.se/"), Lookup::Nothing);
        assert_eq!(
            l(Service::Svt, "https://www.svtplay.se/video"),
            Lookup::Nothing
        );
        assert_eq!(
            l(Service::Nrk, "https://tv.nrk.no/program"),
            Lookup::Nothing
        );
        assert_eq!(
            l(Service::Nrk, "https://tv.nrk.no/program/NNFA19121226"),
            Lookup::NrkProgramme
        );
        assert_eq!(
            l(Service::Nrk, "https://tv.nrk.no/serie/dagsrevyen"),
            Lookup::SeriesList
        );
        assert_eq!(
            l(
                Service::Nrk,
                "https://tv.nrk.no/serie/dagsrevyen/sesong/2024/episode/NNFA19121226"
            ),
            Lookup::NrkProgramme
        );
        assert_eq!(
            l(
                Service::Nrk,
                "https://tv.nrk.no/serie/dagsrevyen/sesong/2024"
            ),
            Lookup::Nothing
        );
        assert_eq!(l(Service::Nrk, "https://tv.nrk.no/"), Lookup::Nothing);
        assert_eq!(
            l(Service::Yle, "https://areena.yle.fi/1-50552121"),
            Lookup::YleProgramme
        );
        assert_eq!(l(Service::Yle, "https://areena.yle.fi/"), Lookup::Nothing);
        assert_eq!(
            l(Service::Dr, "https://www.dr.dk/drtv/serie/a_1"),
            Lookup::DrPage
        );
        assert_eq!(
            l(Service::Dr, "https://www.dr.dk/drtv/kategori/krimi_2"),
            Lookup::Nothing
        );
        assert_eq!(l(Service::Dr, "https://www.dr.dk/drtv/"), Lookup::Nothing);
    }

    #[test]
    fn dr_future_start_is_not_playable_and_aliases_map_to_page_paths() {
        let json = r#"{"entries":[{"item":{"id":"1","type":"episode","customFields":{"IsGeoRestricted":"False","AvailableFrom":"2999-01-01T00:00:00.0000000Z"}}}]}"#;
        let page = DrProvider::page_from_json(json).unwrap();
        assert!(
            matches!(page.access, Access::NotPlayable(_)),
            "{:?}",
            page.access
        );
        assert_eq!(
            DrProvider::page_path("https://www.dr.dk/drtv/se/a-b_580972").unwrap(),
            "/episode/a-b_580972"
        );
        assert_eq!(
            DrProvider::page_path("https://www.dr.dk/tv/serie/a-b_12").unwrap(),
            "/serie/a-b_12"
        );
        assert!(service_for("https://www.dr.dk/drtvx/serie/a_1").is_none());
    }

    #[test]
    fn api_title_fills_in_for_a_head_without_one() {
        let head = "<html><head><title>DRTV - Simon Superkanin</title></head></html>";
        let out = render(
            Service::Dr,
            "https://www.dr.dk/drtv/serie/a_1",
            head,
            None,
            None,
        )
        .unwrap();
        assert!(
            out.markdown.starts_with("# Simon Superkanin\n"),
            "{}",
            out.markdown
        );
        let out = render_with(
            Service::Dr,
            "https://www.dr.dk/drtv/episode/a_1",
            "<html><head></head></html>",
            Some(Access::Streamable),
            None,
            Some("Ramasjang Nyt"),
        )
        .unwrap();
        assert!(
            out.markdown.starts_with("# Ramasjang Nyt\n"),
            "{}",
            out.markdown
        );
    }

    #[test]
    fn page_without_any_title_is_an_error_not_empty_output() {
        let err = render(
            Service::Svt,
            "https://www.svtplay.se/x",
            "<html><head></head><body></body></html>",
            None,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("no title"), "{err}");
    }

    #[test]
    fn episode_table_cells_cannot_break_their_row() {
        let list = series("Rapport", vec![episode("a", "one | two\nthree", 1, 1)]);
        let out = render(
            Service::Svt,
            "https://www.svtplay.se/rapport",
            SVT_HEAD,
            None,
            Some(&list),
        )
        .unwrap();
        assert!(
            out.markdown.contains("| one \\| two three |"),
            "{}",
            out.markdown
        );
    }
}
