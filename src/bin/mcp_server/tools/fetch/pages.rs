// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! `fetch` with `pages`: a list that is spread over pages, as one list.

use std::fmt::Write as _;
use std::time::Duration;

use reqwest::header::{COOKIE, HeaderValue};
use rust_mcp_sdk::schema::{CallToolResult, schema_utils::CallToolError};
use tokio::time::{Instant, sleep_until, timeout_at};

use nab::content::list_pages::{self, Miss, Page};
use nab::robots::{Checked, RobotsCache, fetch_checked, no_pace};
use nab::security::guard_server_url;
use nab::{AcceleratedClient, SafeFetchConfig, SafeRequestOptions};

use super::{FetchTool, trace_fetch_classification};
use crate::helpers::{
    convert_body_async_with_options, refuse_article_landing, resolve_cookie_header, write_body_info,
};

/// How long one call reads pages: a client may give up on a call after 60 s.
pub(super) const TIME: Duration = Duration::from_secs(45);

/// `work`, unless `end` comes first; not started at all once `end` has passed.
async fn in_time<T>(end: Instant, work: impl Future<Output = Result<T, Miss>>) -> Result<T, Miss> {
    let late = || Miss::Failed("one call reads pages for at most 45 s".into());
    if Instant::now() >= end {
        return Err(late());
    }
    timeout_at(end, work).await.unwrap_or_else(|_| Err(late()))
}

impl FetchTool {
    /// Refuses what `pages` cannot be combined with.
    pub(super) fn check_pages(&self) -> Result<(), CallToolError> {
        let why = match self.pages {
            Some(0) => "`pages` is the number of pages to read: 1 or more.",
            Some(_) if self.session.is_some() => {
                "`pages` cannot be combined with `session`; `cookies` reads a list behind a login."
            }
            Some(_) if self.diff => "`pages` cannot be combined with `diff`.",
            _ => return Ok(()),
        };
        Err(CallToolError::from_message(why))
    }

    /// Reads the page and up to `limit - 1` pages after it, for `time` at most.
    pub(super) async fn run_pages(
        &self,
        client: &AcceleratedClient,
        limit: u64,
        time: Duration,
        mut output: String,
    ) -> Result<CallToolResult, CallToolError> {
        let start = Instant::now();
        let end = start + time;
        let shown = |text: &str| {
            guard_server_url(text, "mcp_fetch_pages").unwrap_or_else(|_| "[note withheld]".into())
        };
        let day = Duration::from_hours(24);
        let robots = RobotsCache::new(day, day);
        let first = self.page(client, &robots, end, self.url.clone()).await;
        let first = first.map_err(|(Miss::Refused(why) | Miss::Failed(why))| {
            CallToolError::from_message(format!("{} was not read: {}", self.url, shown(&why)))
        })?;
        refuse_article_landing(&self.url, first.url.as_str())?;
        let joined = list_pages::read(
            first,
            usize::try_from(limit).unwrap_or(usize::MAX),
            self.max_tokens
                .map(|tokens| usize::try_from(tokens.saturating_mul(4)).unwrap_or(usize::MAX)),
            |url| self.page(client, &robots, end, url.into()),
            |pause| sleep_until(end.min(Instant::now() + pause)),
        )
        .await;

        let mut options = self.html_options();
        // Data in the scripts of page 1 would stand in for the whole list.
        options.allow_spa_extraction &= joined.read == 1;
        let (body, content_type) = (&joined.body, joined.content_type.as_str());
        let page =
            convert_body_async_with_options(body, content_type, joined.url.as_str(), options)
                .await?;
        let note = shown(&joined.note());
        write_body_info(&mut output, body.len(), None);
        let _ = writeln!(output, "📚 {note}");
        let mut diagnostics = trace_fetch_classification(
            200,
            content_type,
            &nab::content::charset::decode_body(body, content_type),
            body.len(),
            &page.markdown,
            page.quality.as_ref(),
        );
        diagnostics.emptied_sections = page.emptied_sections;
        diagnostics.page_notices = joined.still_true(page.notices);
        diagnostics.page_notices.push(note);
        self.finish_fetch(
            output,
            &page.markdown,
            200,
            content_type,
            start.elapsed().as_secs_f64() * 1000.0,
            &diagnostics,
        )
    }

    /// One page of the list, or why there is none.
    async fn page(
        &self,
        client: &AcceleratedClient,
        robots: &RobotsCache,
        end: Instant,
        url: String,
    ) -> Result<Page, Miss> {
        let failed = |error: anyhow::Error| Miss::Failed(format!("{error:#}"));
        let mut headers = client.profile().await.to_headers();
        let cookies = resolve_cookie_header(&url, self.cookies.as_deref());
        if !cookies.is_empty() {
            let cookies = HeaderValue::from_str(&cookies);
            headers.insert(COOKIE, cookies.map_err(|error| failed(error.into()))?);
        }
        let options = SafeRequestOptions {
            headers,
            config: SafeFetchConfig {
                prefer_markdown: false,
                ..SafeFetchConfig::default()
            },
            ssrf_policy: self.ssrf_policy(),
            ..SafeRequestOptions::default()
        };
        let checked = fetch_checked(client, robots, "nab", &url, options, &no_pace, None);
        match in_time(end, async { checked.await.map_err(failed) }).await? {
            Checked::Fetched(response) => {
                let wait = robots.crawl_delay(response.url.as_str(), "nab");
                Page::from_response(response, wait)
            }
            Checked::Skipped { reason, .. } => Err(Miss::Refused(reason.describe().into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(fields: serde_json::Value) -> FetchTool {
        serde_json::from_value(fields).expect("a valid request")
    }

    #[tokio::test]
    async fn no_page_is_asked_for_after_the_time_is_up() {
        let list = tool(serde_json::json!({ "url": "https://list.invalid/", "pages": 3 }));
        let client = AcceleratedClient::new().expect("a client");
        let said = list.run_pages(&client, 3, Duration::ZERO, String::new());
        let said = said.await.expect_err("nothing was read").to_string();
        assert!(said.contains("at most 45 s"), "{said}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_page_that_is_too_slow_leaves_the_pages_before_it() {
        let first = Page {
            url: "https://list.invalid/lamps/".parse().expect("an address"),
            content_type: "text/html".into(),
            link: None,
            body: "<ul><li>Lamp 1</li></ul><a rel='next' href='/lamps/page/2/'>next</a>".into(),
            crawl_delay: None,
            age: None,
        };
        let start = Instant::now();
        let end = start + TIME;
        let slow = |_| in_time(end, std::future::pending());
        let joined = list_pages::read(first, 3, None, slow, tokio::time::sleep).await;
        assert_eq!((joined.read, start.elapsed()), (1, TIME));
        let said = joined.note();
        assert!(said.contains("at most 45 s"), "{said}");
        assert!(said.contains("/lamps/page/2/"), "{said}");
    }

    #[test]
    fn what_pages_cannot_do_is_refused() {
        let refusal = |mut fields: serde_json::Value| {
            fields["url"] = "https://list.invalid/".into();
            tool(fields).check_pages().err().map(|why| why.to_string())
        };
        assert_eq!(refusal(serde_json::json!({ "pages": 2 })), None);
        assert_eq!(refusal(serde_json::json!({ "session": "a" })), None);
        for (fields, names) in [
            (serde_json::json!({ "pages": 0 }), "1 or more"),
            (
                serde_json::json!({ "pages": 2, "session": "a" }),
                "`session`",
            ),
            (serde_json::json!({ "pages": 2, "diff": true }), "`diff`"),
        ] {
            let said = refusal(fields).expect("refused");
            assert!(said.contains(names), "{said}");
        }
    }
}
