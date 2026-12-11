// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! Nordic public-broadcaster pages: Yle Areena, SVT Play and NRK TV.
//!
//! These sites are JavaScript shells, so the generic HTML path reports thin
//! output. Their page heads still carry the programme title, description and
//! image (Open Graph tags), and the existing stream providers list episodes.
//! This reader joins the two for `fetch`; it never touches a stream manifest.

use anyhow::{Result, bail};
use async_trait::async_trait;

use super::{SiteContent, SiteProvider};
use crate::http_client::AcceleratedClient;
use crate::stream::provider::SeriesInfo;
use crate::stream::providers::yle::YleAvailability;

/// Which broadcaster a URL belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Service {
    Yle,
    Svt,
    Nrk,
}

/// Reader for Yle Areena, SVT Play and NRK TV pages.
pub(crate) struct NordicTvProvider;

fn service_for(_url: &str) -> Option<Service> {
    None
}

/// Build the markdown for one page from its HTML head, an optional Yle
/// availability answer and an optional episode list.
pub(crate) fn render(
    _service: Service,
    _url: &str,
    _html: &str,
    _availability: Option<YleAvailability>,
    _series: Option<&SeriesInfo>,
) -> Result<SiteContent> {
    bail!("not implemented")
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
        _url: &str,
        _client: &AcceleratedClient,
        _cookies: Option<&str>,
        _prefetched_html: Option<&[u8]>,
    ) -> Result<SiteContent> {
        bail!("not implemented")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::provider::EpisodeInfo;
    use crate::stream::providers::yle::YleProvider;

    const YLE_HEAD: &str = include_str!("../../tests/fixtures/nordic/yle-head.html");
    const SVT_HEAD: &str = include_str!("../../tests/fixtures/nordic/svt-head.html");
    const NRK_HEAD: &str = include_str!("../../tests/fixtures/nordic/nrk-head.html");
    const YLE_NOT_ALLOWED: &str =
        include_str!("../../tests/fixtures/nordic/yle-preview-not-allowed.json");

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
        assert!(!p.matches("https://www.dr.dk/drtv"));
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
            Some(availability),
            None,
        )
        .unwrap();
        assert!(out.markdown.contains("Kyllä isä osaa"), "{}", out.markdown);
        assert!(out.markdown.contains("Tamperelaisen taksikuskin"));
        assert!(
            out.markdown
                .contains("Availability: not streamable outside Finland (Yle answered not_allowed)"),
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
        assert!(out.markdown.starts_with("# Dagsrevyen\n"), "{}", out.markdown);
        assert!(!out.markdown.contains("NRK TV"));
        assert!(out.markdown.contains("12. desember"));
        assert_eq!(out.metadata.platform, "NRK TV");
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
}
