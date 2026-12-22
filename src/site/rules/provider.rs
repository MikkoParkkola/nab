// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! [`ApiRuleProvider`] — a [`SiteProvider`] driven by a [`SiteRuleConfig`].
//!
//! Each provider:
//! 1. Tests URLs against compiled regex patterns.
//! 2. Rewrites the URL using a regex substitution (or `{url}` placeholder for oEmbed).
//! 3. Fetches the rewritten URL as JSON.
//! 4. Extracts named fields via dot-path selectors.
//! 5. Renders the Markdown template with extracted fields.
//! 6. Produces structured [`SiteContent`] with populated [`SiteMetadata`].

use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use regex::Regex;

use super::super::{ReaderRefused, SiteContent, SiteMetadata, SiteProvider};
use super::config::{AuthConfig, ClientKind, FallbackType, JsonConfig, SiteRuleConfig};
use super::helpers::{
    build_engagement, expand_items, extract_css_fields, extract_json_config_fields, intern_name,
    parse_response_json, rewrite_url_with,
};
use super::json_path;
use super::template;
use crate::http_client::{AcceleratedClient, HopTransport};

/// Shared context for HTML/JSON fallback extraction.
struct FallbackContext<'a> {
    fetch_url: &'a str,
    original_url: &'a str,
    accept: Option<&'a str>,
    cookies: Option<&'a str>,
    prefetched_html: Option<&'a [u8]>,
}

/// A compiled, ready-to-use provider built from a [`SiteRuleConfig`].
pub struct ApiRuleProvider {
    /// Config driving this provider.
    config: SiteRuleConfig,
    /// Interned static name for `SiteProvider::name()` — leaked once at
    /// construction so `name()` never allocates.
    static_name: &'static str,
    /// Compiled URL-match regexes (one per pattern).
    patterns: Vec<Regex>,
    /// Compiled rewrite `from` regex.
    rewrite_from: Regex,
    /// Compiled `rewrite_from` regexes for each additional fetch (parallel
    /// to `config.additional_fetches`).
    additional_rewrite_froms: Vec<Regex>,
    /// Compiled `rewrite_from` regexes for each fallback (parallel to
    /// `config.fallback`).
    fallback_rewrite_froms: Vec<Regex>,
    /// Compiled `rewrite_from` regexes for each concurrent fetch (parallel to
    /// `config.concurrent_fetches`).
    concurrent_rewrite_froms: Vec<Regex>,
}

impl ApiRuleProvider {
    /// Return the rule name from the site config.
    pub fn rule_name(&self) -> &str {
        &self.config.site.name
    }

    /// Build a provider from a validated config.
    ///
    /// # Errors
    ///
    /// Returns an error if any regex in `config` fails to compile.
    pub fn new(config: SiteRuleConfig) -> Result<Self> {
        if config.site.engine.is_browser() {
            bail!(
                "rule '{}' uses engine='{}'; ApiRuleProvider only supports engine='api'",
                config.site.name,
                config.site.engine.as_str()
            );
        }

        let patterns = config
            .site
            .patterns
            .iter()
            .map(|p| Regex::new(p).with_context(|| format!("invalid pattern regex '{p}'")))
            .collect::<Result<Vec<_>>>()?;

        let rewrite_from = Regex::new(&config.rewrite.from)
            .with_context(|| format!("invalid rewrite.from regex '{}'", config.rewrite.from))?;

        let additional_rewrite_froms = config
            .additional_fetches
            .iter()
            .map(|af| {
                Regex::new(&af.rewrite_from).with_context(|| {
                    format!(
                        "invalid fetch_additional rewrite_from regex '{}'",
                        af.rewrite_from
                    )
                })
            })
            .collect::<Result<Vec<_>>>()?;

        let fallback_rewrite_froms = config
            .fallback
            .iter()
            .map(|fb| {
                Regex::new(&fb.rewrite_from).with_context(|| {
                    format!("invalid fallback rewrite_from regex '{}'", fb.rewrite_from)
                })
            })
            .collect::<Result<Vec<_>>>()?;

        let concurrent_rewrite_froms = config
            .concurrent_fetches
            .iter()
            .map(|cf| {
                Regex::new(&cf.rewrite_from).with_context(|| {
                    format!(
                        "invalid fetch_concurrent rewrite_from regex '{}'",
                        cf.rewrite_from
                    )
                })
            })
            .collect::<Result<Vec<_>>>()?;

        // Intern the name once — leaked intentionally because providers live
        // for the entire program.  The set of names is small (embedded + user).
        let static_name = intern_name(&config.site.name);

        Ok(Self {
            config,
            static_name,
            patterns,
            rewrite_from,
            additional_rewrite_froms,
            fallback_rewrite_froms,
            concurrent_rewrite_froms,
        })
    }

    /// Fetch the primary API URL as JSON and extract configured fields.
    ///
    /// Return values:
    /// - `Ok(Some(fields))` — JSON fetched and fields extracted (may be empty
    ///   if no configured paths matched).
    /// - `Ok(None)` — `request.success_path` resolved to `null`/missing,
    ///   indicating an API-level "not found" envelope (e.g. `FxTwitter`
    ///   `{"tweet": null}`).  The caller should treat this as a content-not-
    ///   found signal rather than a misconfiguration.
    /// - `Err(e)` — HTTP or JSON parse failure; propagated to the caller.
    async fn try_primary_json(
        &self,
        client: &AcceleratedClient,
        api_url: &str,
        original_url: &str,
        cookies: Option<&str>,
        auth: Option<ResolvedAuth>,
        may_carry: fn(&url::Url) -> bool,
    ) -> Result<Option<HashMap<String, String>>> {
        let body = self
            .fetch_body_with(client, api_url, original_url, cookies, auth, may_carry)
            .await?;
        let json = parse_response_json(&body, api_url)?;
        if let Some(path) = &self.config.request.success_path
            && !json_path::is_non_null(&json, path)
        {
            tracing::debug!(
                "ApiRuleProvider '{}': success_path '{}' resolved to null/missing — \
                 content not found at API level",
                self.config.site.name,
                path
            );
            return Ok(None);
        }
        Ok(Some(self.extract_fields(&json)))
    }

    /// Rewrite `url` according to the rule's `[rewrite]` config.
    fn rewrite_url(&self, url: &str) -> String {
        let to = &self.config.rewrite.to;

        // oEmbed-style: `to` contains `{url}` → URL-encode the original.
        if to.contains("{url}") {
            return to.replace("{url}", &urlencoding::encode(url));
        }

        // Capture-group rewrite.
        self.rewrite_from.replace(url, to.as_str()).into_owned()
    }

    /// Extract all configured JSON fields from a parsed JSON value.
    fn extract_fields(&self, json: &serde_json::Value) -> HashMap<String, String> {
        self.config
            .json
            .0
            .iter()
            .filter_map(|(name, path)| {
                let value = if path.contains("[]") {
                    let arr = json_path::extract_array(json, path);
                    if arr.is_empty() {
                        return None;
                    }
                    // Use paragraph breaks for content/body fields (articles, long-form);
                    // comma-join for short list fields (tags, categories).
                    let sep = if name.contains("content") || name.contains("body") {
                        "\n\n"
                    } else {
                        ", "
                    };
                    arr.join(sep)
                } else {
                    json_path::extract(json, path)?
                };
                // Field extraction succeeded — tracing::debug! for production logging.
                Some((name.clone(), value))
            })
            .collect()
    }

    /// Execute all configured additional fetches and merge their fields into
    /// `fields` in place.
    ///
    /// Fields from each additional fetch are prefixed: a field `body` with
    /// `prefix = "ans"` is inserted as `ans_body`.  Failures are logged as
    /// warnings and do not abort the overall extraction.
    async fn apply_additional_fetches(
        &self,
        original_url: &str,
        client: &AcceleratedClient,
        cookies: Option<&str>,
        fields: &mut HashMap<String, String>,
    ) {
        for (af, rewrite_re) in self
            .config
            .additional_fetches
            .iter()
            .zip(self.additional_rewrite_froms.iter())
        {
            let api_url = rewrite_re
                .replace(original_url, af.rewrite_to.as_str())
                .into_owned();

            tracing::debug!(
                "ApiRuleProvider '{}': additional fetch ({}) {}",
                self.config.site.name,
                af.prefix,
                api_url
            );

            let extra = match self
                .fetch_json(
                    client,
                    &api_url,
                    original_url,
                    af.accept.as_deref(),
                    cookies,
                )
                .await
            {
                Ok(json) => extract_json_config_fields(&json, &af.json),
                Err(e) => {
                    tracing::warn!(
                        "Additional fetch '{}' for rule '{}' failed: {e}",
                        af.prefix,
                        self.config.site.name
                    );
                    continue;
                }
            };

            for (key, value) in extra {
                fields.insert(format!("{}_{}", af.prefix, key), value);
            }
        }
    }

    /// Execute all configured concurrent fetches and expand items into `fields`.
    ///
    /// Each `[[fetch_concurrent]]` entry fetches a single list URL, walks the
    /// item array at `items_path`, and inserts fields as
    /// `{prefix}_{idx}_{field}` (e.g., `story_0_title`, `story_1_title`).
    async fn apply_concurrent_fetches(
        &self,
        original_url: &str,
        client: &AcceleratedClient,
        cookies: Option<&str>,
        fields: &mut HashMap<String, String>,
    ) {
        for (cf, rewrite_re) in self
            .config
            .concurrent_fetches
            .iter()
            .zip(self.concurrent_rewrite_froms.iter())
        {
            let list_url = rewrite_url_with(rewrite_re, &cf.rewrite_to, original_url);
            tracing::debug!(
                "ApiRuleProvider '{}': concurrent fetch ({}) {}",
                self.config.site.name,
                cf.prefix,
                list_url
            );

            let expanded = self
                .fetch_json(
                    client,
                    &list_url,
                    original_url,
                    cf.accept.as_deref(),
                    cookies,
                )
                .await
                .and_then(|json| expand_items(&json, cf));
            match expanded {
                Ok(expanded) => {
                    for (key, value) in expanded {
                        fields.insert(key, value);
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "Concurrent fetch '{}' for rule '{}' failed: {e}",
                        cf.prefix,
                        self.config.site.name
                    );
                }
            }
        }
    }

    /// Try each configured fallback in order, returning the fields from the
    /// first one that produces a non-empty map, plus each refused fallback
    /// as `(index into config.fallback, HTTP status)` (see
    /// [`refusal_status`]).
    ///
    /// `prefetched_html` is used for the first `type = "html"` fallback whose
    /// `rewrite_to` resolves to the original URL, avoiding a redundant fetch.
    async fn apply_fallbacks(
        &self,
        original_url: &str,
        client: &AcceleratedClient,
        cookies: Option<&str>,
        prefetched_html: Option<&[u8]>,
    ) -> (HashMap<String, String>, Vec<(usize, Refusal)>) {
        let mut refusals = Vec::new();
        for (index, (fb, rewrite_re)) in self
            .config
            .fallback
            .iter()
            .zip(self.fallback_rewrite_froms.iter())
            .enumerate()
        {
            let fetch_url = rewrite_url_with(rewrite_re, &fb.rewrite_to, original_url);
            tracing::debug!(
                "ApiRuleProvider '{}': trying fallback ({}) {}",
                self.config.site.name,
                fb.fallback_type.as_str(),
                fetch_url
            );

            let ctx = FallbackContext {
                fetch_url: &fetch_url,
                original_url,
                accept: fb.accept.as_deref(),
                cookies,
                prefetched_html,
            };
            let result = match fb.fallback_type {
                FallbackType::Json => self.apply_json_fallback(client, &ctx, &fb.json).await,
                FallbackType::Html => self.apply_html_fallback(client, &ctx, &fb.css).await,
            };

            match result {
                Ok(fields) if !fields.is_empty() => return (fields, refusals),
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(
                        "{} fallback failed for rule '{}' at '{}': {e}",
                        fb.fallback_type.as_str(),
                        self.config.site.name,
                        fetch_url
                    );
                    if let Some(refusal) = refusal_status(&e) {
                        refusals.push((index, refusal));
                    }
                }
            }
        }
        (HashMap::new(), refusals)
    }

    /// Fill the fields the primary left missing or empty from the fallbacks,
    /// returning the fallbacks that were refused.
    async fn top_up_from_fallbacks(
        &self,
        fields: &mut HashMap<String, String>,
        original_url: &str,
        client: &AcceleratedClient,
        cookies: Option<&str>,
        prefetched_html: Option<&[u8]>,
    ) -> Vec<(usize, Refusal)> {
        let (fb_fields, refusals) = self
            .apply_fallbacks(original_url, client, cookies, prefetched_html)
            .await;
        for (k, v) in fb_fields {
            if fields.get(&k).is_none_or(String::is_empty) {
                fields.insert(k, v);
            }
        }
        refusals
    }

    /// Whether a fallback has work to do: a field some fallback supplies is
    /// missing or empty after the primary.
    fn fallback_needed(&self, fields: &HashMap<String, String>) -> bool {
        self.config.fallback.iter().any(|fb| {
            fb.css
                .keys()
                .chain(fb.json.0.keys())
                .any(|name| fields.get(name).is_none_or(String::is_empty))
        })
    }

    /// The error when the primary request recovered nothing and no fallback
    /// made up for it: a refusal (`refused`) gets its named error; otherwise a
    /// failed request is not an API answer, so it is named as a failure with
    /// its cause kept as the error's source. `None` when the primary did not
    /// fail (an empty or not-found answer), for the caller to word.
    fn primary_failure(
        &self,
        api_url: &str,
        refused: Option<Refusal>,
        primary_error: Option<anyhow::Error>,
    ) -> Option<anyhow::Error> {
        if let Some(refusal) = refused {
            return Some(refusal_error(&self.config.site.name, refusal));
        }
        primary_error.map(|e| {
            e.context(format!(
                "primary request failed for rule '{}' via '{api_url}'",
                self.config.site.name
            ))
        })
    }

    /// The status of the first refused fallback that was to supply a field
    /// still missing from `fields`. A refusal whose fields all came from
    /// elsewhere does not matter.
    fn unrecovered_refusal(
        &self,
        fields: &HashMap<String, String>,
        refusals: &[(usize, Refusal)],
    ) -> Option<Refusal> {
        refusals.iter().find_map(|&(index, refusal)| {
            let fb = &self.config.fallback[index];
            fb.css
                .keys()
                .chain(fb.json.0.keys())
                .any(|name| !fields.contains_key(name))
                .then_some(refusal)
        })
    }

    /// Fallback path: fetch URL with the rule's request settings, parse
    /// JSON, extract fields.
    async fn apply_json_fallback(
        &self,
        client: &AcceleratedClient,
        ctx: &FallbackContext<'_>,
        json_config: &JsonConfig,
    ) -> Result<HashMap<String, String>> {
        let json = self
            .fetch_json(
                client,
                ctx.fetch_url,
                ctx.original_url,
                ctx.accept,
                ctx.cookies,
            )
            .await?;
        Ok(extract_json_config_fields(&json, json_config))
    }

    /// GET `url` with the rule's request settings (see
    /// [`Self::send_rule_get`]) and parse the body as JSON. Used by JSON
    /// fallbacks, additional fetches and concurrent fetches alike.
    async fn fetch_json(
        &self,
        client: &AcceleratedClient,
        url: &str,
        original_url: &str,
        accept: Option<&str>,
        cookies: Option<&str>,
    ) -> Result<serde_json::Value> {
        let body = self
            .send_rule_get(client, url, original_url, accept, cookies, None)
            .await?;
        parse_response_json(&body, url)
    }

    /// Fallback path: fetch URL (or reuse `prefetched_html`), parse HTML,
    /// extract fields via CSS selectors.
    async fn apply_html_fallback(
        &self,
        client: &AcceleratedClient,
        ctx: &FallbackContext<'_>,
        css_map: &HashMap<String, String>,
    ) -> Result<HashMap<String, String>> {
        // Reuse pre-fetched bytes when the resolved URL is the original URL.
        let html = match ctx.prefetched_html {
            Some(bytes) if ctx.fetch_url == ctx.original_url => {
                String::from_utf8_lossy(bytes).into_owned()
            }
            _ => {
                self.send_rule_get(
                    client,
                    ctx.fetch_url,
                    ctx.original_url,
                    ctx.accept,
                    ctx.cookies,
                    None,
                )
                .await?
            }
        };
        Ok(extract_css_fields(&html, css_map))
    }

    /// Build [`SiteMetadata`] from extracted fields and config.
    fn build_metadata(&self, fields: &HashMap<String, String>, original_url: &str) -> SiteMetadata {
        let meta = &self.config.metadata;

        let author = meta
            .author
            .as_deref()
            .map(|tmpl| template::render(tmpl, fields, original_url))
            .or_else(|| {
                // Fallback: check extra["author_field"]
                meta.extra
                    .get("author_field")
                    .and_then(|f| fields.get(f))
                    .cloned()
            });

        let title = meta
            .title_field
            .as_deref()
            .and_then(|f| if f.is_empty() { None } else { fields.get(f) })
            .cloned();

        let published = meta
            .published_field
            .as_deref()
            .and_then(|f| if f.is_empty() { None } else { fields.get(f) })
            .cloned();

        let canonical_url = meta
            .canonical_url_field
            .as_deref()
            .and_then(|f| if f.is_empty() { None } else { fields.get(f) })
            .cloned()
            .unwrap_or_else(|| original_url.to_string());

        let media_urls = meta
            .media_urls_field
            .as_deref()
            .and_then(|f| if f.is_empty() { None } else { fields.get(f) })
            .map(|u| vec![u.clone()])
            .unwrap_or_default();

        let engagement = build_engagement(&self.config.engagement, fields);

        SiteMetadata {
            author,
            title,
            published,
            platform: self.config.metadata.platform.clone(),
            canonical_url,
            media_urls,
            engagement,
        }
    }

    /// The request that carries `auth` to `api_url` on `http`. The header
    /// value is marked sensitive, so it never shows in a debug rendering.
    fn credentialed_request(
        &self,
        http: &reqwest::Client,
        api_url: &str,
        original_url: &str,
        accept: Option<&str>,
        cookies: Option<&str>,
        auth: &ResolvedAuth,
    ) -> Result<reqwest::RequestBuilder> {
        let mut value = reqwest::header::HeaderValue::from_str(&auth.value)
            .context("the auth value is not a valid header value")?;
        value.set_sensitive(true);
        tracing::debug!(
            "ApiRuleProvider '{}': sending auth header '{}'",
            self.config.site.name,
            auth.name
        );
        Ok(self
            .request_on(
                http,
                api_url,
                original_url,
                accept,
                cookies,
                Credentials::Send,
            )
            .header(auth.name.as_str(), value))
    }

    /// Fetch the raw response body from `api_url`, with the rule's `Accept`,
    /// custom headers and the resolved credential `auth`; `may_carry` is the
    /// URL check for the GitHub token, passed in so a test needs no
    /// environment variable.
    ///
    /// The GitHub token is sent only when `may_carry` accepts the final
    /// request URL, the rule uses the default client (a `standard` rule goes
    /// anonymous) and sets no `Host` header of its own. Every credential (the
    /// token, any other auth value, a configured header off the harmless
    /// list) is kept off redirects by [`Self::send_rule_get`].
    async fn fetch_body_with(
        &self,
        client: &AcceleratedClient,
        api_url: &str,
        original_url: &str,
        cookies: Option<&str>,
        auth: Option<ResolvedAuth>,
        may_carry: fn(&url::Url) -> bool,
    ) -> Result<String> {
        let accept = self.config.request.accept.as_deref();
        // The GitHub token goes only where the check, the client kind and the
        // rule's headers allow it; any other auth value always goes.
        let auth = auth.filter(|auth| {
            !auth.github_token || self.may_carry_github_token(auth, api_url, may_carry)
        });
        self.send_rule_get(
            client,
            api_url,
            original_url,
            accept,
            cookies,
            auth.as_ref(),
        )
        .await
    }

    /// Whether the `GITHUB_TOKEN` in `auth` may go to `api_url`: `may_carry`
    /// accepts the URL, the rule uses the default client (a `standard` rule
    /// goes anonymous) and it sets no `Host` header of its own, whether named
    /// by the rule or by the auth header.
    fn may_carry_github_token(
        &self,
        auth: &ResolvedAuth,
        api_url: &str,
        may_carry: fn(&url::Url) -> bool,
    ) -> bool {
        let own_host_header = auth.name.eq_ignore_ascii_case("host")
            || self
                .config
                .request
                .headers
                .keys()
                .any(|name| name.eq_ignore_ascii_case("host"));
        matches!(self.config.request.client, ClientKind::Default)
            && !own_host_header
            && url::Url::parse(api_url).is_ok_and(|url| may_carry(&url))
    }

    /// The rule's configured headers that go on a request to `url`: one
    /// selection for both the transport decision and the outbound request.
    /// Sending: every configured header on the origin of the rule's own API,
    /// and the User-Agent anywhere. Withheld (the request after a redirect):
    /// only the harmless ones, on any origin.
    fn configured_headers(
        &self,
        url: &str,
        original_url: &str,
        credentials: Credentials,
    ) -> Vec<(&str, &str)> {
        let on_primary_origin = same_origin(url, &self.rewrite_url(original_url));
        self.config
            .request
            .headers
            .iter()
            .filter(|(key, _)| match credentials {
                Credentials::Send => on_primary_origin || key.eq_ignore_ascii_case("user-agent"),
                Credentials::Withhold => is_harmless_header(key),
            })
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect()
    }

    /// Whether a request to `url` would carry a configured header that is not
    /// on the harmless list (a credential).
    fn sends_configured_credential(&self, url: &str, original_url: &str) -> bool {
        self.configured_headers(url, original_url, Credentials::Send)
            .iter()
            .any(|(name, _)| !is_harmless_header(name))
    }

    /// GET `url` for this rule and return its body. A request that carries a
    /// credential (the rule's auth value, or a configured header off the
    /// harmless list) goes on the credential twin, which follows no redirect;
    /// the redirect, if any, is then continued through the client's guarded
    /// redirect path with the credentials withheld (the harmless configured
    /// headers go along). A client that cannot give the twin refuses before
    /// anything is sent, naming the rule, except for the optional GitHub
    /// token, which is simply left off.
    async fn send_rule_get(
        &self,
        client: &AcceleratedClient,
        url: &str,
        original_url: &str,
        accept: Option<&str>,
        cookies: Option<&str>,
        auth: Option<&ResolvedAuth>,
    ) -> Result<String> {
        // Before any send route: a proxy's own name is not a destination,
        // credentialed or not.
        client.refuse_proxy_name(url)?;
        // The one filtered value: transport choice, header and the report of
        // a refusal all follow it.
        let cookies = cookies.filter(|c| !c.is_empty() && cookie_goes(url, original_url));
        self.dispatch_rule_get(client, url, original_url, accept, cookies, auth)
            .await
            .map_err(|error| mark_cookies(error, cookies.is_some()))
    }

    async fn dispatch_rule_get(
        &self,
        client: &AcceleratedClient,
        url: &str,
        original_url: &str,
        accept: Option<&str>,
        cookies: Option<&str>,
        auth: Option<&ResolvedAuth>,
    ) -> Result<String> {
        let configured = self.sends_configured_credential(url, original_url);
        // Browser cookies ride the twin too: its redirect continuation drops
        // them on any change of origin, which a fixed Cookie header on the
        // parent client would not (MIK-11441 SCOPE.15).
        let cookie_on = cookies.is_some();
        if auth.is_none() && !configured && !cookie_on {
            return self
                .plain_rule_get(client, url, original_url, accept, cookies)
                .await;
        }
        let parsed = url::Url::parse(url).with_context(|| format!("invalid URL '{url}'"))?;
        // A refusal (the SSRF policy) is an error, never a reason to try the
        // same URL on another route. A `standard` rule gets the negotiated
        // transport it asks for, not the parent client's.
        let twin = if matches!(self.config.request.client, ClientKind::Standard) {
            client.negotiating_credential_client(&parsed).await?
        } else {
            client.credential_client(&parsed).await?
        };
        let Some(twin) = twin else {
            if configured || auth.is_some_and(|auth| !auth.github_token) {
                bail!(
                    "rule '{}' sends credential header(s) that this client cannot keep off \
                     redirects; use a client built by nab",
                    self.config.site.name
                );
            }
            return self
                .plain_rule_get(client, url, original_url, accept, cookies)
                .await;
        };
        let request = match auth {
            Some(auth) => {
                self.credentialed_request(&twin, url, original_url, accept, cookies, auth)?
            }
            None => self.request_on(&twin, url, original_url, accept, cookies, Credentials::Send),
        };
        let response = request
            .send()
            .await
            .with_context(|| format!("request failed for '{url}'"))?;
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok());
        let Some(next) = crate::ssrf::redirect_location(url, response.status().as_u16(), location)
        else {
            return text_of(response, url).await;
        };
        // A client built to follow no redirect keeps that choice: the
        // redirect answer is the answer.
        if !client.follows_redirects() {
            return text_of(response, url).await;
        }
        self.continue_redirect(client, url, &next, original_url, accept, cookies)
            .await
    }

    /// The request after a credentialed request was redirected: `next` goes
    /// through the client's own guarded redirect path
    /// ([`AcceleratedClient::continue_redirect`]), which approves and pins
    /// every hop and counts the chain, with the credentials withheld. The
    /// harmless configured headers go along; an explicit cookie goes only to
    /// the same origin (the redirect path drops it on any later change of
    /// host, port or scheme). Errors name the target's origin only: its query
    /// may hold a signature.
    async fn continue_redirect(
        &self,
        client: &AcceleratedClient,
        url: &str,
        next: &str,
        original_url: &str,
        accept: Option<&str>,
        cookies: Option<&str>,
    ) -> Result<String> {
        let target = url::Url::parse(next)
            .map_err(|_| anyhow::anyhow!("the redirect target is not a valid URL"))?;
        let origin = crate::http_client::origin_label(&target);
        let from = url::Url::parse(url).with_context(|| format!("invalid URL '{url}'"))?;
        let next_cookies = cookies.filter(|_| same_origin(url, next));
        let headers = self
            .request_on(
                client.inner(),
                next,
                original_url,
                accept,
                next_cookies,
                Credentials::Withhold,
            )
            .build()
            .map_err(|error| anyhow::Error::new(error.without_url()))?
            .headers()
            .clone();
        // One hop is spent: the credentialed request's own.
        let response = client
            .continue_redirect(
                &from,
                &target,
                headers,
                crate::ssrf::DEFAULT_MAX_REDIRECTS.saturating_sub(1),
            )
            .await
            .map_err(|error| crate::http_client::redirect_failure(error, &origin))?;
        let status = response.status.as_u16();
        if response.status.is_client_error() || response.status.is_server_error() {
            return Err(mark_cookies(
                anyhow::Error::new(StatusError(status))
                    .context(format!("HTTP error for '{origin}'")),
                // The header went on while the chain stayed on this origin; a
                // later hop elsewhere carried none.
                next_cookies.is_some() && crate::http_client::same_origin(&response.url, &target),
            ));
        }
        // A body cut at the size cap (or a partial answer) is not a result.
        if let Some(note) = response.cap_note() {
            bail!("the redirect target at {origin} gave an incomplete answer: {note}");
        }
        Ok(response.text_lossy())
    }

    /// A GET to `url` for this rule, used by the primary request, every
    /// fallback and every additional fetch alike: the client the rule asks
    /// for (`request.client`; `"standard"` negotiates the HTTP version, which
    /// e.g. Reddit needs), `accept`, the cookies, and the rule's custom headers.
    ///
    /// What may leave the page's site is scoped here, in one place:
    /// - the browser `cookies` were read for `original_url`'s site, so they go
    ///   only to a URL on the same registered domain (an IP host: the same
    ///   host);
    /// - custom headers are configured for the primary API and may carry
    ///   credentials, so only the User-Agent goes to another origin; the rest
    ///   go only to the primary API's origin;
    /// - auth is added by [`Self::send_rule_get`] to the primary request
    ///   alone. A resolved auth value or a configured header off the
    ///   harmless list never follows a redirect: such a request goes on the
    ///   credential client and the redirect is continued without it, though
    ///   with the harmless configured headers (MIK-11411).
    async fn plain_rule_get(
        &self,
        client: &AcceleratedClient,
        url: &str,
        original_url: &str,
        accept: Option<&str>,
        cookies: Option<&str>,
    ) -> Result<String> {
        let headers = self
            .rule_headers(url, original_url, accept, cookies)
            .map_err(|error| {
                error.context(format!(
                    "request failed for '{}'",
                    crate::http_client::loggable_url(url)
                ))
            })?;
        let transport = match self.config.request.client {
            ClientKind::Standard => HopTransport::Negotiated,
            ClientKind::Default => HopTransport::Browser,
        };
        let response = client
            .get_rule_checked(url, headers, transport)
            .await
            .with_context(|| {
                format!(
                    "request failed for '{}'",
                    crate::http_client::loggable_url(url)
                )
            })?;
        let status = response.status.as_u16();
        if response.status.is_client_error() || response.status.is_server_error() {
            return Err(
                anyhow::Error::new(StatusError(status)).context(format!("HTTP error for '{url}'"))
            );
        }
        // A body cut at the size cap keeps the typed refusal the rule readers
        // always gave; a partial answer is not a result either.
        if response.truncated {
            return Err(anyhow::Error::new(crate::http_client::BodyTooLarge {
                cap: crate::http_client::SafeFetchConfig::default().max_body_size,
            })
            .context(format!("failed to read response body from '{url}'")));
        }
        if let Some(note) = response.cap_note() {
            bail!("the answer from '{url}' is incomplete: {note}");
        }
        Ok(response.text_lossy())
    }

    /// The request of [`Self::send_rule_get`] built on a given `http` client.
    fn request_on(
        &self,
        http: &reqwest::Client,
        url: &str,
        original_url: &str,
        accept: Option<&str>,
        cookies: Option<&str>,
        credentials: Credentials,
    ) -> reqwest::RequestBuilder {
        let mut request = http.get(url);
        if let Some(accept) = accept {
            request = request.header(reqwest::header::ACCEPT, accept);
        }
        for (key, value) in self.configured_headers(url, original_url, credentials) {
            request = match reqwest::header::HeaderValue::from_str(value) {
                Ok(mut value) => {
                    // A credential value never shows in a debug rendering.
                    value.set_sensitive(!is_harmless_header(key));
                    request.header(key, value)
                }
                // Left to the request builder to report, as before.
                Err(_) => request.header(key, value),
            };
        }
        if let Some(cookie_val) = cookies
            && cookie_goes(url, original_url)
        {
            tracing::debug!(
                "ApiRuleProvider '{}': sending browser cookies",
                self.config.site.name
            );
            request = request.header(reqwest::header::COOKIE, cookie_val);
        }
        request
    }

    /// The headers a plain rule read adds to its client's own, as a map made
    /// directly: the accepted type, the configured headers (a secret value is
    /// marked sensitive) and the cookies the caller allows for this address.
    /// No request is built, since the checked path sends it.
    fn rule_headers(
        &self,
        url: &str,
        original_url: &str,
        accept: Option<&str>,
        cookies: Option<&str>,
    ) -> Result<reqwest::header::HeaderMap> {
        use reqwest::header::{ACCEPT, COOKIE, HeaderName, HeaderValue};
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(accept) = accept {
            headers.append(ACCEPT, HeaderValue::from_str(accept)?);
        }
        for (key, value) in self.configured_headers(url, original_url, Credentials::Send) {
            let name = HeaderName::from_bytes(key.as_bytes())
                .with_context(|| format!("invalid header name '{key}'"))?;
            let mut value = HeaderValue::from_str(value)
                .with_context(|| format!("invalid value for the header '{key}'"))?;
            // A credential value never shows in a debug rendering.
            value.set_sensitive(!is_harmless_header(key));
            headers.append(name, value);
        }
        if let Some(cookie_val) = cookies
            && cookie_goes(url, original_url)
        {
            tracing::debug!(
                "ApiRuleProvider '{}': sending browser cookies",
                self.config.site.name
            );
            let mut cookie = HeaderValue::from_str(cookie_val)?;
            // The caller's cookie never shows in a debug rendering either.
            cookie.set_sensitive(true);
            headers.append(COOKIE, cookie);
        }
        Ok(headers)
    }

    /// The rule's auth header (name, value) for a primary request.
    ///
    /// Auth injection is best-effort: when `request.auth` is set but the
    /// referenced env var is absent, the request proceeds without the auth
    /// header (unauthenticated access — correct for public APIs such as GitHub).
    fn resolve_auth(&self) -> Option<ResolvedAuth> {
        let auth_str = self.config.request.auth.as_ref()?;
        match AuthConfig::parse(auth_str) {
            Ok(auth_cfg) => {
                let resolved = auth_cfg.resolve().map(|(name, value)| ResolvedAuth {
                    name,
                    value,
                    github_token: auth_cfg.env_var == "GITHUB_TOKEN",
                });
                if resolved.is_none() {
                    tracing::debug!(
                        "ApiRuleProvider '{}': env var '{}' not set, proceeding without auth",
                        self.config.site.name,
                        auth_cfg.env_var
                    );
                }
                resolved
            }
            Err(e) => {
                // Config was already validated at parse time; this branch is
                // unreachable in practice but defensive against stale configs.
                tracing::warn!(
                    "ApiRuleProvider '{}': invalid auth config ignored: {e}",
                    self.config.site.name
                );
                None
            }
        }
    }
}

/// Request headers that are not secrets and are safe to send to any host: the
/// agent name, the accepted types and GitHub's API version pin. This is an
/// allow-list of harmless names, not a list of secret names: any other header a
/// rule configures is treated as a credential (fail closed), kept off every
/// redirect, and refused on a client that cannot do that.
const HARMLESS_HEADERS: [&str; 3] = ["user-agent", "accept", "x-github-api-version"];

/// Whether the header `name` is on the [`HARMLESS_HEADERS`] list.
fn is_harmless_header(name: &str) -> bool {
    HARMLESS_HEADERS
        .iter()
        .any(|harmless| harmless.eq_ignore_ascii_case(name))
}

/// Whether a rule request carries the rule's configured credential headers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Credentials {
    /// Every configured header that belongs on the request's origin.
    Send,
    /// Only the harmless ones: the request that follows a redirect.
    Withhold,
}

/// The rule's auth header as resolved from its source.
struct ResolvedAuth {
    name: String,
    value: String,
    /// The source is `env:GITHUB_TOKEN`: the one credential that gets the
    /// host check and the no-redirect route.
    github_token: bool,
}

/// Whether `err` (or a cause) is the SSRF policy's refusal of a destination.
fn is_ssrf_refusal(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<crate::error::NabError>(),
            Some(crate::error::NabError::SsrfBlocked(_))
        )
    })
}

/// Whether two URLs share scheme, host and port. Unparsable URLs never do.
fn same_origin(a: &str, b: &str) -> bool {
    match (url::Url::parse(a), url::Url::parse(b)) {
        (Ok(a), Ok(b)) => a.origin() == b.origin(),
        _ => false,
    }
}

/// Whether the browser cookies read for `page` may go to `request`: the same
/// site, and not plain http when the page is https (the header may hold
/// Secure cookies; MIK-11441 SCOPE.15). Both addresses are parsed once.
fn cookie_goes(request: &str, page: &str) -> bool {
    let (Ok(request), Ok(page)) = (url::Url::parse(request), url::Url::parse(page)) else {
        return false;
    };
    // One downgrade rule for every cookie path (also native HLS).
    let downgrade = crate::http_client::is_https_to_http(&page, &request);
    !downgrade && same_site_parsed(&request, &page)
}

/// Whether two URLs are on the same site: the same registered domain
/// (eTLD+1), or for IP hosts the same address.
fn same_site_parsed(a: &url::Url, b: &url::Url) -> bool {
    match (a.host(), b.host()) {
        (Some(url::Host::Domain(a)), Some(url::Host::Domain(b))) => {
            crate::util::registered_domain(a)
                .is_some_and(|root| crate::util::registered_domain(b) == Some(root))
        }
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// The body of `response`; an HTTP error status is an error that keeps the
/// status (see [`refusal_status`]).
async fn text_of(response: reqwest::Response, url: &str) -> Result<String> {
    let response = response
        .error_for_status()
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("HTTP error for '{url}'"))?;
    // Under the 10 MiB size cap (MIK-11469): the URL is the rule's, the answer
    // is the server's.
    crate::http_client::read_text_capped(response)
        .await
        .with_context(|| format!("failed to read response body from '{url}'"))
}

/// An HTTP error status on the request after a redirect: the status, with
/// no URL (the target's query may hold a signature).
#[derive(Debug)]
struct StatusError(u16);

impl std::fmt::Display for StatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP status {}", self.0)
    }
}

impl std::error::Error for StatusError {}

/// A 401, 403 or 429 answer to a rule fetch, with whether the request that got
/// it carried the page's browser cookies (so the advice shown matches it).
#[derive(Clone, Copy)]
struct Refusal {
    status: u16,
    cookies: bool,
}

/// Marks the error of one request with whether that request carried browser
/// cookies. Set once, by the request itself ([`mark_cookies`]).
#[derive(Debug)]
struct CookieState(bool);

impl std::fmt::Display for CookieState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "browser cookies sent: {}", self.0)
    }
}

/// `err` marked with `carried`, unless an inner hop already marked it. Only
/// a refusal is marked: any other error keeps its own text in the logs.
fn mark_cookies(err: anyhow::Error, carried: bool) -> anyhow::Error {
    if refusal_code(&err).is_none() || err.downcast_ref::<CookieState>().is_some() {
        err
    } else {
        err.context(CookieState(carried))
    }
}

/// The status of a 401, 403 or 429 answer inside `err`.
fn refusal_code(err: &anyhow::Error) -> Option<u16> {
    err.chain()
        .find_map(|cause| {
            cause
                .downcast_ref::<reqwest::Error>()
                .and_then(reqwest::Error::status)
                .map(|status| status.as_u16())
                .or_else(|| cause.downcast_ref::<StatusError>().map(|error| error.0))
        })
        .filter(|status| matches!(status, 401 | 403 | 429))
}

/// The refusal in `err`, if it came from a 401, 403 or 429 answer to a rule
/// fetch.
///
/// These are the answers a site gives when it wants a login or is rate
/// limiting; they get a named error instead of "content not found".
fn refusal_status(err: &anyhow::Error) -> Option<Refusal> {
    let status = refusal_code(err)?;
    let cookies = err.downcast_ref::<CookieState>();
    Some(Refusal {
        status,
        cookies: cookies.is_some_and(|state| state.0),
    })
}

/// Error naming the cause of a refused fetch, so it is not mistaken for an
/// empty page.
fn refusal_error(rule: &str, refusal: Refusal) -> anyhow::Error {
    anyhow::Error::new(ReaderRefused {
        reader: rule.to_string(),
        status: refusal.status,
        cookies_sent: refusal.cookies,
    })
}

#[async_trait]
impl SiteProvider for ApiRuleProvider {
    fn name(&self) -> &'static str {
        self.static_name
    }

    fn matches(&self, url: &str) -> bool {
        self.patterns.iter().any(|re| re.is_match(url))
    }

    async fn extract(
        &self,
        url: &str,
        client: &AcceleratedClient,
        cookies: Option<&str>,
        prefetched_html: Option<&[u8]>,
    ) -> Result<SiteContent> {
        self.extract_with(
            url,
            client,
            cookies,
            prefetched_html,
            self.resolve_auth(),
            crate::site::github::is_github_api_url,
        )
        .await
    }
}

impl ApiRuleProvider {
    /// [`SiteProvider::extract`] with the resolved credential and the URL
    /// check passed in, so a test needs no environment variable.
    async fn extract_with(
        &self,
        url: &str,
        client: &AcceleratedClient,
        cookies: Option<&str>,
        prefetched_html: Option<&[u8]>,
        auth: Option<ResolvedAuth>,
        may_carry: fn(&url::Url) -> bool,
    ) -> Result<SiteContent> {
        let api_url = self.rewrite_url(url);
        tracing::debug!(
            "ApiRuleProvider '{}': fetching {}",
            self.config.site.name,
            api_url
        );

        // Attempt primary JSON fetch; fall through to fallbacks on failure or
        // when the API returns a content-not-found envelope (success_path null).
        let primary_result = self
            .try_primary_json(client, &api_url, url, cookies, auth, may_carry)
            .await;

        // `Ok(None)` → API-level not-found; `Err` → HTTP/parse failure. An
        // ordinary failure or a not-found triggers a fallback or a bail with a
        // clear message; an SSRF refusal ends extraction (below).
        let mut refused: Option<Refusal> = None;
        let mut primary_error: Option<anyhow::Error> = None;
        let primary_fields: Option<HashMap<String, String>> = match primary_result {
            Ok(opt) => opt,
            Err(e) => {
                // The SSRF policy refused the destination of a credentialed
                // request: no fallback may take the same URL on another route.
                if is_ssrf_refusal(&e) {
                    return Err(e);
                }
                tracing::debug!(
                    "ApiRuleProvider '{}': primary fetch failed: {e}",
                    self.config.site.name
                );
                refused = refusal_status(&e);
                primary_error = Some(e);
                None
            }
        };

        // Refused fallbacks, judged once every extraction path has run.
        let mut fallback_refusals = Vec::new();
        let mut primary_nonempty = false;
        let mut fields = match primary_fields {
            Some(f) if !f.is_empty() => {
                // Primary succeeded: fallbacks only top up what is still
                // missing once the additional fetches have run (below).
                primary_nonempty = true;
                f
            }
            Some(_) | None if !self.config.fallback.is_empty() => {
                // Primary yielded no fields, an API-level not-found or a fetch
                // error — try fallbacks; a refusal on any path is the cause.
                tracing::debug!(
                    "ApiRuleProvider '{}': primary yielded nothing, trying fallbacks",
                    self.config.site.name
                );
                let (fb_fields, refusals) = self
                    .apply_fallbacks(url, client, cookies, prefetched_html)
                    .await;
                if fb_fields.is_empty() {
                    let refused = refused.or(refusals.first().map(|&(_, refusal)| refusal));
                    if let Some(err) = self.primary_failure(&api_url, refused, primary_error) {
                        return Err(err);
                    }
                    bail!(
                        "content not found via '{}' and no fallback succeeded for rule '{}'",
                        api_url,
                        self.config.site.name
                    );
                }
                fallback_refusals = refusals;
                fb_fields
            }
            Some(_empty) => {
                bail!(
                    "no fields extracted from '{}' response (check json paths in rule '{}')",
                    api_url,
                    self.config.site.name
                );
            }
            None => {
                if let Some(err) = self.primary_failure(&api_url, refused, primary_error) {
                    return Err(err);
                }
                bail!(
                    "content not found via '{}' (API returned not-found envelope) for rule '{}'",
                    api_url,
                    self.config.site.name
                );
            }
        };

        self.apply_additional_fetches(url, client, cookies, &mut fields)
            .await;

        self.apply_concurrent_fetches(url, client, cookies, &mut fields)
            .await;

        // Ordering matters: the additional and concurrent fetches read only the
        // original URL, never `fields`, and may themselves supply fields a
        // fallback also lists (Stack Overflow's `ans_body`). Running the
        // fallbacks last means a field the API already filled costs no request
        // (MIK-11313). If a fetch ever consumes `fields`, revisit this order.
        if primary_nonempty && self.fallback_needed(&fields) {
            fallback_refusals = self
                .top_up_from_fallbacks(&mut fields, url, client, cookies, prefetched_html)
                .await;
        }

        // Partial content must not hide a refusal of the fallback that was
        // to supply what is still missing (e.g. the body).
        if let Some(refusal) = self.unrecovered_refusal(&fields, &fallback_refusals) {
            return Err(refusal_error(&self.config.site.name, refusal));
        }

        let markdown = template::render(&self.config.template.format, &fields, url);
        let metadata = self.build_metadata(&fields, url);

        Ok(SiteContent { markdown, metadata })
    }
}

#[cfg(test)]
#[path = "credential_edge_tests.rs"]
mod credential_edge_tests;

#[cfg(test)]
#[path = "credential_guard_tests.rs"]
mod credential_guard_tests;

#[cfg(test)]
#[path = "credential_matrix_tests.rs"]
mod credential_matrix_tests;

#[cfg(test)]
#[path = "provider_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "rule_reader_checked_tests.rs"]
mod rule_reader_checked_tests;

#[cfg(test)]
#[path = "rule_cookie_chain_tests.rs"]
mod rule_cookie_chain_tests;
