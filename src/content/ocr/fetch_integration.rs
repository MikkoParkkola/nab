// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Reads the text in a page's pictures into its Markdown, and on a Mac whose
//! own model can do it, says what each picture shows.
//!
//! Every picture the Markdown references (`![alt](url)`) is fetched and
//! recognised; its text is inserted behind the reference as `[Image: <text>]`.
//! A link straight to a picture gets the picture's text below its description.
//! [`add_picture_text`] is the one entry point for the command line and the
//! MCP server.
//!
//! ## Cache
//!
//! Keyed by SHA-256 of image bytes, stored in
//! `~/Library/Application Support/nab/cache/ocr/<sha256>.txt`.
//! Pictures read with a description are kept beside it, in `pictures-<version>`.
//! Cache TTL: 30 days.  Files older than 30 days are re-OCR'd and overwritten.
//!
//! A second, URL-keyed pointer `url-<sha256(url)>.ref` (valid 24 h) names the
//! content hash, so a repeat fetch of the same image URL skips the download.
//!
//! ## Budget
//!
//! There is no limit on the number of pictures. Reading stops after
//! `STAGE_LIMIT`, or once no picture has finished for `STALL_LIMIT`; the output
//! then says how many pictures were not read.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use futures::StreamExt as _;
use sha2::{Digest, Sha256};

use super::describe::{Describer, Description};
use super::{OcrEngine, default_engine};
use crate::content::focus::{closes_fence, opens_fence};

// ─── Image fetching ───────────────────────────────────────────────────────────

/// Where an image's bytes come from. Private. `Plain` (a caller's own client,
/// no destination check) is test-only: it is the baseline the checked path is
/// measured against, since the public method that used it was removed.
enum ImageSource<'a> {
    /// A plain reqwest client, used as is (tests only).
    #[cfg(test)]
    Plain(&'a reqwest::Client),
    /// The checked request path of an `AcceleratedClient`.
    Checked(&'a crate::http_client::AcceleratedClient),
}

/// An image from a plain client, held to the size cap: a failed
/// request, a 4xx or 5xx status (a redirect answer is read as it is, as before)
/// and a body over the cap are errors (the cap refusal is the typed one, so
/// callers can tell it). Test-only, like `ImageSource::Plain`.
#[cfg(test)]
async fn capped_image(http: &reqwest::Client, url: &str) -> Result<bytes::Bytes> {
    let sent = http
        .get(url)
        .send()
        .await
        .with_context(|| format!("fetch image {url}"))?;
    let accepted = sent
        .error_for_status()
        .with_context(|| format!("image status {url}"))?;
    crate::http_client::read_bytes_capped(accepted)
        .await
        .with_context(|| format!("read image bytes {url}"))
}

impl ImageSource<'_> {
    /// The image's whole body, or an error: a failed request, a status that is
    /// not a success (the caller's own client path rejects 4xx and 5xx only),
    /// and a body over the size limit.
    async fn bytes(&self, url: &str) -> Result<bytes::Bytes> {
        match self {
            #[cfg(test)]
            Self::Plain(http) => capped_image(http, url).await,
            Self::Checked(client) => {
                let options = crate::http_client::SafeRequestOptions {
                    config: crate::http_client::SafeFetchConfig {
                        max_redirects: if client.follows_redirects() {
                            crate::ssrf::DEFAULT_MAX_REDIRECTS
                        } else {
                            0
                        },
                        prefer_markdown: false,
                        ..crate::http_client::SafeFetchConfig::default()
                    },
                    ssrf_policy: client.ssrf_policy_or_env(),
                    ..crate::http_client::SafeRequestOptions::default()
                };
                let response = client
                    .request_safe(url, options)
                    .await
                    .with_context(|| format!("fetch image {url}"))?;
                anyhow::ensure!(
                    response.status.is_success(),
                    "image status {} for {url}",
                    response.status
                );
                anyhow::ensure!(
                    !response.truncated,
                    "image {url} is over the {} byte limit",
                    crate::ssrf::DEFAULT_MAX_BODY_SIZE
                );
                Ok(response.body)
            }
        }
    }
}

// ─── Constants ────────────────────────────────────────────────────────────────

/// Cache TTL: 30 days in seconds.
const CACHE_TTL_SECS: u64 = 30 * 24 * 60 * 60;

/// How long an image URL's pointer to its cached text stays valid (24 h). The
/// URL is trusted without a request, so this bounds how stale an image that
/// changed behind the same URL can be.
const URL_REF_TTL: Duration = Duration::from_hours(24);

/// Pictures fetched and recognised at the same time. Downloads are the slow
/// part, so a few run side by side; few enough to stay polite to one host.
const PICTURES_AT_ONCE: usize = 6;

/// The longest the pictures of one page may take in all.
const STAGE_LIMIT: Duration = Duration::from_secs(30);

/// Reading stops when no picture has finished for this long. A cold Apple
/// Vision call blocked for 57 s and over 110 s while the Neural Engine model
/// compiled (MIK-8234), and a silent image server holds its request open: such
/// a page must not cost the whole `STAGE_LIMIT`.
const STALL_LIMIT: Duration = Duration::from_secs(5);

// ─── Entry point ──────────────────────────────────────────────────────────────

/// What a fetch returned, as far as [`add_picture_text`] needs it.
pub struct FetchedBody<'a> {
    /// The final address, which relative picture references resolve against.
    pub url: &'a str,
    /// The `Content-Type` as sent.
    pub content_type: &'a str,
    /// The body as received; only looked at when it is a picture itself.
    pub bytes: &'a [u8],
}

/// Which pictures a fetch reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pictures {
    /// None.
    Skip,
    /// Only a picture that was fetched itself: it is all the caller asked for.
    Linked,
    /// Those of a page too. Asked for by name, as each costs time and only
    /// macOS can read them.
    All,
}

/// Return `markdown` with the text of the `wanted` pictures in it.
///
/// A picture fetched directly is recognised from `fetched.bytes`; for a page,
/// Markdown or plain text, every picture reference is fetched through
/// `client`'s checked request path. The Markdown comes back unchanged when
/// there is nothing to read (the OCR engine is not even created then) or no OCR
/// engine on this platform. The text is page content: screen the result, not
/// the input. `make_enricher` is injected so a test can bring its own engine.
pub async fn add_picture_text(
    markdown: &str,
    fetched: &FetchedBody<'_>,
    wanted: Pictures,
    client: &crate::http_client::AcceleratedClient,
    make_enricher: impl FnOnce() -> Result<FetchOcrEnricher>,
) -> String {
    let mime = fetched
        .content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    // An SVG is text already; the converter reads its title and description.
    let is_picture =
        mime.starts_with("image/") && !mime.contains("svg") && !fetched.bytes.is_empty();
    let is_page = mime.contains("html") || mime.contains("markdown") || mime == "text/plain";
    let read = match wanted {
        Pictures::Skip => false,
        Pictures::Linked => is_picture,
        Pictures::All => is_picture || (is_page && markdown_has_image_reference(markdown)),
    };
    if !read {
        return markdown.to_string();
    }
    let Ok(mut enricher) = make_enricher() else {
        return markdown.to_string();
    };
    let undescribed = enricher.start_describing().await;
    if is_picture {
        let mut out = enricher.describe_picture(markdown, fetched.bytes).await;
        let undescribed = undescribed.or_else(|| {
            (enricher.missed() > 0)
                .then(|| "no answer this time; the next fetch tries again".to_owned())
        });
        if let Some(reason) = undescribed {
            let _ = write!(
                out,
                "\n\n[What the picture shows is not described: {reason}]\n"
            );
        }
        out
    } else {
        let (mut out, lost) = if enricher.is_available() {
            let read = enricher.describe_pictures(markdown, fetched.url, client);
            (read.await, "What the pictures show is not described")
        } else {
            (markdown.to_string(), "The page's pictures are not read")
        };
        if let Some(reason) = undescribed {
            let _ = write!(out, "\n\n[{lost}: {reason}]\n");
        }
        out
    }
}

// ─── FetchOcrEnricher ─────────────────────────────────────────────────────────

/// Reads the text in a page's pictures into its Markdown.
///
/// # Example
///
/// ```rust,no_run
/// use nab::AcceleratedClient;
/// use nab::content::ocr::fetch_integration::FetchOcrEnricher;
///
/// # async fn example() -> anyhow::Result<()> {
/// let enricher = FetchOcrEnricher::new()?;
/// let client = AcceleratedClient::new()?;
/// if enricher.is_available() {
///     let markdown = enricher
///         .describe_pictures("# Page\n\n![](/a.png)", "https://example.com", &client)
///         .await;
/// }
/// # Ok(())
/// # }
/// ```
pub struct FetchOcrEnricher {
    engine: Arc<dyn OcrEngine>,
    /// `None`: no cache (every image is recognised afresh).
    cache_dir: Option<PathBuf>,
    describing: Describing,
}

/// Whether pictures are described as well as read.
enum Describing {
    /// Only their text.
    Off,
    /// If this Mac can; not asked yet.
    IfPossible,
    On(Describer),
}

/// What reading a page's pictures gave.
struct PictureTexts {
    /// Resolved picture URL to its text, for pictures that have any.
    texts: HashMap<String, String>,
    /// Pictures not finished when the time ran out.
    unread: usize,
}

impl Default for FetchOcrEnricher {
    fn default() -> Self {
        // Infallible default — uses platform OCR engine and standard cache dir.
        Self {
            engine: Arc::from(default_engine()),
            cache_dir: cache_dir_choice(default_cache_dir()),
            describing: Describing::IfPossible,
        }
    }
}

impl FetchOcrEnricher {
    /// Create an enricher with the default OCR engine and the standard cache.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the cache directory cannot be created.
    pub fn new() -> Result<Self> {
        let cache_dir = default_cache_dir()?;
        std::fs::create_dir_all(&cache_dir)
            .with_context(|| format!("create OCR cache dir {}", cache_dir.display()))?;
        Ok(Self {
            engine: Arc::from(default_engine()),
            cache_dir: Some(cache_dir),
            describing: Describing::IfPossible,
        })
    }

    /// Create with an explicit engine and cache directory (for unit tests).
    pub fn with_engine_and_cache(engine: Arc<dyn OcrEngine>, cache_dir: PathBuf) -> Self {
        Self {
            engine,
            cache_dir: Some(cache_dir),
            describing: Describing::Off,
        }
    }

    /// Describe pictures from here on when this Mac can. Returns why not.
    async fn start_describing(&mut self) -> Option<String> {
        if !matches!(self.describing, Describing::IfPossible) {
            return None;
        }
        match Describer::start().await {
            Ok(describer) => {
                self.describe_with(describer);
                None
            }
            Err(reason) => {
                self.describing = Describing::Off;
                Some(reason)
            }
        }
    }

    /// Described pictures get a cache of their own, so that text read without a
    /// description, or with an older model, does not answer for them.
    fn describe_with(&mut self, describer: Describer) {
        self.cache_dir = self
            .cache_dir
            .take()
            .map(|dir| dir.with_file_name(format!("pictures-{}", describer.version)))
            .filter(|dir| std::fs::create_dir_all(dir).is_ok());
        self.describing = Describing::On(describer);
    }

    /// Return `true` when the OCR engine is available on this platform.
    pub fn is_available(&self) -> bool {
        self.engine.is_available()
    }

    /// How many pictures the model gave no answer about.
    fn missed(&self) -> usize {
        match &self.describing {
            Describing::On(describer) => describer.missed(),
            _ => 0,
        }
    }

    /// `markdown`, the description of the picture in `bytes`, with the
    /// picture's text below it. It waits `STAGE_LIMIT`, not `STALL_LIMIT`: this
    /// picture is all the caller asked for.
    async fn describe_picture(&self, markdown: &str, bytes: &[u8]) -> String {
        match tokio::time::timeout(STAGE_LIMIT, self.recognise(bytes)).await {
            Ok(Ok((text, _))) if !text.trim().is_empty() => {
                format!("{}\n\n{}\n", markdown.trim_end(), text.trim())
            }
            Ok(Ok(_)) => markdown.to_string(),
            Ok(Err(error)) => {
                tracing::debug!("OCR skipped: {error}");
                markdown.to_string()
            }
            Err(_) => format!(
                "{}\n\n[Text in the picture not read: time limit]\n",
                markdown.trim_end()
            ),
        }
    }

    /// Fetch every picture `markdown` references through the checked request
    /// path of `client`, recognise it, and return the Markdown with
    /// ` [Image: <text>]` behind each picture that has text.
    ///
    /// A relative reference resolves against `page_url`, the page's final
    /// address. A picture that cannot be fetched or read is skipped. When the
    /// time limit leaves pictures unread, a last line says how many.
    ///
    /// The image's first URL and each redirect hop
    /// are checked under the client's SSRF policy before anything is sent
    /// (a denied image is skipped), the connection is pinned to the approved
    /// address where nab resolves the name, the body is read under the
    /// 10 MiB limit (a larger image is skipped), and a client built to follow
    /// no redirect follows none. Images are fetched without the client's
    /// cookie jar.
    ///
    /// Through a proxy that resolves names itself, nab checks the name but
    /// cannot see the address the proxy dials; through Tor only the URL's
    /// scheme and an IP-literal host are checked. An image whose URL has a
    /// fresh pointer in the cache is answered without any request, so the
    /// client's policy is not consulted for it.
    pub async fn describe_pictures(
        &self,
        markdown: &str,
        page_url: &str,
        client: &crate::http_client::AcceleratedClient,
    ) -> String {
        let read = self
            .read_pictures(markdown, page_url, &ImageSource::Checked(client))
            .await;
        let mut out = annotate_markdown_images(markdown, page_url, &read.texts);
        if read.unread > 0 {
            let _ = write!(
                out,
                "\n\n[{} of the page's pictures not read: time limit]\n",
                read.unread
            );
        }
        let missed = self.missed();
        if missed > 0 {
            let _ = write!(
                out,
                "\n\n[{missed} of the page's pictures not described this time; the next fetch tries again]\n"
            );
        }
        out
    }

    /// The one loop behind `describe_pictures` (and the tests' plain source):
    /// each distinct picture once, `PICTURES_AT_ONCE` at a time.
    async fn read_pictures(
        &self,
        markdown: &str,
        page_url: &str,
        source: &ImageSource<'_>,
    ) -> PictureTexts {
        let pictures = picture_urls(markdown, page_url);
        let mut unread = pictures.len();
        let mut texts = HashMap::new();
        let deadline = tokio::time::Instant::now() + STAGE_LIMIT;
        // A picture whose text is ready may still wait for its description.
        let stall_limit = match &self.describing {
            Describing::On(describer) => STALL_LIMIT + describer.limit,
            _ => STALL_LIMIT,
        };
        let mut finished = futures::stream::iter(pictures)
            .map(|url| async move {
                let outcome = self.ocr_url(&url, source).await;
                (url, outcome)
            })
            .buffer_unordered(PICTURES_AT_ONCE);

        while unread > 0 {
            let stalled = tokio::time::Instant::now() + stall_limit;
            let Ok(Some((url, outcome))) =
                tokio::time::timeout_at(deadline.min(stalled), finished.next()).await
            else {
                tracing::warn!("OCR stage ran out of time; {unread} image(s) not read");
                break;
            };
            unread -= 1;
            match outcome {
                Ok(Some(text)) if !text.trim().is_empty() => {
                    texts.insert(url, text.trim().to_string());
                }
                Ok(_) => {}
                Err(error) => {
                    // The error quotes the image's URL: only the origin is
                    // logged, with the reason when it names no URL.
                    tracing::debug!(
                        url = %crate::http_client::loggable_url(&url),
                        "OCR skipped: {}",
                        skip_reason(&error)
                    );
                }
            }
        }

        PictureTexts { texts, unread }
    }

    // ── Private helpers ──────────────────────────────────────────────────────

    /// OCR a single image URL, consulting the cache first.
    async fn ocr_url(&self, url: &str, source: &ImageSource<'_>) -> Result<Option<String>> {
        // URL ref hit: no download at all.
        if let Some(text) = self.read_url_ref(url) {
            return Ok(Some(text));
        }

        // Fetch image bytes.
        let bytes = source.bytes(url).await?;

        if bytes.is_empty() {
            return Ok(None);
        }

        let (text, cached_as) = self
            .recognise(&bytes)
            .await
            .with_context(|| format!("OCR failed for {url}"))?;
        if let Some(hash) = cached_as {
            self.write_url_ref(url, &hash);
        }
        Ok(Some(text))
    }

    /// The text in `bytes`, from the cache or the engine, and the hash it is
    /// cached under (`None` when it is not cached). An empty text is cached too.
    async fn recognise(&self, bytes: &[u8]) -> Result<(String, Option<String>)> {
        let Some(cache_dir) = &self.cache_dir else {
            return Ok((self.read(bytes).await?.0, None));
        };
        let hash = hex_sha256(bytes);
        let cache_path = cache_dir.join(format!("{hash}.txt"));
        if let Some(text) = read_cache(&cache_path) {
            return Ok((text, Some(hash)));
        }
        let (text, complete) = self.read(bytes).await?;
        if !complete {
            return Ok((text, None));
        }
        match write_atomic(&cache_path, text.as_bytes()) {
            Ok(()) => Ok((text, Some(hash))),
            Err(e) => {
                tracing::debug!("OCR cache write failed for {hash}: {e}");
                Ok((text, None))
            }
        }
    }

    /// What the picture shows and the text in it, and whether that is all there
    /// is to get (`false`: a later try may add the description).
    async fn read(&self, bytes: &[u8]) -> Result<(String, bool)> {
        let text = self.engine.ocr_image(bytes).await?.text;
        let Describing::On(describer) = &self.describing else {
            return Ok((text, true));
        };
        Ok(match describer.describe(bytes).await {
            Description::Missing => (text, false),
            Description::Words(words) if words.is_empty() => (text, true),
            Description::Words(words) if text.trim().is_empty() => (words, true),
            Description::Words(words) => (format!("{words} Text: {text}"), true),
        })
    }

    /// The pointer file for `url` (none without a cache directory). It is keyed by the image URL alone, not by
    /// who asks: the stored text is what the image said when this machine last
    /// downloaded it, and it answers any caller for 24 hours. The enricher does
    /// not check which client downloaded the image, so a caller must pass one
    /// that sends no login: `nab fetch` downloads page images without the
    /// browser cookies it sends for the page (they go on the page request
    /// only), so today no login-only text reaches this cache.
    fn url_ref_path(&self, url: &str) -> Option<PathBuf> {
        self.cache_dir
            .as_ref()
            .map(|dir| dir.join(format!("url-{}.ref", hex_sha256(url.as_bytes()))))
    }

    /// Text for `url` via its pointer file, or `None` (missing, expired,
    /// malformed, or its text file gone or stale). Never errors: the caller
    /// then takes the normal download path.
    fn read_url_ref(&self, url: &str) -> Option<String> {
        let path = self.url_ref_path(url)?;
        let meta = std::fs::metadata(&path).ok()?;
        // A ref is exactly 64 bytes; check before reading anything.
        if !meta.is_file() || meta.len() != 64 {
            return None;
        }
        let age = SystemTime::now()
            .duration_since(meta.modified().ok()?)
            .ok()?;
        if age > URL_REF_TTL {
            return None;
        }
        let hash = std::fs::read_to_string(&path).ok()?;
        // The hash becomes a file name: accept only hex characters.
        if !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        read_cache(&self.cache_dir.as_ref()?.join(format!("{hash}.txt")))
    }

    /// Point `url` at the content hash whose text is already on disk.
    fn write_url_ref(&self, url: &str, hash: &str) {
        let Some(path) = self.url_ref_path(url) else {
            return;
        };
        if let Err(e) = write_atomic(&path, hash.as_bytes()) {
            tracing::debug!("OCR URL ref write failed: {e}");
        }
    }
}

/// Why an image was skipped, for the debug log: the size-cap refusal says so
/// (its text names the cap and no URL); any other failure gets a fixed line,
/// because its own text can quote the image's URL.
fn skip_reason(error: &anyhow::Error) -> String {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<crate::http_client::BodyTooLarge>())
        .map_or_else(
            || "the image could not be fetched or read".to_owned(),
            ToString::to_string,
        )
}

/// Write `bytes` to `path` through a same-directory temp file and a rename, so
/// a concurrent reader never sees a half-written file. The temp file has a random
/// name and is created exclusively, so no one can pre-place a file or link at it.
fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.persist(path).map(|_| ()).map_err(|e| e.error)
}

// ─── Picture references ───────────────────────────────────────────────────────

/// The address of every picture `markdown` references, resolved against
/// `page_url`, each once, in document order. Only http(s): a `data:` picture
/// has no address to fetch.
fn picture_urls(markdown: &str, page_url: &str) -> Vec<String> {
    let base = url::Url::parse(page_url).ok();
    let spans = ImageSpans::new(markdown);
    let mut seen = std::collections::HashSet::new();
    let mut urls = Vec::new();
    let mut i = 0;
    while i < spans.chars.len() {
        let Some(span) = spans.image_at(i) else {
            i += 1;
            continue;
        };
        let reference: String = spans.chars[span.url].iter().collect();
        if let Some(url) = resolve_url(&reference, base.as_ref())
            && (url.starts_with("http://") || url.starts_with("https://"))
            && seen.insert(url.clone())
        {
            urls.push(url);
        }
        i = span.end;
    }
    urls
}

/// Resolve a potentially-relative `src` against the page's base URL.
fn resolve_url(src: &str, base: Option<&url::Url>) -> Option<String> {
    if src.starts_with("http://") || src.starts_with("https://") {
        return Some(src.to_string());
    }
    let base = base?;
    base.join(src).ok().map(|u| u.to_string())
}

// ─── Markdown annotation ──────────────────────────────────────────────────────

/// `true` when `markdown` has at least one image reference that
/// [`FetchOcrEnricher::describe_pictures`] could annotate: `![alt](url)` with a
/// non-empty URL. Without one, OCR text could never reach the output. A stray
/// `![` or a reference-style `![alt][id]` does not count.
fn markdown_has_image_reference(markdown: &str) -> bool {
    let spans = ImageSpans::new(markdown);
    (0..spans.chars.len()).any(|start| spans.image_at(start).is_some())
}

/// Image-span finder shared by the annotator and [`markdown_has_image_reference`]
/// so they cannot disagree. Two passes over the characters build lookup tables,
/// after which [`ImageSpans::image_at`] is O(1): the cost stays linear in the
/// Markdown even when it is full of unmatched `![`.
struct ImageSpans {
    chars: Vec<char>,
    /// For each `[`: index of its matching `]`, or `usize::MAX` if unmatched.
    bracket_close: Vec<usize>,
    /// For each index `i`: first index `>= i` holding `)` or whitespace (or `n`).
    next_url_stop: Vec<usize>,
    /// For each index `i`: first index `>= i` holding `)` (or `n`).
    next_paren: Vec<usize>,
    /// Whether the character is in a fenced code block, which shows no picture.
    in_code: Vec<bool>,
}

/// An image span found by [`ImageSpans::image_at`], as char indices.
struct ImageSpan {
    url: std::ops::Range<usize>,
    end: usize,
}

impl ImageSpans {
    fn new(markdown: &str) -> Self {
        let chars: Vec<char> = markdown.chars().collect();
        let n = chars.len();

        let mut bracket_close = vec![usize::MAX; n];
        let mut open = Vec::new();
        for (i, &c) in chars.iter().enumerate() {
            match c {
                '[' => open.push(i),
                ']' => {
                    if let Some(opened) = open.pop() {
                        bracket_close[opened] = i;
                    }
                }
                _ => {}
            }
        }

        let mut next_url_stop = vec![n; n + 1];
        let mut next_paren = vec![n; n + 1];
        for i in (0..n).rev() {
            next_paren[i] = if chars[i] == ')' {
                i
            } else {
                next_paren[i + 1]
            };
            next_url_stop[i] = if chars[i] == ')' || chars[i].is_whitespace() {
                i
            } else {
                next_url_stop[i + 1]
            };
        }

        let mut in_code = Vec::with_capacity(n);
        let mut open_fence = None;
        for line in markdown.split_inclusive('\n') {
            // A code block in a list is indented with it.
            let text = line.trim_start();
            let was_open = open_fence.is_some();
            match open_fence {
                Some(open) if closes_fence(text, open) => open_fence = None,
                None => open_fence = opens_fence(text),
                Some(_) => {}
            }
            let code = was_open || open_fence.is_some();
            in_code.extend(std::iter::repeat_n(code, line.chars().count()));
        }

        Self {
            chars,
            bracket_close,
            next_url_stop,
            next_paren,
            in_code,
        }
    }

    /// The image `![alt](url ...)` starting at char index `start`, if any.
    ///
    /// The alt text runs to the `]` matching the `[` after the `!`; the URL runs
    /// to the first whitespace or `)` and must be non-empty; an optional title
    /// is skipped up to the closing `)`.
    fn image_at(&self, start: usize) -> Option<ImageSpan> {
        let n = self.chars.len();
        if start + 1 >= n
            || self.chars[start] != '!'
            || self.chars[start + 1] != '['
            || self.in_code[start]
        {
            return None;
        }
        let close = *self.bracket_close.get(start + 1)?;
        if close == usize::MAX || close + 1 >= n || self.chars[close + 1] != '(' {
            return None;
        }
        let url_start = close + 2;
        let url_end = self.next_url_stop[url_start];
        if url_end <= url_start || url_end >= n {
            return None;
        }
        let paren = self.next_paren[url_end];
        let end = if paren < n { paren + 1 } else { n };
        Some(ImageSpan {
            url: url_start..url_end,
            end,
        })
    }
}

/// Insert `[Image: <text>]` annotations into `markdown` for every image
/// whose URL, resolved against `page_url`, appears in `ocr_results`.
///
/// Handles the common markdown image patterns:
/// - `![alt](url)` — inserts ` [Image: text]` after the closing `)`
/// - `![alt](url "title")` — same
fn annotate_markdown_images(
    markdown: &str,
    page_url: &str,
    ocr_results: &HashMap<String, String>,
) -> String {
    let base = url::Url::parse(page_url).ok();
    // The pattern we look for is: `![` ... `](` <url> [optional "title"] `)`,
    // found by the same span finder the OCR guard uses.
    let mut output = String::with_capacity(markdown.len() + ocr_results.len() * 40);
    let spans = ImageSpans::new(markdown);
    let n = spans.chars.len();
    let mut i = 0;

    while i < n {
        if let Some(span) = spans.image_at(i) {
            // Write the original image syntax verbatim.
            output.extend(&spans.chars[i..span.end]);
            // Append annotation if we have OCR text for this URL.
            let url: String = spans.chars[span.url].iter().collect();
            if let Some(text) =
                resolve_url(&url, base.as_ref()).and_then(|url| ocr_results.get(&url))
            {
                let clean = text.replace('\n', " ");
                let _ = write!(output, " [Image: {clean}]");
            }
            i = span.end;
            continue;
        }
        output.push(spans.chars[i]);
        i += 1;
    }

    output
}

// ─── Cache helpers ────────────────────────────────────────────────────────────

/// Compute the hex-encoded SHA-256 of `bytes`.
fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)
}

/// Return the standard OCR cache directory for this platform.
fn default_cache_dir() -> Result<PathBuf> {
    let base = dirs::data_local_dir()
        .or_else(dirs::home_dir)
        .ok_or_else(|| anyhow::anyhow!("cannot determine home directory"))?;
    Ok(base.join("nab/cache/ocr"))
}

/// The cache directory to use, given what [`default_cache_dir`] found. Without a
/// home directory there is no cache: a fixed path in the shared temp directory
/// could be created first by another local user, and recognising each image
/// again costs only time.
fn cache_dir_choice(found: Result<PathBuf>) -> Option<PathBuf> {
    found.ok()
}

/// Read from cache if the file exists and is younger than `CACHE_TTL_SECS`.
///
/// Returns `None` on any error (missing file, stale, I/O error).
fn read_cache(path: &std::path::Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?;
    let age = SystemTime::now().duration_since(mtime).ok()?;
    if age > Duration::from_secs(CACHE_TTL_SECS) {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

// ─── Unit tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod capped_bytes_tests;
#[cfg(all(test, unix))]
mod describe_tests;

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = "https://example.com/dir/page";

    impl FetchOcrEnricher {
        /// The texts alone, for tests that do not look at what was left unread.
        pub(super) async fn enrich_with(
            &self,
            markdown: &str,
            page_url: &str,
            source: &ImageSource<'_>,
        ) -> HashMap<String, String> {
            self.read_pictures(markdown, page_url, source).await.texts
        }
    }

    #[test]
    fn a_picture_in_a_code_block_stays_as_it_is() {
        let markdown = "```md\n![a](a.png)\n```\n\n* x\n\n      ```\n      ![a](a.png)\n      ```\n![b](b.png)\n";
        let page = "https://site.test/";
        assert_eq!(picture_urls(markdown, page), ["https://site.test/b.png"]);
        let texts = ["a", "b"].map(|n| (format!("https://site.test/{n}.png"), n.to_owned()));
        assert_eq!(
            annotate_markdown_images(markdown, page, &HashMap::from(texts)),
            markdown.replace("b.png)", "b.png) [Image: b]")
        );
    }

    #[test]
    fn picture_urls_resolves_each_reference_once_and_skips_data() {
        let markdown = "![](a.png) ![x](/b.png) ![](a.png) ![](//c.example/c.png)\n\
                        ![](data:image/png;base64,iVBORw0KGgo=) ![a long description](https://d.example/d.png)";
        assert_eq!(
            picture_urls(markdown, PAGE),
            [
                "https://example.com/dir/a.png",
                "https://example.com/b.png",
                "https://c.example/c.png",
                "https://d.example/d.png",
            ]
        );
    }

    // ── markdown_has_image_reference ─────────────────────────────────────────

    #[test]
    fn markdown_has_image_reference_needs_an_annotatable_span() {
        let with_image = ["a\n\n![](https://e.com/a.png)\n", "![alt](a.png \"title\")"];
        let without = [
            "No images, just a stray ![ here",
            "![alt][ref]\n\n[ref]: /a.png",
            "![alt]()",
            "",
        ];
        for markdown in with_image {
            assert!(markdown_has_image_reference(markdown), "{markdown}");
        }
        for markdown in without {
            assert!(!markdown_has_image_reference(markdown), "{markdown}");
        }
    }

    #[test]
    fn markdown_has_image_reference_stays_linear_on_unmatched_markers() {
        // Quadratic walkers never finish this; a linear one answers at once.
        let stray = "![".repeat(200_000);
        assert!(!markdown_has_image_reference(&stray));
        let open_urls = "![](".repeat(100_000);
        assert!(!markdown_has_image_reference(&open_urls));
    }

    #[test]
    fn annotate_markdown_keeps_nested_brackets_titles_and_multibyte_text() {
        let markdown = "é ![a [b] c](u.png \"t\") ü ![x](v.png)";
        let mut ocr = HashMap::new();
        ocr.insert("https://example.com/dir/u.png".to_string(), "U".to_string());
        ocr.insert("https://example.com/dir/v.png".to_string(), "V".to_string());
        let out = annotate_markdown_images(markdown, PAGE, &ocr);
        assert_eq!(
            out,
            "é ![a [b] c](u.png \"t\") [Image: U] ü ![x](v.png) [Image: V]"
        );
    }

    // ── annotate_markdown_images ────────────────────────────────────────────────────

    /// `annotate_markdown_images` inserts `[Image: ...]` after matched image syntax.
    #[test]
    fn annotate_markdown_inserts_ocr_annotation() {
        // GIVEN markdown with an image reference and an OCR result for that URL
        let markdown = "# Title\n\n![](https://example.com/chart.png)\n\nSome text.";
        let mut ocr = HashMap::new();
        ocr.insert(
            "https://example.com/chart.png".to_string(),
            "Q3 Revenue: $42M".to_string(),
        );
        // WHEN we annotate
        let result = annotate_markdown_images(markdown, PAGE, &ocr);
        // THEN the annotation appears inline
        assert!(
            result.contains("[Image: Q3 Revenue: $42M]"),
            "annotation missing in: {result}"
        );
        assert!(result.contains("# Title"), "original content preserved");
    }

    /// `annotate_markdown_images` leaves markdown unchanged when no OCR results match.
    #[test]
    fn annotate_markdown_leaves_no_match_unchanged() {
        // GIVEN markdown with an image not in the OCR map
        let markdown = "![alt text](https://example.com/unknown.png)";
        let ocr: HashMap<String, String> = HashMap::new();
        // WHEN annotated
        let result = annotate_markdown_images(markdown, PAGE, &ocr);
        // THEN markdown is byte-identical
        assert_eq!(result, markdown);
    }

    /// Newlines in OCR text are collapsed to spaces in the annotation.
    #[test]
    fn annotate_markdown_collapses_newlines_in_ocr_text() {
        // GIVEN OCR text with embedded newlines
        let markdown = "![](https://example.com/img.png)";
        let mut ocr = HashMap::new();
        ocr.insert(
            "https://example.com/img.png".to_string(),
            "Line one\nLine two".to_string(),
        );
        // WHEN annotated
        let result = annotate_markdown_images(markdown, PAGE, &ocr);
        // THEN newline is replaced with space
        assert!(
            result.contains("[Image: Line one Line two]"),
            "got: {result}"
        );
    }

    // ── stage budget (MIK-8234) ──────────────────────────────────────────────

    /// Answers the first OCR call, then never returns: the shape of a cold
    /// Apple Vision call blocked while the Neural Engine model compiles.
    struct StallAfterFirstEngine {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl OcrEngine for StallAfterFirstEngine {
        fn name(&self) -> &'static str {
            "stall_after_first"
        }
        fn supported_languages(&self) -> &'static [&'static str] {
            &["*"]
        }
        fn is_available(&self) -> bool {
            true
        }
        async fn ocr_image(
            &self,
            _bytes: &[u8],
        ) -> Result<crate::content::ocr::OcrResult, crate::content::ocr::OcrError> {
            if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return Ok(crate::content::ocr::OcrResult {
                    text: "first image text".to_string(),
                    language: None,
                    confidence: 1.0,
                    regions: vec![],
                });
            }
            std::future::pending().await
        }
    }

    /// Serves a distinct non-empty body per path (distinct bytes defeat the
    /// hash-keyed cache, so every image reaches the engine).
    async fn spawn_image_server() -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut req = Vec::new();
                    let mut buf = [0_u8; 1024];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        req.extend_from_slice(&buf[..n]);
                        if req.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let path = String::from_utf8_lossy(&req)
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .to_string();
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        path.len()
                    );
                    // The client drops connections at the deadline; ignore write errors.
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(path.as_bytes()).await;
                });
            }
        });
        addr
    }

    /// A stalled OCR engine must not stall the fetch: the enrichment returns
    /// within its stage budget and keeps the results it already has.
    /// Fails on 0.13.1 by the 10 s test timeout (the stage had no deadline).
    #[tokio::test]
    async fn enrich_images_keeps_partial_results_when_engine_stalls_on_fixture() {
        // GIVEN the daniel.haxx.se page whose images stalled Vision (MIK-8234),
        // with its image origins pointed at a local server
        let addr = spawn_image_server().await;
        let local = format!("http://{addr}");
        let html = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/ocr_stall_daniel_haxx_se.html"
        ))
        .expect("fixture")
        .replace("https://daniel.haxx.se", &local)
        .replace("https://secure.gravatar.com", &local);
        let markdown = html
            .split("src=\"")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .map(|src| format!("![]({src})\n"))
            .collect::<Vec<_>>()
            .concat();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cache = tempfile::tempdir().expect("tempdir");
        let enricher = FetchOcrEnricher::with_engine_and_cache(
            Arc::new(StallAfterFirstEngine {
                calls: Arc::clone(&calls),
            }),
            cache.path().to_path_buf(),
        );
        let client = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
            .no_proxy()
            .build()
            .expect("client");

        // WHEN the OCR stage runs and the second image never finishes
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            enricher.enrich_with(
                &markdown,
                &format!("{local}/blog/"),
                &ImageSource::Plain(&client),
            ),
        )
        .await;

        // THEN it returns within the budget, with the first image's text kept
        let map =
            result.expect("the enrichment did not return within 10 s: OCR stage has no deadline");
        assert!(
            calls.load(std::sync::atomic::Ordering::SeqCst) >= 2,
            "engine reached fewer than 2 times; the stall was never exercised"
        );
        assert_eq!(map.len(), 1, "partial OCR results lost: {map:?}");
        assert!(map.values().any(|t| t == "first image text"));
        assert!(
            started.elapsed() < STALL_LIMIT + Duration::from_secs(3),
            "took {:?}",
            started.elapsed()
        );
    }

    // ── URL-keyed ref cache (MIK-11285) ──────────────────────────────────────

    type Count = Arc<std::sync::atomic::AtomicUsize>;

    fn count(c: &Count) -> usize {
        c.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Engine that counts calls and answers `text`, or never answers when `stall`.
    struct CountingEngine {
        calls: Count,
        text: &'static str,
        stall: bool,
    }

    #[async_trait::async_trait]
    impl OcrEngine for CountingEngine {
        fn name(&self) -> &'static str {
            "counting"
        }
        fn supported_languages(&self) -> &'static [&'static str] {
            &["*"]
        }
        fn is_available(&self) -> bool {
            true
        }
        async fn ocr_image(
            &self,
            _bytes: &[u8],
        ) -> Result<crate::content::ocr::OcrResult, crate::content::ocr::OcrError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.stall {
                std::future::pending::<()>().await;
            }
            Ok(crate::content::ocr::OcrResult {
                text: self.text.to_string(),
                language: None,
                confidence: 1.0,
                regions: vec![],
            })
        }
    }

    /// Local server that serves the request path as the body and counts requests.
    pub(super) async fn spawn_counting_server() -> (std::net::SocketAddr, Count) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let hits: Count = Arc::default();
        let counter = Arc::clone(&hits);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut req = Vec::new();
                    let mut buf = [0_u8; 1024];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        req.extend_from_slice(&buf[..n]);
                        if req.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&req).into_owned();
                    let path = req.split_whitespace().nth(1).unwrap_or("/");
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{path}",
                        path.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                });
            }
        });
        (addr, hits)
    }

    struct Rig {
        enricher: FetchOcrEnricher,
        cache: tempfile::TempDir,
        engine_calls: Count,
        http_hits: Count,
        url: String,
        markdown: String,
        client: reqwest::Client,
    }

    async fn rig(text: &'static str, stall: bool) -> Rig {
        let (addr, http_hits) = spawn_counting_server().await;
        let url = format!("http://{addr}/a.png");
        let engine_calls: Count = Arc::default();
        let cache = tempfile::tempdir().expect("tempdir");
        let enricher = FetchOcrEnricher::with_engine_and_cache(
            Arc::new(CountingEngine {
                calls: Arc::clone(&engine_calls),
                text,
                stall,
            }),
            cache.path().to_path_buf(),
        );
        let client = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
            .no_proxy()
            .build()
            .expect("client");
        let markdown = format!("![]({url})");
        Rig {
            enricher,
            cache,
            engine_calls,
            http_hits,
            url,
            markdown,
            client,
        }
    }

    impl Rig {
        async fn fetch(&self) -> HashMap<String, String> {
            self.enricher
                .enrich_with(
                    &self.markdown,
                    "http://unused.invalid/",
                    &ImageSource::Plain(&self.client),
                )
                .await
        }
        fn ref_path(&self) -> PathBuf {
            let key = hex_sha256(self.url.as_bytes());
            self.cache.path().join(format!("url-{key}.ref"))
        }
        fn txt_path(&self) -> PathBuf {
            // The test server's body is the request path.
            let hash = hex_sha256(b"/a.png");
            self.cache.path().join(format!("{hash}.txt"))
        }
    }

    /// The second fetch of the same image URL makes no request and no engine call.
    #[tokio::test]
    async fn second_fetch_of_same_url_skips_download_and_engine() {
        let r = rig("hello", false).await;
        let first = r.fetch().await;
        assert_eq!((count(&r.http_hits), count(&r.engine_calls)), (1, 1));
        assert!(r.ref_path().exists(), "no URL ref written");
        let second = r.fetch().await;
        assert_eq!(second, first);
        assert_eq!(first.get(&r.url).map(String::as_str), Some("hello"));
        assert_eq!(count(&r.http_hits), 1, "second fetch downloaded again");
        assert_eq!(count(&r.engine_calls), 1, "second fetch ran the engine");
    }

    /// MIK-11450 UPB.4 (PR 483): the pointer is keyed by the image URL alone, so
    /// a later fetch of the same URL is answered from it whatever client (and so
    /// whatever cookies) makes that fetch: the stated limit, pinned here.
    #[tokio::test]
    async fn a_fresh_url_ref_answers_a_fetch_made_with_a_different_client() {
        let r = rig("hello", false).await;
        let first = r.fetch().await;
        assert_eq!(
            first.get(&r.url).map(String::as_str),
            Some("hello"),
            "the first fetch gave no text, so the comparison below proves nothing"
        );
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::COOKIE,
            reqwest::header::HeaderValue::from_static("session=other"),
        );
        let other = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
            .no_proxy()
            .default_headers(headers)
            .build()
            .expect("client");
        let second = r
            .enricher
            .enrich_with(
                &r.markdown,
                "http://unused.invalid/",
                &ImageSource::Plain(&other),
            )
            .await;
        assert_eq!(second, first);
        assert_eq!(count(&r.http_hits), 1, "the other client downloaded again");
    }

    /// A ref older than 24 h is ignored: the image is downloaded again.
    #[tokio::test]
    async fn url_ref_older_than_24h_downloads_again() {
        let r = rig("hello", false).await;
        r.fetch().await;
        let f = std::fs::File::options()
            .write(true)
            .open(r.ref_path())
            .expect("ref file exists after first fetch");
        f.set_modified(SystemTime::now() - Duration::from_hours(25))
            .expect("set_modified");
        drop(f);
        let again = r.fetch().await;
        assert_eq!(again.get(&r.url).map(String::as_str), Some("hello"));
        assert_eq!(count(&r.http_hits), 2, "expired ref still short-circuited");
    }

    /// Ref present but its text file gone: fall through, download, rewrite.
    #[tokio::test]
    async fn url_ref_without_text_file_falls_through_and_rewrites() {
        let r = rig("hello", false).await;
        r.fetch().await;
        assert!(r.ref_path().exists(), "no URL ref written");
        std::fs::remove_file(r.txt_path()).expect("remove txt");
        let again = r.fetch().await;
        assert_eq!(again.get(&r.url).map(String::as_str), Some("hello"));
        assert_eq!(count(&r.http_hits), 2);
        assert!(r.txt_path().exists(), "text file not rewritten");
    }

    /// A corrupt ref falls through to the normal path and is replaced by a valid one.
    #[tokio::test]
    async fn corrupt_url_ref_falls_through_and_is_repaired() {
        let r = rig("hello", false).await;
        std::fs::write(r.ref_path(), "../../etc/passwd").expect("write corrupt ref");
        let got = r.fetch().await;
        assert_eq!(got.get(&r.url).map(String::as_str), Some("hello"));
        assert_eq!(count(&r.http_hits), 1);
        let fixed = std::fs::read_to_string(r.ref_path()).expect("ref");
        assert_eq!(fixed, hex_sha256(b"/a.png"), "corrupt ref not repaired");
    }

    /// An engine that stalls past the budget leaves no files; the next fetch downloads again.
    #[tokio::test]
    async fn engine_stall_writes_no_ref_or_text() {
        let r = rig("never", true).await;
        let got = r.fetch().await;
        assert!(got.is_empty());
        assert_eq!(count(&r.engine_calls), 1, "engine was never reached");
        let files = std::fs::read_dir(r.cache.path()).expect("dir").count();
        assert_eq!(files, 0, "a timed-out call wrote cache files");
        r.fetch().await;
        assert_eq!(count(&r.http_hits), 2, "stalled image was not retried");
    }

    /// An image with no recognised text is remembered: no request on the second fetch.
    #[tokio::test]
    async fn empty_text_image_makes_no_request_on_second_fetch() {
        let r = rig("", false).await;
        assert!(r.fetch().await.is_empty());
        assert!(r.fetch().await.is_empty());
        assert_eq!(count(&r.http_hits), 1, "empty-text image downloaded again");
        assert_eq!(count(&r.engine_calls), 1);
    }

    /// Engine that fails at once.
    struct FailEngine;

    #[async_trait::async_trait]
    impl OcrEngine for FailEngine {
        fn name(&self) -> &'static str {
            "fail"
        }
        fn supported_languages(&self) -> &'static [&'static str] {
            &["*"]
        }
        fn is_available(&self) -> bool {
            true
        }
        async fn ocr_image(
            &self,
            _bytes: &[u8],
        ) -> Result<crate::content::ocr::OcrResult, crate::content::ocr::OcrError> {
            Err(crate::content::ocr::OcrError::Framework("boom".into()))
        }
    }

    /// An engine error that arrives in time must not cache anything.
    #[tokio::test]
    async fn engine_error_writes_no_ref_or_text() {
        let mut r = rig("x", false).await;
        r.enricher = FetchOcrEnricher::with_engine_and_cache(
            Arc::new(FailEngine),
            r.cache.path().to_path_buf(),
        );
        assert!(r.fetch().await.is_empty());
        assert_eq!(count(&r.http_hits), 1, "engine was never reached");
        assert_eq!(std::fs::read_dir(r.cache.path()).expect("dir").count(), 0);
    }

    /// A fresh ref whose text file passed the 30 d TTL falls through.
    #[tokio::test]
    async fn fresh_ref_with_expired_text_downloads_again() {
        let r = rig("hello", false).await;
        r.fetch().await;
        let f = std::fs::File::options()
            .write(true)
            .open(r.txt_path())
            .expect("txt exists");
        f.set_modified(SystemTime::now() - Duration::from_hours(744))
            .expect("set_modified");
        drop(f);
        assert_eq!(r.fetch().await.len(), 1);
        assert_eq!(count(&r.http_hits), 2);
    }

    /// A ref that is not valid UTF-8 falls through without a panic.
    #[tokio::test]
    async fn non_utf8_url_ref_falls_through() {
        let r = rig("hello", false).await;
        std::fs::write(r.ref_path(), [0xff_u8; 64]).expect("write");
        assert_eq!(r.fetch().await.len(), 1);
        assert_eq!(count(&r.http_hits), 1);
    }

    /// A 64-byte ref that is not hex falls through even when a file of that
    /// name exists (the check, not the length, must reject it).
    #[tokio::test]
    async fn non_hex_64_byte_url_ref_falls_through() {
        let r = rig("hello", false).await;
        let bad = "g".repeat(64);
        std::fs::write(r.ref_path(), &bad).expect("write ref");
        std::fs::write(r.cache.path().join(format!("{bad}.txt")), "poison").expect("seed");
        let got = r.fetch().await;
        assert_eq!(got.get(&r.url).map(String::as_str), Some("hello"));
        assert_eq!(count(&r.http_hits), 1);
    }

    /// An old content-cache entry gains a ref on a hit (no OCR), after which
    /// the next fetch makes no request.
    #[tokio::test]
    async fn content_cache_hit_gains_url_ref() {
        let r = rig("unused", false).await;
        std::fs::write(r.txt_path(), "old entry").expect("seed txt");
        assert_eq!(
            r.fetch().await.get(&r.url).map(String::as_str),
            Some("old entry")
        );
        assert_eq!(count(&r.engine_calls), 0);
        assert!(r.ref_path().exists(), "hit did not write a ref");
        r.fetch().await;
        assert_eq!(count(&r.http_hits), 1);
    }

    // ── cache helpers ────────────────────────────────────────────────────────

    /// Stale cache files (older than TTL) are not returned.
    #[test]
    fn read_cache_returns_none_for_stale_file() {
        use std::io::Write;
        // GIVEN a temp file with mtime forced to >30 days ago
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("stale.txt");
        let mut f = std::fs::File::create(&path).expect("create");
        f.write_all(b"cached text").expect("write");
        // Set mtime to 31 days ago via std (stable since Rust 1.75).
        let old_time = SystemTime::now() - Duration::from_hours(744);
        f.set_modified(old_time).expect("set_modified");
        drop(f);
        // WHEN read
        let result = read_cache(&path);
        // THEN None (stale)
        assert!(
            result.is_none(),
            "expected None for stale cache, got: {result:?}"
        );
    }

    /// Fresh cache files are returned.
    #[test]
    fn read_cache_returns_content_for_fresh_file() {
        use std::io::Write;
        // GIVEN a recently-written temp file
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fresh.txt");
        let mut f = std::fs::File::create(&path).expect("create");
        f.write_all(b"recognized text").expect("write");
        drop(f);
        // WHEN read
        let result = read_cache(&path);
        // THEN content is returned
        assert_eq!(result.as_deref(), Some("recognized text"));
    }

    // ── no shared or guessable paths (MIK-11454) ─────────────────────────────

    /// Without a home directory there is no cache: never a fixed path in the
    /// shared temp directory, which another local user could create first.
    #[test]
    fn no_default_cache_dir_means_no_cache_not_a_shared_path() {
        let found: Result<PathBuf> = Err(anyhow::anyhow!("cannot determine home directory"));
        assert_eq!(cache_dir_choice(found), None);
    }

    #[test]
    fn a_found_cache_dir_is_used_as_it_is() {
        let dir = PathBuf::from("/home/u/.local/share/nab/cache/ocr");
        assert_eq!(cache_dir_choice(Ok(dir.clone())), Some(dir));
    }

    /// With no cache every fetch downloads and recognises again, and still works.
    #[tokio::test]
    async fn an_enricher_without_a_cache_still_recognises_every_time() {
        let (addr, http_hits) = spawn_counting_server().await;
        let url = format!("http://{addr}/a.png");
        let engine_calls: Count = Arc::default();
        let enricher = FetchOcrEnricher {
            engine: Arc::new(CountingEngine {
                calls: Arc::clone(&engine_calls),
                text: "hello",
                stall: false,
            }),
            cache_dir: None,
            describing: Describing::Off,
        };
        let client = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
            .no_proxy()
            .build()
            .expect("client");
        let markdown = format!("![]({url})");
        for _ in 0..2 {
            let got = enricher
                .enrich_with(
                    &markdown,
                    "http://unused.invalid/",
                    &ImageSource::Plain(&client),
                )
                .await;
            assert_eq!(got.get(&url).map(String::as_str), Some("hello"));
        }
        assert_eq!((count(&http_hits), count(&engine_calls)), (2, 2));
    }

    /// The temp file of an atomic write has a name nobody can predict: a symlink
    /// planted at every name the process id could have produced must not redirect
    /// the write.
    #[cfg(unix)]
    #[test]
    fn write_atomic_ignores_planted_process_id_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("x.txt");
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "keep").expect("victim");
        for seq in 0..256 {
            let planted = target.with_extension(format!("tmp{}-{seq}", std::process::id()));
            std::os::unix::fs::symlink(&victim, planted).expect("plant");
        }
        write_atomic(&target, b"new").expect("write");
        assert_eq!(std::fs::read_to_string(&victim).expect("victim"), "keep");
        assert_eq!(std::fs::read_to_string(&target).expect("target"), "new");
    }

    // ── real Vision engine (MIK-11285) ───────────────────────────────────────

    /// The real Apple Vision engine turns a text image, served over HTTP and
    /// found through the enrich path, into an `[Image: ...]` annotation.
    #[cfg(target_os = "macos")]
    #[ignore = "live: real Apple Vision engine"]
    #[tokio::test]
    async fn real_vision_text_image_reaches_markdown_annotation() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let png = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/ocr/release-notes.png"
        ))
        .expect("fixture");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let png = png.clone();
                tokio::spawn(async move {
                    let mut buf = [0_u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        png.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&png).await;
                });
            }
        });

        let cache = tempfile::tempdir().expect("tempdir");
        let enricher = FetchOcrEnricher::with_engine_and_cache(
            Arc::new(crate::content::ocr::AppleVisionEngine::new()),
            cache.path().to_path_buf(),
        );
        let client = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
            .no_proxy()
            .build()
            .expect("client");
        let base = format!("http://{addr}/");
        let markdown = "News\n\n![](/banner.png)\n";

        let started = std::time::Instant::now();
        let ocr = enricher
            .enrich_with(markdown, &base, &ImageSource::Plain(&client))
            .await;
        let annotated = annotate_markdown_images(markdown, &base, &ocr);
        println!(
            "vision call took {:?}; output: {annotated}",
            started.elapsed()
        );

        let lower = annotated.to_lowercase();
        assert!(
            lower.contains("[image:") && lower.contains("curl 8.20"),
            "no [Image: ...] annotation with the banner text: {annotated}"
        );
    }

    // ── describe_pictures (MIK-11415 site 2) ─────────────────────────────

    /// What an image request through the proxy fixture is answered with, by
    /// the request target the client sent.
    type Reply = fn(&str) -> Vec<u8>;

    fn reply_200(body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    /// A proxy standing in for the image hosts: it answers each request with
    /// `reply(target)` and records every request line.
    async fn image_proxy(
        reply: Reply,
    ) -> (std::net::SocketAddr, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let record = Arc::clone(&lines);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let record = Arc::clone(&record);
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut chunk = [0_u8; 512];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let text = String::from_utf8_lossy(&head).into_owned();
                    let line = text.lines().next().unwrap_or_default().to_owned();
                    let target = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
                    record.lock().unwrap().push(line);
                    let _ = stream.write_all(&reply(&target)).await;
                });
            }
        });
        (addr, lines)
    }

    /// The bytes an engine was given, one entry per image.
    type SeenBytes = Arc<std::sync::Mutex<Vec<Vec<u8>>>>;

    /// An engine that keeps the bytes it was given.
    struct RecordingEngine {
        seen: SeenBytes,
    }

    #[async_trait::async_trait]
    impl OcrEngine for RecordingEngine {
        fn name(&self) -> &'static str {
            "recording"
        }
        fn supported_languages(&self) -> &'static [&'static str] {
            &["*"]
        }
        fn is_available(&self) -> bool {
            true
        }
        async fn ocr_image(
            &self,
            bytes: &[u8],
        ) -> Result<crate::content::ocr::OcrResult, crate::content::ocr::OcrError> {
            self.seen.lock().unwrap().push(bytes.to_vec());
            Ok(crate::content::ocr::OcrResult {
                text: "image text".to_string(),
                language: None,
                confidence: 1.0,
                regions: vec![],
            })
        }
    }

    const CAP: usize = crate::ssrf::DEFAULT_MAX_BODY_SIZE;

    /// An enricher with a recording engine, an empty cache, and a guarded
    /// client whose requests go through `proxy` (so the image hosts here are
    /// public address literals the policy allows, and the proxy answers).
    fn checked_rig(
        proxy: std::net::SocketAddr,
        redirects: crate::http_client::Redirects,
    ) -> (
        FetchOcrEnricher,
        SeenBytes,
        crate::http_client::AcceleratedClient,
        tempfile::TempDir,
    ) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let cache = tempfile::tempdir().expect("tempdir");
        let enricher = FetchOcrEnricher::with_engine_and_cache(
            Arc::new(RecordingEngine {
                seen: Arc::clone(&seen),
            }),
            cache.path().to_path_buf(),
        );
        let client = crate::http_client::AcceleratedClient::new_guarded(
            crate::ssrf::SsrfPolicy::deny_all(),
            redirects,
            &crate::http_client::Route::Proxy(format!("http://{proxy}")),
        )
        .expect("guarded client");
        (enricher, seen, client, cache)
    }

    fn page(src: &str) -> String {
        format!("![]({src})")
    }

    /// An allowed image is fetched once, and the engine gets its exact bytes.
    #[tokio::test]
    async fn the_checked_enricher_fetches_an_allowed_image_once() {
        let (proxy, lines) = image_proxy(|_| reply_200(b"PNGBYTES")).await;
        let (enricher, seen, client, _cache) =
            checked_rig(proxy, crate::http_client::Redirects::Follow);
        let url = "http://93.184.216.34/a.png";
        let map = enricher
            .enrich_with(
                &page(url),
                "http://unused.invalid/",
                &ImageSource::Checked(&client),
            )
            .await;
        assert_eq!(map.get(url).map(String::as_str), Some("image text"));
        assert_eq!(lines.lock().unwrap().len(), 1);
        assert_eq!(*seen.lock().unwrap(), vec![b"PNGBYTES".to_vec()]);
    }

    /// A body of exactly the cap is read whole; one byte more is skipped.
    /// RED before (second half): the unchecked client buffers it all.
    #[tokio::test]
    async fn the_checked_enricher_caps_an_image_at_the_body_limit() {
        let (proxy, _lines) = image_proxy(|target| {
            if target.ends_with("/exact.png") {
                reply_200(&vec![7_u8; CAP])
            } else {
                reply_200(&vec![7_u8; CAP + 1])
            }
        })
        .await;
        let (enricher, seen, client, _cache) =
            checked_rig(proxy, crate::http_client::Redirects::Follow);
        let exact = "http://93.184.216.34/exact.png";
        let over = "http://93.184.216.35/over.png";
        let map = enricher
            .enrich_with(
                &page(exact),
                "http://unused.invalid/",
                &ImageSource::Checked(&client),
            )
            .await;
        assert_eq!(map.len(), 1, "the image of exactly the cap: {map:?}");
        assert_eq!(seen.lock().unwrap()[0].len(), CAP);
        let map = enricher
            .enrich_with(
                &page(over),
                "http://unused.invalid/",
                &ImageSource::Checked(&client),
            )
            .await;
        assert!(map.is_empty(), "one byte over the cap was recognised");
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "the engine saw the cut image"
        );
    }

    /// An image whose first URL the policy denies (an address literal) is never
    /// requested. A name is the proxy's to resolve: it is not looked up here.
    /// RED before: the unchecked client sends it to the proxy.
    #[tokio::test]
    async fn the_checked_enricher_requests_nothing_for_a_denied_first_url() {
        let src = "http://10.0.0.1/a.png";
        let (proxy, lines) = image_proxy(|_| reply_200(b"PNG")).await;
        let (enricher, seen, client, _cache) =
            checked_rig(proxy, crate::http_client::Redirects::Follow);
        let map = enricher
            .enrich_with(
                &page(src),
                "http://unused.invalid/",
                &ImageSource::Checked(&client),
            )
            .await;
        assert!(map.is_empty(), "{src}: {map:?}");
        assert!(
            lines.lock().unwrap().is_empty(),
            "{src}: a request went out"
        );
        assert!(seen.lock().unwrap().is_empty(), "{src}: engine reached");
    }

    /// An allowed image that redirects to a denied destination: only the
    /// first request goes out. GUARD (the hop check already held).
    #[tokio::test]
    async fn the_checked_enricher_does_not_follow_a_redirect_to_a_denied_host() {
        let (proxy, lines) = image_proxy(|_| {
            b"HTTP/1.1 302 Found\r\nLocation: http://10.0.0.9/b.png\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        })
        .await;
        let (enricher, _seen, client, _cache) =
            checked_rig(proxy, crate::http_client::Redirects::Follow);
        let map = enricher
            .enrich_with(
                &page("http://93.184.216.34/a.png"),
                "http://unused.invalid/",
                &ImageSource::Checked(&client),
            )
            .await;
        assert!(map.is_empty(), "{map:?}");
        assert_eq!(lines.lock().unwrap().len(), 1);
    }

    /// With a client built for `--no-redirect`, a redirect to an allowed
    /// image is not followed either. GUARD on the stub, RED on a version that
    /// takes the default redirect count.
    #[tokio::test]
    async fn the_checked_enricher_honours_a_no_redirect_client() {
        let (proxy, lines) = image_proxy(|_| {
            b"HTTP/1.1 302 Found\r\nLocation: http://93.184.216.35/b.png\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        })
        .await;
        let (enricher, _seen, client, _cache) =
            checked_rig(proxy, crate::http_client::Redirects::NoFollow);
        let map = enricher
            .enrich_with(
                &page("http://93.184.216.34/a.png"),
                "http://unused.invalid/",
                &ImageSource::Checked(&client),
            )
            .await;
        assert!(map.is_empty(), "{map:?}");
        assert_eq!(lines.lock().unwrap().len(), 1, "the redirect was followed");
    }

    /// A non-success status skips the image (the engine is not reached).
    #[tokio::test]
    async fn the_checked_enricher_skips_an_image_answered_with_an_error_status() {
        let (proxy, lines) = image_proxy(|_| {
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        })
        .await;
        let (enricher, seen, client, _cache) =
            checked_rig(proxy, crate::http_client::Redirects::Follow);
        let map = enricher
            .enrich_with(
                &page("http://93.184.216.34/gone.png"),
                "http://unused.invalid/",
                &ImageSource::Checked(&client),
            )
            .await;
        assert!(map.is_empty(), "{map:?}");
        assert_eq!(lines.lock().unwrap().len(), 1);
        assert!(seen.lock().unwrap().is_empty());
    }

    /// A server that accepts and never answers cannot hold the stage past its
    /// budget: the whole checked call (lookup, connect, body) is dropped at
    /// the stage deadline.
    #[tokio::test]
    async fn the_checked_enricher_returns_within_the_stage_budget_on_a_silent_server() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let proxy = listener.local_addr().expect("addr");
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        let held = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                held.push(stream);
            }
        });
        let (enricher, seen, client, _cache) =
            checked_rig(proxy, crate::http_client::Redirects::Follow);
        let started = std::time::Instant::now();
        let outer = STALL_LIMIT + Duration::from_secs(5);
        let markdown = page("http://93.184.216.34/slow.png");
        let out = tokio::time::timeout(
            outer,
            enricher.describe_pictures(&markdown, "http://unused.invalid/", &client),
        )
        .await
        .expect("the stage did not return inside the outer deadline");
        held.abort();
        assert!(
            accepted.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "the request never reached the proxy: the stage was cut by an early failure"
        );
        assert!(seen.lock().unwrap().is_empty());
        assert_eq!(
            out,
            format!("{markdown}\n\n[1 of the page's pictures not read: time limit]\n")
        );
        assert!(
            started.elapsed() < STALL_LIMIT + Duration::from_secs(3),
            "took {:?}",
            started.elapsed()
        );
    }

    /// A redirect to an allowed image IS followed: two requests reach the
    /// proxy and the engine gets the bytes of the second. Keeps the two
    /// refusal tests honest (a version that follows nothing fails here).
    #[tokio::test]
    async fn the_checked_enricher_follows_a_redirect_to_an_allowed_image() {
        let (proxy, lines) = image_proxy(|target| {
            if target.contains("93.184.216.34") {
                b"HTTP/1.1 302 Found\r\nLocation: http://93.184.216.35/b.png\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            } else {
                reply_200(b"SECONDHOP")
            }
        })
        .await;
        let (enricher, seen, client, _cache) =
            checked_rig(proxy, crate::http_client::Redirects::Follow);
        let url = "http://93.184.216.34/a.png";
        let map = enricher
            .enrich_with(
                &page(url),
                "http://unused.invalid/",
                &ImageSource::Checked(&client),
            )
            .await;
        assert_eq!(map.get(url).map(String::as_str), Some("image text"));
        assert_eq!(lines.lock().unwrap().len(), 2);
        assert_eq!(*seen.lock().unwrap(), vec![b"SECONDHOP".to_vec()]);
    }

    fn plain_client_via(proxy: std::net::SocketAddr) -> reqwest::Client {
        crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
            .proxy(reqwest::Proxy::all(format!("http://{proxy}")).expect("proxy"))
            .build()
            .expect("client")
    }

    /// Text cached for an image URL the policy now denies is returned with no
    /// request: the cache answers before the client's policy is consulted,
    /// as the method doc says. The cache is primed through the test-only plain
    /// source, the only way to store text for a denied URL.
    #[tokio::test]
    async fn the_checked_enricher_answers_a_denied_url_from_the_cache_without_a_request() {
        let (proxy, lines) = image_proxy(|_| reply_200(b"PNG")).await;
        let (enricher, _seen, checked, _cache) =
            checked_rig(proxy, crate::http_client::Redirects::Follow);
        let url = "http://10.0.0.1/a.png";
        let plain = plain_client_via(proxy);
        let primed = enricher
            .enrich_with(
                &page(url),
                "http://unused.invalid/",
                &ImageSource::Plain(&plain),
            )
            .await;
        assert_eq!(primed.len(), 1, "the cache was not primed: {primed:?}");
        assert_eq!(lines.lock().unwrap().len(), 1);
        let map = enricher
            .enrich_with(
                &page(url),
                "http://unused.invalid/",
                &ImageSource::Checked(&checked),
            )
            .await;
        assert_eq!(map.get(url).map(String::as_str), Some("image text"));
        assert_eq!(lines.lock().unwrap().len(), 1, "a second request went out");
    }

    /// Cost of the checked path (MIK-11415): how many of a page's images are
    /// FETCHED inside the stage budget, plain client against checked client.
    /// Live network, run by hand: `NAB_OCR_COST_URL=<page> cargo test --lib
    /// ocr_fetch_cost -- --ignored --nocapture`.
    #[ignore = "live: needs NAB_OCR_COST_URL and the network"]
    #[tokio::test]
    async fn ocr_fetch_cost_plain_against_checked() {
        use std::fmt::Write as _;
        let page_url = std::env::var("NAB_OCR_COST_URL").expect("NAB_OCR_COST_URL");
        // A page host may refuse a client that names no browser.
        let plain = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
            .user_agent("Mozilla/5.0 (compatible; nab-ocr-cost-test)")
            .build()
            .expect("client");
        let response = plain.get(&page_url).send().await.unwrap();
        assert!(
            response.status().is_success(),
            "the page answered {}",
            response.status()
        );
        let body = response.text().await.unwrap();
        let markdown = body
            .split("src=\"")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .fold(String::new(), |mut markdown, src| {
                let _ = writeln!(markdown, "![]({src})");
                markdown
            });
        assert!(
            markdown.contains("!["),
            "no src= found in the {} byte page body",
            body.len()
        );
        let checked = crate::http_client::AcceleratedClient::new_guarded(
            crate::ssrf::SsrfPolicy::deny_all(),
            crate::http_client::Redirects::Follow,
            &crate::http_client::Route::Direct,
        )
        .expect("guarded client");
        let candidates = picture_urls(&markdown, &page_url).len();
        for run in 1..=3 {
            let mut maps = Vec::new();
            let mut secs = Vec::new();
            for use_checked in [false, true] {
                let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
                let cache = tempfile::tempdir().expect("tempdir");
                let enricher = FetchOcrEnricher::with_engine_and_cache(
                    Arc::new(RecordingEngine {
                        seen: Arc::clone(&seen),
                    }),
                    cache.path().to_path_buf(),
                );
                let started = std::time::Instant::now();
                maps.push(if use_checked {
                    enricher
                        .enrich_with(&markdown, &page_url, &ImageSource::Checked(&checked))
                        .await
                } else {
                    enricher
                        .enrich_with(&markdown, &page_url, &ImageSource::Plain(&plain))
                        .await
                });
                secs.push(started.elapsed().as_secs_f32());
            }
            println!(
                "ocr_fetch_cost run {run}: plain={} checked={} of {candidates} candidates (seconds: plain={:.1} checked={:.1})",
                maps[0].len(),
                maps[1].len(),
                secs[0],
                secs[1]
            );
            let lost: Vec<_> = maps[0]
                .keys()
                .filter(|u| !maps[1].contains_key(*u))
                .collect();
            println!("ocr_fetch_cost run {run}: fetched by plain only: {lost:?}");
            assert!(
                !maps[0].is_empty() && !maps[1].is_empty(),
                "run {run} fetched nothing on one side: a measurement of nothing"
            );
        }
    }
}
