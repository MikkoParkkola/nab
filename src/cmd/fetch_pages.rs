//! `nab fetch URL --pages N`: a list that is spread over pages, as one list.
//!
//! The library finds the pages and joins them (`nab::content::list_pages`);
//! this file fetches them, one after the other and by the rules of robots.txt,
//! and prints the result.

use std::time::Duration;

use anyhow::Result;
use url::Url;

use nab::SafeFetchResponse;
use nab::content::list_pages::{self, Joined, Miss, Page};
use nab::content::{ContentRouter, ConversionResult};
use nab::robots::{Checked, RobotsCache, fetch_checked, no_pace};

use super::fetch::{FetchConfig, shown_budgeted};
use super::fetch_batch::{BatchRequestParams, ROBOTS_AGENT, prepare, screened_field};
use super::output::{Destination, destination_for, output_body, write_stdout_line};
use crate::OutputFormat;

/// Reads the page and up to `limit - 1` pages after it, and prints one list.
pub(super) async fn cmd_fetch_pages(cfg: &FetchConfig, limit: usize) -> Result<()> {
    if let Some(path) = cfg.output_file.as_deref()
        && destination_for(path) == Destination::File
    {
        anyhow::bail!(
            "--pages gives text, so {} was not written; use a .md name for -o",
            path.display()
        );
    }
    let params = BatchRequestParams::new(cfg);
    let run = Duration::from_hours(24);
    let robots = RobotsCache::new(run, run);
    let first = match fetch_page(&params, &robots, cfg.url.clone()).await {
        Ok(first) => first,
        Err(Miss::Refused(why) | Miss::Failed(why)) => {
            let why = screened_field(&why)?;
            anyhow::bail!("{} was not read: {why}", cfg.url);
        }
    };
    let joined = list_pages::read(
        first,
        limit,
        cfg.max_output_tokens.map(|tokens| tokens.saturating_mul(4)),
        |url| fetch_page(&params, &robots, url.into()),
        tokio::time::sleep,
    )
    .await;
    print(cfg, joined).await
}

/// One page of the list, or why there is none.
async fn fetch_page(
    params: &BatchRequestParams,
    robots: &RobotsCache,
    url: String,
) -> Result<Page, Miss> {
    let failed = |error: anyhow::Error| Miss::Failed(format!("{error:#}"));
    let (client, options) = prepare(&url, params).await.map_err(failed)?;
    let checked = fetch_checked(&client, robots, ROBOTS_AGENT, &url, options, &no_pace, None);
    let response = match checked.await.map_err(failed)? {
        Checked::Fetched(response) => response,
        Checked::Skipped { reason, .. } => return Err(Miss::Refused(reason.describe().into())),
    };
    if let Some(miss) = miss(&response) {
        return Err(miss);
    }
    let crawl_delay = robots.crawl_delay(response.url.as_str(), ROBOTS_AGENT);
    Ok(Page {
        link: links(&response),
        url: response.url,
        content_type: response.content_type,
        body: response.body,
        crawl_delay,
    })
}

/// Why an answer is not a page of the list, if it is not.
fn miss(response: &SafeFetchResponse) -> Option<Miss> {
    let status = response.status;
    if status.is_success() {
        let cut = response.truncated.then(|| response.cap_note()).flatten();
        return cut.map(Miss::Failed);
    }
    let mut why = format!("HTTP {}", status.as_u16());
    if !matches!(status.as_u16(), 401 | 403 | 429 | 451 | 503) {
        return Some(Miss::Failed(why));
    }
    if let Some(wait) = header(response, "retry-after").map(str::trim) {
        if !wait.is_empty() && wait.bytes().all(|byte| byte.is_ascii_digit()) {
            why.push_str(&format!(", asks to wait {wait} s"));
        } else if !wait.is_empty() {
            why.push_str(&format!(", asks to wait until {wait}"));
        }
    }
    Some(Miss::Refused(why))
}

/// Every `Link` header as one: a server may send each link in its own.
fn links(response: &SafeFetchResponse) -> Option<String> {
    let headers = response.headers.iter();
    let links = headers.filter(|(name, _)| name.eq_ignore_ascii_case("link"));
    let links: Vec<&str> = links.map(|(_, value)| value.as_str()).collect();
    (!links.is_empty()).then(|| links.join(", "))
}

fn header<'a>(response: &'a SafeFetchResponse, name: &str) -> Option<&'a str> {
    let mut headers = response.headers.iter();
    headers
        .find(|(its_name, _)| its_name.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

async fn print(cfg: &FetchConfig, joined: Joined) -> Result<()> {
    let page = convert(cfg, &joined).await?;
    let (markdown, screen_notice) =
        nab::security::guard_fetch_output_with_notice(&page.markdown, "cli_fetch_pages", &cfg.url)?;
    for line in super::notice_lines(&joined.still_true(page.notices)) {
        diag!("{line}");
    }
    if let Some(notice) = screen_notice {
        diag!("{notice}");
    }
    let note = screened_field(&joined.note());
    diag!("{}", note.unwrap_or_else(|_| "[note withheld]".into()));

    let shown = shown_budgeted(cfg, &markdown);
    let out = cfg.output_file.as_deref();
    if !matches!(cfg.format, OutputFormat::Json) {
        return output_body(
            &shown.markdown,
            out,
            None,
            cfg.max_body,
            Some(joined.url.as_str()),
        );
    }
    let mut output = serde_json::json!({
        "url": cfg.url,
        "markdown": shown.markdown,
        "pages": {
            "read": joined.read,
            "stopped": joined.stopped(),
            "complete": joined.complete(),
            "next": joined.shown_next(),
        },
    });
    if shown.truncated {
        output["shown_tokens"] = shown.shown_tokens.into();
        output["full_tokens"] = shown.total_tokens.into();
    }
    write_stdout_line(&serde_json::to_string(&output)?)?;
    if let Some(path) = out {
        std::fs::write(path, &shown.markdown)?;
    }
    Ok(())
}

async fn convert(cfg: &FetchConfig, joined: &Joined) -> Result<ConversionResult> {
    let mut options = cfg.html_options;
    // Data in the scripts of page 1 would stand in for the whole list.
    options.allow_spa_extraction &= joined.read == 1;
    let router = ContentRouter::with_html_options(options);
    let (body, content_type) = (joined.body.clone(), joined.content_type.clone());
    let address = joined.url.to_string();
    tokio::task::spawn_blocking(move || {
        router.convert_with_url(&body, &content_type, Some(&address))
    })
    .await?
}
