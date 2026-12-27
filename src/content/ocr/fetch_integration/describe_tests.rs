// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Pictures described by a stand-in helper (`tests/fixtures/describe/helper.sh`),
//! seen from what a fetch prints. The "picture" is a word that tells it what to do.

use std::path::Path;
use std::time::Duration;

use super::*;
use crate::content::ocr::describe::Describer;
use crate::content::ocr::{OcrError, OcrResult};

/// Reads `9 birds` in every picture, or nothing.
struct Reads(&'static str);

#[async_trait::async_trait]
impl OcrEngine for Reads {
    fn name(&self) -> &'static str {
        "reads"
    }
    fn supported_languages(&self) -> &'static [&'static str] {
        &["*"]
    }
    fn is_available(&self) -> bool {
        true
    }
    async fn ocr_image(&self, _bytes: &[u8]) -> Result<OcrResult, OcrError> {
        Ok(OcrResult {
            text: self.0.to_owned(),
            language: None,
            confidence: 1.0,
            regions: vec![],
        })
    }
}

async fn enricher(text: &'static str, home: &Path, limit: Duration) -> FetchOcrEnricher {
    let mut enricher =
        FetchOcrEnricher::with_engine_and_cache(Arc::new(Reads(text)), home.join("ocr"));
    enricher.describe_with(
        Describer::stand_in("helper.sh", limit)
            .await
            .expect("helper"),
    );
    enricher
}

fn plain_client() -> reqwest::Client {
    crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .no_proxy()
        .build()
        .expect("client")
}

const SOON: Duration = Duration::from_secs(20);

#[tokio::test]
async fn a_photo_without_text_says_what_it_shows() {
    let home = tempfile::tempdir().expect("tempdir");
    let out = enricher("", home.path(), SOON)
        .await
        .describe_picture("a.jpg", b"photo")
        .await;
    assert_eq!(out, "a.jpg\n\nA bird red on a rock. (described by macOS)\n");
}

#[tokio::test]
async fn a_photo_with_text_gives_both() {
    let home = tempfile::tempdir().expect("tempdir");
    let out = enricher("9 birds", home.path(), SOON)
        .await
        .describe_picture("a.jpg", b"photo")
        .await;
    assert_eq!(
        out,
        "a.jpg\n\nA bird red on a rock. (described by macOS) Text: 9 birds\n"
    );
}

/// The model misreads drawn pictures, so only their kind is taken from it.
#[tokio::test]
async fn a_chart_gives_its_kind_and_its_text_only() {
    let home = tempfile::tempdir().expect("tempdir");
    let out = enricher("9 birds", home.path(), SOON)
        .await
        .describe_picture("a.png", b"chart")
        .await;
    assert_eq!(out, "a.png\n\nChart. Text: 9 birds\n");
}

#[tokio::test]
async fn a_helper_that_fails_costs_no_text_and_is_asked_again() {
    for trouble in ["junk", "flood", "dies", "silent", "hang"] {
        let home = tempfile::tempdir().expect("tempdir");
        let limit = if trouble == "hang" {
            Duration::from_millis(300)
        } else {
            SOON
        };
        let enricher = enricher("9 birds", home.path(), limit).await;
        let (text, cached_as) = enricher.recognise(trouble.as_bytes()).await.expect("read");
        assert_eq!((text.as_str(), cached_as), ("9 birds", None), "{trouble}");
    }
}

#[tokio::test]
async fn a_refused_picture_gives_its_text_and_is_not_asked_again() {
    let home = tempfile::tempdir().expect("tempdir");
    let enricher = enricher("9 birds", home.path(), SOON).await;
    let (text, cached_as) = enricher.recognise(b"refused").await.expect("read");
    assert_eq!(text, "9 birds");
    assert!(cached_as.is_some());
}

/// Text cached before this Mac could describe pictures does not answer for a
/// described one; a described one is not asked for twice.
#[tokio::test]
async fn described_pictures_have_their_own_cache() {
    let home = tempfile::tempdir().expect("tempdir");
    let plain = FetchOcrEnricher::with_engine_and_cache(Arc::new(Reads("9 birds")), {
        let dir = home.path().join("ocr");
        std::fs::create_dir_all(&dir).expect("dir");
        dir
    });
    assert_eq!(plain.recognise(b"photo").await.expect("read").0, "9 birds");

    let mac = enricher("9 birds", home.path(), SOON).await;
    let first = mac.recognise(b"photo").await.expect("read").0;
    assert!(first.starts_with("A bird"), "{first}");

    let mut again = enricher("not read again", home.path(), SOON).await;
    let Describing::On(describer) = &mut again.describing else {
        panic!("describes")
    };
    describer.out_of_time();
    assert_eq!(again.recognise(b"photo").await.expect("read").0, first);
}

#[tokio::test]
async fn after_the_page_limit_pictures_give_their_text_only() {
    let home = tempfile::tempdir().expect("tempdir");
    let mut enricher = enricher("9 birds", home.path(), SOON).await;
    let Describing::On(describer) = &mut enricher.describing else {
        panic!("describes")
    };
    describer.out_of_time();
    let (text, cached_as) = enricher.recognise(b"photo").await.expect("read");
    assert_eq!((text.as_str(), cached_as), ("9 birds", None));
}

/// The text is ready long before a hanging helper is given up. The page's
/// "nothing finished" stop must not come first and drop it.
#[tokio::test]
async fn a_slow_description_does_not_cost_a_page_its_text() {
    let home = tempfile::tempdir().expect("tempdir");
    let limit = STALL_LIMIT + Duration::from_millis(500);
    let enricher = enricher("9 birds", home.path(), limit).await;
    let (addr, _hits) = super::tests::spawn_counting_server().await;
    let page = format!("http://{addr}/");
    let texts = enricher
        .enrich_with("![a](hang)", &page, &ImageSource::Plain(&plain_client()))
        .await;
    assert_eq!(texts.into_values().collect::<Vec<_>>(), ["9 birds"]);
}

#[tokio::test]
async fn a_page_names_what_its_pictures_show_in_one_line() {
    let home = tempfile::tempdir().expect("tempdir");
    let enricher = enricher("9\nbirds", home.path(), SOON).await;
    let (addr, _hits) = super::tests::spawn_counting_server().await;
    let page = format!("http://{addr}/");
    let markdown = "![a](photo)";
    let texts = enricher
        .enrich_with(markdown, &page, &ImageSource::Plain(&plain_client()))
        .await;
    assert_eq!(
        annotate_markdown_images(markdown, &page, &texts),
        "![a](photo) [Image: A bird red on a rock. (described by macOS) Text: 9 birds]"
    );
}

/// "All pictures": one that is not described must not go unmentioned.
#[tokio::test]
async fn a_page_says_how_many_pictures_are_not_described() {
    let home = tempfile::tempdir().expect("tempdir");
    let mut enricher = enricher("9 birds", home.path(), SOON).await;
    let Describing::On(describer) = &mut enricher.describing else {
        panic!("describes")
    };
    describer.out_of_time();
    for picture in [b"photo".as_slice(), b"chart"] {
        enricher.recognise(picture).await.expect("read");
    }
    let client = crate::http_client::AcceleratedClient::new().expect("client");
    let out = enricher
        .describe_pictures("text", "https://site.test/", &client)
        .await;
    assert_eq!(
        out,
        "text\n\n[2 of the page's pictures not described this time; the next fetch tries again]\n"
    );
}

/// Where pictures cannot be described, a link to one says so; a page does not.
/// Not on a Mac: a build that carries the helper may describe them there.
#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn a_picture_link_says_why_it_is_not_described() {
    let client = crate::http_client::AcceleratedClient::new().expect("client");
    let home = tempfile::tempdir().expect("tempdir");
    let make = || {
        let mut enricher = FetchOcrEnricher::with_engine_and_cache(
            Arc::new(Reads("9 birds")),
            home.path().to_path_buf(),
        );
        enricher.describing = Describing::IfPossible;
        Ok(enricher)
    };
    let fetched = |content_type| FetchedBody {
        url: "https://site.test/a",
        content_type,
        bytes: b"photo",
    };
    let picture = add_picture_text(
        "a.jpg",
        &fetched("image/jpeg"),
        Pictures::Linked,
        &client,
        make,
    )
    .await;
    assert!(
        picture.starts_with("a.jpg\n\n9 birds\n") && picture.contains("is not described: "),
        "{picture}"
    );
    let html = fetched("text/html");
    let page = add_picture_text("no pictures", &html, Pictures::All, &client, make).await;
    assert_eq!(page, "no pictures");
    let page = add_picture_text("![](data:,)", &html, Pictures::All, &client, make).await;
    assert!(
        page.starts_with("![](data:,)\n\n[What the pictures show is not described: "),
        "{page}"
    );
}

/// One link, one picture: no answer about it must not go unmentioned either.
#[tokio::test]
async fn a_picture_link_says_when_the_model_gave_no_answer() {
    let client = crate::http_client::AcceleratedClient::new().expect("client");
    let home = tempfile::tempdir().expect("tempdir");
    let enricher = enricher("9 birds", home.path(), SOON).await;
    let fetched = FetchedBody {
        url: "https://site.test/a.jpg",
        content_type: "image/jpeg",
        bytes: b"junk",
    };
    let out = add_picture_text("a.jpg", &fetched, Pictures::Linked, &client, || {
        Ok(enricher)
    })
    .await;
    assert_eq!(
        out,
        "a.jpg\n\n9 birds\n\n\n[What the picture shows is not described: no answer this time; the next fetch tries again]\n"
    );
}

/// Pictures cost time and only macOS reads them: a page's are read when asked
/// for, a picture that was fetched itself always, and `Skip` reads neither.
#[tokio::test]
async fn the_pictures_of_a_page_are_read_only_when_asked_for() {
    let client = crate::http_client::AcceleratedClient::new().expect("client");
    let cases = [
        ("text/html", Pictures::Skip, 0),
        ("text/html", Pictures::Linked, 0),
        ("text/html", Pictures::All, 1),
        ("image/jpeg", Pictures::Skip, 0),
        ("image/jpeg", Pictures::Linked, 1),
        ("image/jpeg", Pictures::All, 1),
    ];
    for (content_type, wanted, expected) in cases {
        let started = std::cell::Cell::new(0);
        let fetched = FetchedBody {
            url: "https://site.test/a",
            content_type,
            bytes: b"photo",
        };
        let out = add_picture_text("![](a.jpg)", &fetched, wanted, &client, || {
            started.set(started.get() + 1);
            Err(anyhow::anyhow!("no engine in this test"))
        })
        .await;
        assert_eq!(out, "![](a.jpg)");
        assert_eq!(started.get(), expected, "{content_type} {wanted:?}");
    }
}
