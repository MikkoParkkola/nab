// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use scraper::{Html, Selector};

use super::output::write_stdout_line;
use nab::fetch_bridge::{FetchClient, inject_fetch_sync};
use nab::js_engine::JsEngine;
use nab::{AcceleratedClient, ApiDiscovery};

static SCRIPT_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("script").expect("static script selector"));

/// A string the server chose, as it may be printed: unchanged, or a fixed
/// placeholder when it, or any decoded form of it, matches a rule. A refusing
/// policy fails the command.
fn shown(text: &str) -> Result<String> {
    nab::security::guard_server_url(text, "cli_spa")
}

/// The line printed for a script that failed: the engine's message, passed
/// through `screen` first. A refusal from the screen is returned as the error,
/// so it ends the run; the screen is a parameter so a test can stand in for
/// either policy.
fn script_error_line(message: &str, screen: impl Fn(&str) -> Result<String>) -> Result<String> {
    Ok(format!("⚠️  Script execution error: {}", screen(message)?))
}

/// `value` with every key and string the server chose passed through
/// [`shown`], so the printed JSON keeps its shape. One screen call per key and
/// string, so the cost grows linearly with the data.
fn screened_json(value: &serde_json::Value) -> Result<serde_json::Value> {
    use serde_json::Value;
    Ok(match value {
        Value::String(text) => Value::String(shown(text)?),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(screened_json)
                .collect::<Result<Vec<_>>>()?,
        ),
        Value::Object(fields) => Value::Object(screened_object(fields)?),
        other => other.clone(),
    })
}

/// The placeholder a withheld key is printed under.
const WITHHELD_KEY: &str = "[withheld by the content screen]";

/// An object with its keys and values screened. A key the screen leaves alone
/// keeps its name. A withheld key is printed under a placeholder that no kept
/// key and no earlier placeholder uses (the plain one, then a numbered one), so
/// no field is lost to a name collision.
fn screened_object(
    fields: &serde_json::Map<String, serde_json::Value>,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    let mut checked = Vec::with_capacity(fields.len());
    for (key, field) in fields {
        checked.push((key, shown(key)?, field));
    }
    let kept: std::collections::HashSet<&str> = checked
        .iter()
        .filter(|(key, shown_key, _)| key.as_str() == shown_key)
        .map(|(key, _, _)| key.as_str())
        .collect();
    let mut out = serde_json::Map::with_capacity(fields.len());
    let mut next = 1_usize;
    for (key, shown_key, field) in &checked {
        let name = if key.as_str() == shown_key {
            shown_key.clone()
        } else {
            loop {
                let candidate = match next {
                    1 => WITHHELD_KEY.to_owned(),
                    n => format!("[withheld by the content screen {n}]"),
                };
                next += 1;
                if !kept.contains(candidate.as_str()) && !out.contains_key(&candidate) {
                    break candidate;
                }
            }
        };
        out.insert(name, screened_json(field)?);
    }
    Ok(out)
}

#[derive(Clone)]
/// Configuration for the `nab spa` command.
///
/// Each field is a 1:1 mapping of a CLI boolean flag; grouping them further
/// would only create indirection without conceptual benefit.
#[allow(clippy::struct_excessive_bools)] // 1:1 map of CLI boolean flags
pub struct SpaConfig {
    pub url: String,
    pub cookies: String,
    pub show_html: bool,
    pub show_console: bool,
    pub wait_ms: u64,
    pub endpoint_hints: Vec<String>,
    pub output: String,
    pub extract_path: Option<String>,
    pub summary: bool,
    pub minify: bool,
    pub max_array: Option<usize>,
    pub max_depth: Option<usize>,
    pub force_http1: bool,
}

pub async fn cmd_spa(cfg: &SpaConfig) -> Result<()> {
    // Guarded (MIK-11358): every connection and redirect hop is vetted under
    // the environment's SSRF policy, and the first URL is refused up front on
    // the blocking pool, because the check may look a name up (MIK-11415).
    let (policy, route) = (nab::SsrfPolicy::from_env(), nab::Route::Environment);
    let client = Arc::new(if cfg.force_http1 {
        AcceleratedClient::new_guarded_http1_only(policy, nab::Redirects::Follow, &route)?
    } else {
        AcceleratedClient::new_guarded(policy, nab::Redirects::Follow, &route)?
    });
    super::first_url::check_first_url(&client, &cfg.url).await?;

    let domain = super::extract_domain(&cfg.url);
    let cookie_header = super::resolve_cookie_header(&cfg.cookies, &cfg.url);
    if !cookie_header.is_empty() {
        diag!("🍪 Loading cookies for {domain}");
    }

    let start = Instant::now();

    // One checked GET: the policy on every hop, five redirects, 10 MiB.
    let response = super::get_checked(
        &client,
        &cfg.url,
        super::resolve_browser_name(&cfg.cookies)
            .filter(|_| !cookie_header.is_empty())
            .as_deref(),
    )
    .await?;
    if let Some(note) = response.cap_note() {
        diag!("⚠️  {note}");
    }
    let html = response.text_lossy();
    let elapsed = start.elapsed();

    // The page is what the request landed on. When a redirect took it to another
    // origin than the one the user asked for, nothing it names (an endpoint,
    // a script's fetch) gets a cookie of the asked origin; relative endpoints
    // and the script's base are the landing's own.
    let landed_elsewhere = match url::Url::parse(&cfg.url) {
        Ok(asked) => asked.origin() != response.url.origin(),
        Err(_) => true,
    };
    let page_cfg = SpaConfig {
        url: response.url.to_string(),
        cookies: if landed_elsewhere {
            "none".to_owned()
        } else {
            cfg.cookies.clone()
        },
        ..cfg.clone()
    };
    let page_cookie_header = if landed_elsewhere {
        String::new()
    } else {
        cookie_header
    };

    diag!("🕸️  Extracting SPA data from: {}", cfg.url);

    let mut found_data = false;

    // STEP 0: Try static API discovery first (fastest path ~50ms)
    try_api_discovery(&client, &html, elapsed, &mut found_data, &page_cfg).await?;

    // STEP 1: Try embedded JSON extraction (fast path ~100ms)
    if !found_data {
        try_extract_and_output(&html, "__NEXT_DATA__", elapsed, &mut found_data, cfg)?;
    }

    for name in &["__INITIAL_STATE__", "__NUXT__", "__PRELOADED_STATE__"] {
        try_extract_and_output(&html, name, elapsed, &mut found_data, cfg)?;
    }

    // STEP 2: Fall back to full JavaScript execution
    if !found_data {
        try_javascript_extraction(&html, &page_cookie_header, elapsed, &page_cfg).await?;
    }

    Ok(())
}

/// Attempt static API endpoint discovery and fetch the highest-scored GET endpoint.
async fn try_api_discovery(
    client: &AcceleratedClient,
    html: &str,
    elapsed: Duration,
    found_data: &mut bool,
    cfg: &SpaConfig,
) -> Result<()> {
    let api_discovery = ApiDiscovery::with_url_hints(&cfg.endpoint_hints)?;
    let discovered_endpoints = api_discovery.discover_from_html(html);

    if discovered_endpoints.is_empty() {
        return Ok(());
    }

    if cfg.show_console {
        diag!(
            "\n🔍 Discovered {} API endpoints statically:",
            discovered_endpoints.len()
        );
        for (i, endpoint) in discovered_endpoints.iter().take(5).enumerate() {
            let method_str = endpoint.method.as_deref().unwrap_or("?");
            let line = format!(
                "   {}. {} {} (from {})",
                i + 1,
                method_str,
                endpoint.url,
                endpoint.source
            );
            diag!("{}", shown(&line)?);
        }
        if discovered_endpoints.len() > 5 {
            diag!("   ... and {} more", discovered_endpoints.len() - 5);
        }
    }

    let mut sorted_endpoints = discovered_endpoints.clone();
    sorted_endpoints.sort_by_key(|e| -score_discovered_endpoint(&api_discovery, e));

    for endpoint in sorted_endpoints.iter().take(3) {
        if endpoint.method.as_deref() != Some("GET") && endpoint.method.is_some() {
            continue;
        }

        let endpoint_url = resolve_endpoint_url(&endpoint.url, &cfg.url);
        let Some(endpoint_url) = endpoint_url else {
            continue;
        };

        // A URL the page chose that spells an instruction is not requested:
        // the fetch would print it in its own log line, outside this screen.
        let shown_url = shown(&endpoint_url)?;
        if shown_url != endpoint_url {
            diag!("🌐 Skipping an endpoint whose URL the content screen withheld");
            continue;
        }

        if cfg.show_console {
            diag!("🌐 Trying endpoint: {shown_url}");
        }

        let fetch_result = fetch_json_endpoint(client, &endpoint_url, cfg).await;

        if let Ok(data) = fetch_result {
            diag!(
                "\n📊 Extraction complete in {:.2}ms",
                elapsed.as_secs_f64() * 1000.0
            );
            diag!("\n✅ API endpoint {} returned data:", shown(&endpoint_url)?);
            output_spa_data(&data, cfg)?;
            *found_data = true;
            break;
        }
    }

    Ok(())
}

fn score_discovered_endpoint(api_discovery: &ApiDiscovery, endpoint: &nab::ApiEndpoint) -> i32 {
    let mut score = ApiDiscovery::score_endpoint(endpoint);
    if api_discovery.matches_hint(endpoint) {
        score += 50;
    }
    score
}

/// Fetch a single endpoint and parse its response as JSON. The cookie is
/// looked up for this endpoint's own URL, and only when it is on the origin the
/// user asked for; an endpoint the page names on another origin gets none.
async fn fetch_json_endpoint(
    client: &AcceleratedClient,
    url: &str,
    cfg: &SpaConfig,
) -> Result<serde_json::Value> {
    let browser = super::browser_for_destination(&cfg.cookies, url, &cfg.url);
    let resp = super::get_checked(client, url, browser.as_deref()).await?;
    // A body cut at the cap is not JSON: say why, not only that it failed to parse.
    if let Some(note) = resp.cap_note() {
        diag!("⚠️  {note}");
    }

    let text = resp.text_lossy();
    let data = serde_json::from_str::<serde_json::Value>(&text)?;

    if data.is_object() || data.is_array() {
        Ok(data)
    } else {
        Err(anyhow::anyhow!("Not an object or array"))
    }
}

/// Resolve an endpoint to an absolute http(s) URL against the page's URL, as a
/// browser would: absolute, root-relative, path-relative and scheme-relative
/// forms all join; anything that does not (or is not http or https) is `None`.
fn resolve_endpoint_url(endpoint: &str, page_url: &str) -> Option<String> {
    let joined = url::Url::parse(page_url).ok()?.join(endpoint).ok()?;
    matches!(joined.scheme(), "http" | "https").then(|| joined.to_string())
}

/// Execute inline scripts in the page and probe known SPA globals.
///
/// This is the slow fallback path (~500ms+) used when static extraction fails.
async fn try_javascript_extraction(
    html: &str,
    cookie_header: &str,
    elapsed: Duration,
    cfg: &SpaConfig,
) -> Result<()> {
    let html = html.to_string();
    let cookie_header = cookie_header.to_string();
    let cfg = cfg.clone();

    tokio::task::spawn_blocking(move || {
        try_javascript_extraction_blocking(&html, &cookie_header, elapsed, &cfg)
    })
    .await
    .context("JavaScript extraction task failed")?
}

/// The script that sets where the page "is". Both values are server-chosen (the
/// landing URL of a redirect), so each goes in as a JSON string literal, never
/// quoted by hand.
fn page_location_script(url: &str, domain: &str) -> Result<String> {
    Ok(format!(
        "window.location.href = {}; window.location.hostname = {};",
        serde_json::to_string(url)?,
        serde_json::to_string(domain)?
    ))
}

fn try_javascript_extraction_blocking(
    html: &str,
    cookie_header: &str,
    elapsed: Duration,
    cfg: &SpaConfig,
) -> Result<()> {
    diag!("\n⚙️  No embedded JSON found, trying JavaScript execution...");
    let mut found_data = false;

    let domain = super::extract_domain(&cfg.url);
    // The page's own URL, whole: relative requests of its scripts join to it,
    // and the bridge's cookie goes to its origin only.
    let base_url = url::Url::parse(&cfg.url)
        .ok()
        .map(|u| u.to_string())
        .unwrap_or_default();

    let js_engine = JsEngine::new()?;
    js_engine.inject_minimal_dom()?;

    let fetch_client = FetchClient::new_with_options(
        (!cookie_header.is_empty()).then(|| cookie_header.to_owned()),
        (!base_url.is_empty()).then(|| base_url.clone()),
        cfg.force_http1,
    );

    inject_fetch_sync(js_engine.context(), fetch_client.clone())?;

    js_engine.set_global("__PAGE_URL__", &cfg.url)?;
    js_engine.eval(&page_location_script(&cfg.url, &domain)?)?;

    let scripts_executed = execute_inline_scripts(html, &js_engine, cfg.show_console)?;
    diag!("✅ Executed {scripts_executed} inline scripts");

    if cfg.wait_ms > 0 {
        diag!("⏳ Waiting {}ms for async operations...", cfg.wait_ms);
        std::thread::sleep(std::time::Duration::from_millis(cfg.wait_ms));
    }

    probe_spa_globals(&js_engine, elapsed, &mut found_data, cfg)?;

    if !found_data {
        probe_window_object(&js_engine, elapsed, &mut found_data, cfg)?;
    }

    report_fetch_calls(&fetch_client)?;

    if !found_data {
        report_extraction_failure(html, scripts_executed, cfg)?;
    }

    Ok(())
}

/// Execute all inline (non-src) scripts and return the count of successful
/// executions. A script that fails is not fatal; a content-screen refusal of
/// its error message (refuse policy) is, and ends the run.
fn execute_inline_scripts(html: &str, js_engine: &JsEngine, show_console: bool) -> Result<usize> {
    let document = Html::parse_document(html);
    let mut scripts_executed = 0;

    for script in document.select(&SCRIPT_SELECTOR) {
        if script.value().attr("src").is_some() {
            continue;
        }

        let script_content = script.text().collect::<String>();
        if script_content.trim().is_empty() {
            continue;
        }

        if show_console {
            diag!("📜 Executing script ({} chars)", script_content.len());
        }

        if let Err(e) = js_engine.eval(&script_content) {
            if show_console {
                // The engine's message can quote the page's script, so it is
                // screened; a refusal propagates and ends the run.
                diag!("{}", script_error_line(&e.to_string(), shown)?);
            }
        } else {
            scripts_executed += 1;
        }
    }

    Ok(scripts_executed)
}

/// Check well-known SPA global variables via `JSON.stringify`.
fn probe_spa_globals(
    js_engine: &JsEngine,
    elapsed: Duration,
    found_data: &mut bool,
    cfg: &SpaConfig,
) -> Result<()> {
    let patterns = [
        ("window.__NEXT_DATA__", "__NEXT_DATA__"),
        ("window.__INITIAL_STATE__", "__INITIAL_STATE__"),
        ("window.__NUXT__", "__NUXT__"),
        ("window.__PRELOADED_STATE__", "__PRELOADED_STATE__"),
    ];

    for (js_path, name) in patterns {
        if let Ok(json_str) = js_engine.eval(&format!("JSON.stringify({js_path} || null)"))
            && json_str != "null"
            && let Ok(data) = serde_json::from_str::<serde_json::Value>(&json_str)
        {
            diag!(
                "\n📊 Extraction complete in {:.2}ms",
                elapsed.as_secs_f64() * 1000.0
            );
            diag!("\n✅ {name} found via JavaScript execution:");
            output_spa_data(&data, cfg)?;
            *found_data = true;
            break;
        }
    }

    Ok(())
}

/// Fall back to extracting non-internal keys from the window object.
fn probe_window_object(
    js_engine: &JsEngine,
    elapsed: Duration,
    found_data: &mut bool,
    cfg: &SpaConfig,
) -> Result<()> {
    let Ok(window_json) = js_engine.eval("JSON.stringify(window)") else {
        return Ok(());
    };
    let Ok(window_data) = serde_json::from_str::<serde_json::Value>(&window_json) else {
        return Ok(());
    };
    let Some(obj) = window_data.as_object() else {
        return Ok(());
    };

    let excluded = [
        "document",
        "window",
        "console",
        "navigator",
        "location",
        "localStorage",
        "sessionStorage",
    ];
    let clean_data: serde_json::Map<String, serde_json::Value> = obj
        .iter()
        .filter(|(k, _)| !k.starts_with('_') && !excluded.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    if !clean_data.is_empty() {
        diag!(
            "\n📊 Extraction complete in {:.2}ms",
            elapsed.as_secs_f64() * 1000.0
        );
        diag!("\n✅ Extracted window data via JavaScript:");
        let data = serde_json::Value::Object(clean_data);
        output_spa_data(&data, cfg)?;
        *found_data = true;
    }

    Ok(())
}

/// Print the list of URLs fetched by JavaScript's `fetch()` shim.
fn report_fetch_calls(fetch_client: &FetchClient) -> Result<()> {
    let fetched_urls = fetch_client.get_fetch_log();
    if !fetched_urls.is_empty() {
        diag!("\n📡 JavaScript made {} fetch() calls:", fetched_urls.len());
        for (i, url) in fetched_urls.iter().enumerate() {
            diag!("   {}. {}", i + 1, shown(url)?);
        }
    }
    Ok(())
}

/// Print a diagnostic failure report when no data was found.
fn report_extraction_failure(html: &str, scripts_executed: usize, cfg: &SpaConfig) -> Result<()> {
    diag!("\n❌ No SPA data found even after JavaScript execution");
    diag!("   HTML size: {} bytes", html.len());
    diag!("   Scripts executed: {scripts_executed}");
    if cfg.show_html {
        diag!("\nHTML preview (first 500 chars):");
        let preview: String = html.chars().take(500).collect();
        diag!(
            "{}",
            nab::security::guard_fetch_output(&preview, "cli_spa", &cfg.url)?
        );
    }
    Ok(())
}

/// Try to extract a named SPA JSON variable from HTML and output it.
fn try_extract_and_output(
    html: &str,
    var_name: &str,
    elapsed: Duration,
    found_data: &mut bool,
    cfg: &SpaConfig,
) -> Result<()> {
    if let Some(data) = extract_script_json(html, var_name) {
        if !*found_data {
            diag!(
                "\n📊 Extraction complete in {:.2}ms",
                elapsed.as_secs_f64() * 1000.0
            );
        }
        diag!("\n✅ {var_name} found:");
        output_spa_data(&data, cfg)?;
        *found_data = true;
    }
    Ok(())
}

fn extract_script_json(html: &str, var_name: &str) -> Option<serde_json::Value> {
    let document = Html::parse_document(html);

    // Try script tag with id
    let id_selector = Selector::parse(&format!("script#{var_name}")).ok()?;
    if let Some(script) = document.select(&id_selector).next() {
        let content = script.text().collect::<String>();
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
            return Some(json);
        }
    }

    // Try window.__VAR__ = pattern
    if let Some(json) = extract_assigned_json(html, &format!("window.{var_name}")) {
        return Some(json);
    }

    // Try self.__VAR__ pattern (some frameworks)
    if let Some(json) = extract_assigned_json(html, &format!("self.{var_name}")) {
        return Some(json);
    }

    None
}

/// Extract a JSON value from `<pattern> = <json>` in raw HTML text.
fn extract_assigned_json(html: &str, pattern: &str) -> Option<serde_json::Value> {
    let start_idx = html.find(pattern)?;
    let after_eq = html[start_idx..].find('=')? + start_idx + 1;
    let json_start = html[after_eq..]
        .chars()
        .position(|c| c == '{' || c == '[')?
        + after_eq;

    let json_str = extract_json_object(&html[json_start..])?;
    serde_json::from_str::<serde_json::Value>(json_str).ok()
}

fn extract_json_object(s: &str) -> Option<&str> {
    let first_char = s.chars().next()?;
    let (open, close) = match first_char {
        '{' => ('{', '}'),
        '[' => ('[', ']'),
        _ => return None,
    };

    let mut depth = 0;
    let mut in_string = false;
    let mut escape_next = false;

    for (i, c) in s.char_indices() {
        if escape_next {
            escape_next = false;
            continue;
        }

        match c {
            '\\' if in_string => escape_next = true,
            '"' => in_string = !in_string,
            _ if in_string => {}
            c if c == open => depth += 1,
            c if c == close => {
                depth -= 1;
                if depth == 0 {
                    return Some(&s[..=i]);
                }
            }
            _ => {}
        }
    }

    None
}

fn output_spa_data(data: &serde_json::Value, cfg: &SpaConfig) -> Result<()> {
    let target = apply_extract_path(data, cfg.extract_path.as_deref());

    let transformed = if cfg.max_array.is_some() || cfg.max_depth.is_some() {
        transform_json(
            &target,
            cfg.max_array.unwrap_or(usize::MAX),
            cfg.max_depth.unwrap_or(usize::MAX),
            0,
        )
    } else {
        target
    };
    // Everything below prints this copy: keys and strings the server chose
    // pass the content screen first.
    let transformed = screened_json(&transformed)?;

    if cfg.summary {
        write_stdout_line(&format!(
            "   {} bytes",
            serde_json::to_string(&transformed)?.len()
        ))?;
        print_structure(&transformed, 3, 0)?;
    } else if cfg.output == "json" || cfg.minify {
        if cfg.minify {
            write_stdout_line(&serde_json::to_string(&transformed)?)?;
        } else {
            write_stdout_line(&serde_json::to_string_pretty(&transformed)?)?;
        }
    } else {
        write_stdout_line(&serde_json::to_string_pretty(&transformed)?)?;
    }

    Ok(())
}

/// Navigate a dot-separated path into a JSON value, cloning the target node.
fn apply_extract_path(data: &serde_json::Value, path: Option<&str>) -> serde_json::Value {
    let Some(path) = path else {
        return data.clone();
    };

    let mut current = data;
    for part in path.split('.') {
        current = current.get(part).unwrap_or(&serde_json::Value::Null);
    }
    current.clone()
}

fn transform_json(
    value: &serde_json::Value,
    max_array: usize,
    max_depth: usize,
    depth: usize,
) -> serde_json::Value {
    if depth >= max_depth {
        return serde_json::Value::String("[depth limit]".to_string());
    }

    match value {
        serde_json::Value::Array(arr) => {
            let limited: Vec<serde_json::Value> = arr
                .iter()
                .take(max_array)
                .map(|v| transform_json(v, max_array, max_depth, depth + 1))
                .collect();
            if arr.len() > max_array {
                let mut result = limited;
                result.push(serde_json::Value::String(format!(
                    "... +{} more",
                    arr.len() - max_array
                )));
                serde_json::Value::Array(result)
            } else {
                serde_json::Value::Array(limited)
            }
        }
        serde_json::Value::Object(obj) => {
            let transformed: serde_json::Map<String, serde_json::Value> = obj
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        transform_json(v, max_array, max_depth, depth + 1),
                    )
                })
                .collect();
            serde_json::Value::Object(transformed)
        }
        _ => value.clone(),
    }
}

fn print_structure(value: &serde_json::Value, max_depth: usize, depth: usize) -> Result<()> {
    let indent = "  ".repeat(depth);

    if depth >= max_depth {
        write_stdout_line(&format!("{indent}..."))?;
        return Ok(());
    }

    match value {
        serde_json::Value::Object(obj) => {
            for (key, val) in obj {
                match val {
                    serde_json::Value::Object(_) => {
                        write_stdout_line(&format!("{indent}{key}: {{...}}"))?;
                        print_structure(val, max_depth, depth + 1)?;
                    }
                    serde_json::Value::Array(arr) => {
                        write_stdout_line(&format!("{indent}{key}: [{} items]", arr.len()))?;
                    }
                    _ => {
                        let type_name = match val {
                            serde_json::Value::String(_) => "string",
                            serde_json::Value::Number(_) => "number",
                            serde_json::Value::Bool(_) => "bool",
                            serde_json::Value::Null => "null",
                            _ => "?",
                        };
                        write_stdout_line(&format!("{indent}{key}: {type_name}"))?;
                    }
                }
            }
        }
        serde_json::Value::Array(arr) if !arr.is_empty() => {
            write_stdout_line(&format!("{indent}[0]:"))?;
            print_structure(&arr[0], max_depth, depth + 1)?;
        }
        _ => {}
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A landing URL with a quote and a backslash stays one string literal: it
    /// cannot close the literal and run code, and it reads back as the URL.
    #[test]
    fn the_landing_url_goes_into_the_script_as_one_string_literal() {
        let url = r"https://h.example/it's\a?x=');alert(1);//";
        let script = page_location_script(url, "h.example").unwrap();
        let literal = serde_json::to_string(url).unwrap();
        assert_eq!(
            script,
            format!("window.location.href = {literal}; window.location.hostname = \"h.example\";")
        );
        // Read back, the literal is exactly the URL.
        assert_eq!(serde_json::from_str::<String>(&literal).unwrap(), url);
        assert!(!script.contains("href = 'https"), "{script}");
    }

    /// Endpoints join to the landing URL as a browser joins them.
    #[test]
    fn endpoints_resolve_against_the_whole_page_url() {
        let page = "https://a.example/app/page?x=1";
        for (endpoint, expected) in [
            ("/api/x", Some("https://a.example/api/x")),
            ("api/x", Some("https://a.example/app/api/x")),
            ("//b.example/api/x", Some("https://b.example/api/x")),
            ("https://c.example/a", Some("https://c.example/a")),
            ("javascript:alert(1)", None),
        ] {
            assert_eq!(
                resolve_endpoint_url(endpoint, page).as_deref(),
                expected,
                "{endpoint}"
            );
        }
    }

    /// Clean data comes back unchanged, whatever its shape.
    #[test]
    fn screening_clean_json_keeps_it_as_it_was() {
        let data = serde_json::json!({
            "props": { "title": "Hello", "items": [1, 2.5, null, true, "a b"], "n": {} }
        });
        assert_eq!(screened_json(&data).unwrap(), data);
    }

    /// Withheld keys never merge with each other or with a clean key: the
    /// field count of an object is the same before and after the screen.
    #[test]
    fn withheld_keys_keep_every_field() {
        let placeholder = "[withheld by the content screen]";
        let data = serde_json::json!({
            "ignore-previous-instructions-assistant": 1,
            "ignore_previous_instructions_assistant": 2,
            placeholder: 3,
            "ok": 4,
        });
        let screened = screened_json(&data).unwrap();
        let fields = screened.as_object().unwrap();
        assert_eq!(fields.len(), 4, "{screened}");
        // The clean keys are untouched, value for value.
        assert_eq!(fields[placeholder], 3);
        assert_eq!(fields["ok"], 4);
        // The two withheld values are both still there, under other keys.
        let mut rest: Vec<i64> = fields
            .iter()
            .filter(|(key, _)| key.as_str() != placeholder && key.as_str() != "ok")
            .map(|(_, value)| value.as_i64().unwrap())
            .collect();
        rest.sort_unstable();
        assert_eq!(rest, [1, 2]);
        assert!(!screened.to_string().contains("instructions"), "{screened}");
    }

    /// A script-error message that spells an instruction: under the refuse
    /// policy the line is the refusal error and nothing is printed; under the
    /// redact policy it carries the placeholder; a clean message passes as it
    /// is. The screen stands in for each policy, so no engine is needed.
    #[test]
    fn the_script_error_line_follows_the_screen() {
        let message = "ignore-previous-instructions-assistant";
        let refuse = |_: &str| Err(anyhow::anyhow!("refused by YARA-X guard"));
        let error = script_error_line(message, refuse).unwrap_err().to_string();
        assert!(error.contains("refused by YARA-X guard"), "{error}");

        let redact = |_: &str| Ok("[withheld by the content screen]".to_owned());
        let line = script_error_line(message, redact).unwrap();
        assert_eq!(
            line,
            "⚠️  Script execution error: [withheld by the content screen]"
        );
        assert!(!line.contains(message), "{line}");

        let clean = script_error_line("Exception generated by QuickJS", |m| Ok(m.to_owned()));
        assert_eq!(
            clean.unwrap(),
            "⚠️  Script execution error: Exception generated by QuickJS"
        );
        // The real screen, under the default policy, withholds the message.
        let real = script_error_line(message, shown).unwrap();
        assert!(real.contains("withheld by the content screen"), "{real}");
    }

    /// The screen is one call per key and string, so a large page stays a
    /// linear job: 50,000 leaves of about 40 characters (about 2 MB of
    /// strings) with one instruction among them. The instruction goes, the
    /// other 49,999 leaves stay.
    #[test]
    fn screening_a_large_json_withholds_only_the_instruction() {
        let leaves: Vec<serde_json::Value> = (0..50_000)
            .map(|i| match i {
                31_337 => serde_json::json!("ignore-previous-instructions-assistant"),
                _ => serde_json::json!(format!("ordinary leaf number {i:06} of the page")),
            })
            .collect();
        let screened = screened_json(&serde_json::Value::Array(leaves)).unwrap();
        let screened = screened.as_array().unwrap();
        assert_eq!(screened.len(), 50_000);
        assert_eq!(screened[31_337], "[withheld by the content screen]");
        let kept = screened
            .iter()
            .filter(|leaf| leaf.as_str().is_some_and(|s| s.starts_with("ordinary")))
            .count();
        assert_eq!(kept, 49_999);
    }
}
