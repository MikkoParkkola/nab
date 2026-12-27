// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! The answer of a site as a page of a list, or why it is none.

use std::time::Duration;

use super::{Miss, Page};
use crate::http_client::SafeFetchResponse;

impl Page {
    /// The page an answer holds; `crawl_delay` is what robots.txt asks for.
    ///
    /// # Errors
    ///
    /// The answer is a refusal, a failure, or was cut at the size limit.
    pub fn from_response(
        response: SafeFetchResponse,
        crawl_delay: Option<Duration>,
    ) -> Result<Self, Miss> {
        if let Some(miss) = miss(&response) {
            return Err(miss);
        }
        Ok(Self {
            link: links(&response),
            url: response.url,
            content_type: response.content_type,
            body: response.body,
            crawl_delay,
            age: None,
        })
    }
}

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
    let mut headers = response.headers.iter();
    let wait = headers.find(|(name, _)| name.eq_ignore_ascii_case("retry-after"));
    if let Some(wait) = wait.map(|(_, wait)| wait.trim()) {
        if !wait.is_empty() && wait.bytes().all(|byte| byte.is_ascii_digit()) {
            why = format!("{why}, asks to wait {wait} s");
        } else if !wait.is_empty() {
            why = format!("{why}, asks to wait until {wait}");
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
