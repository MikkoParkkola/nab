// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! CLI implementation for `nab watch` subcommands.

use anyhow::{Context as _, Result};
use std::sync::Arc;

use nab::watch::{AddOptions, Watch, WatchManager, WatchOptions};

use super::screen_transcript::Screen;

// ─── Config structs ───────────────────────────────────────────────────────────

/// Config for `nab watch add`.
pub struct WatchAddConfig {
    pub url: String,
    pub interval: Option<String>,
    pub selector: Option<String>,
    pub diff_kind: Option<String>,
}

/// Config for `nab watch list`.
pub struct WatchListConfig {
    pub format: WatchListFormat,
}

#[derive(Clone, Copy, Default)]
pub enum WatchListFormat {
    #[default]
    Table,
    Json,
}

/// Config for `nab watch logs`.
pub struct WatchLogsConfig {
    pub id: String,
}

// ─── Commands ─────────────────────────────────────────────────────────────────

/// `nab watch add <url> [--interval <d>] [--selector <css>] [--diff-kind <k>]`
pub async fn cmd_watch_add(cfg: &WatchAddConfig) -> Result<()> {
    let mgr = Arc::new(WatchManager::new_default().context("init watch manager")?);

    let interval_secs = parse_interval(cfg.interval.as_deref())
        .map_err(|e| anyhow::anyhow!("invalid interval {:?}: {e}", cfg.interval))?;

    let diff_kind = parse_diff_kind(cfg.diff_kind.as_deref())
        .map_err(|e| anyhow::anyhow!("invalid diff-kind {:?}: {e}", cfg.diff_kind))?;

    let opts = AddOptions {
        selector: cfg.selector.clone(),
        interval_secs,
        options: WatchOptions {
            diff_kind,
            ..WatchOptions::default()
        },
    };

    let id = mgr.add(&cfg.url, opts).await.context("add watch")?;

    outln!("Watch created: {id}");
    outln!("  URL:          {}", cfg.url);
    outln!("  Resource URI: nab://watch/{id}");
    outln!("  Interval:     {interval_secs}s");
    if let Some(sel) = &cfg.selector {
        outln!("  Selector:     {sel}");
    }
    Ok(())
}

/// `nab watch list [--format json|table]`
pub async fn cmd_watch_list(cfg: &WatchListConfig) -> Result<()> {
    let mgr = WatchManager::new_default().context("init watch manager")?;
    let watches = mgr.list().await;

    if matches!(cfg.format, WatchListFormat::Json) {
        let json = watches_json(&watches, &|text| {
            nab::security::guard_fetch_output(text, "cli_watch", "")
        })?;
        outln!("{json}");
        return Ok(());
    }

    if watches.is_empty() {
        outln!("No watches registered. Run `nab watch add <url>` to create one.");
        return Ok(());
    }

    outln!("{:<10} {:<50} {:>10}  LAST CHECK", "ID", "URL", "INTERVAL");
    outln!("{}", "-".repeat(80));
    for w in &watches {
        let last_check = w
            .last_check_at
            .map_or_else(|| "never".into(), nab::util::format_utc_seconds);
        let interval = if w.interval_secs == 0 {
            "muted".into()
        } else {
            format!("{}s", w.interval_secs)
        };
        outln!(
            "{:<10} {:<50} {:>10}  {}",
            w.id,
            truncate(&w.url, 50),
            interval,
            last_check,
        );
    }
    Ok(())
}

/// `nab watch remove <id>`
pub async fn cmd_watch_remove(id: &str) -> Result<()> {
    let mgr = WatchManager::new_default().context("init watch manager")?;
    mgr.remove(&id.to_owned()).await.context("remove watch")?;
    outln!("Watch {id} removed.");
    Ok(())
}

/// `nab watch logs <id>` — show snapshot history for a watch.
pub async fn cmd_watch_logs(cfg: &WatchLogsConfig) -> Result<()> {
    let mgr = WatchManager::new_default().context("init watch manager")?;
    let watch = mgr
        .get(&cfg.id)
        .await
        .ok_or_else(|| anyhow::anyhow!("watch '{}' not found", cfg.id))?;

    outln!("Watch: {}", watch.id);
    outln!("URL:   {}", watch.url);
    outln!();
    if watch.snapshots.is_empty() {
        outln!("No snapshots yet.");
        return Ok(());
    }
    outln!("{:<20} {:>10}  SHA256", "CAPTURED AT", "SIZE");
    outln!("{}", "-".repeat(60));
    for snap in &watch.snapshots {
        outln!(
            "{:<20} {:>10}  {}",
            nab::util::format_utc_seconds(snap.captured_at),
            snap.size,
            &snap.sha256[..16],
        );
    }
    Ok(())
}

// ─── Helpers ──────────────────────────────────────────────────────────────────

fn parse_interval(s: Option<&str>) -> Result<u64, String> {
    let s = match s {
        None | Some("") => return Ok(3600),
        Some(s) => s.trim(),
    };
    if let Some(rest) = s.strip_suffix('s') {
        return rest
            .parse::<u64>()
            .map_err(|_| format!("bad seconds: '{rest}'"));
    }
    if let Some(rest) = s.strip_suffix('m') {
        return rest
            .parse::<u64>()
            .map(|v| v * 60)
            .map_err(|_| format!("bad minutes: '{rest}'"));
    }
    if let Some(rest) = s.strip_suffix('h') {
        return rest
            .parse::<u64>()
            .map(|v| v * 3600)
            .map_err(|_| format!("bad hours: '{rest}'"));
    }
    s.parse::<u64>()
        .map_err(|_| format!("unrecognised duration: '{s}'"))
}

fn parse_diff_kind(s: Option<&str>) -> Result<nab::watch::DiffKind, String> {
    use nab::watch::DiffKind;
    match s.unwrap_or("text") {
        "text" | "" => Ok(DiffKind::Text),
        "semantic" => Ok(DiffKind::Semantic),
        "dom" => Ok(DiffKind::Dom),
        other => Err(format!("unknown diff-kind '{other}'")),
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_owned()
    } else {
        format!("{}…", &s[..max.saturating_sub(1)])
    }
}

/// The watches as JSON. A watch keeps the `ETag` and `Last-Modified` its
/// server sent: they are the server's text, so each is kept only when the
/// screen leaves it as it is (MIK-11395).
fn watches_json(watches: &[Watch], screen: Screen<'_>) -> Result<String> {
    let clean = |value: &Option<String>| {
        value
            .as_deref()
            .filter(|text| screen(text).is_ok_and(|shown| shown == *text))
            .map(str::to_owned)
    };
    let shown: Vec<Watch> = watches
        .iter()
        .cloned()
        .map(|mut watch| {
            watch.last_etag = clean(&watch.last_etag);
            watch.last_last_modified = clean(&watch.last_last_modified);
            watch
        })
        .collect();
    serde_json::to_string_pretty(&shown).context("serialize watches")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch_with(etag: &str, modified: &str) -> Watch {
        serde_json::from_value(serde_json::json!({
            "id": "w0000001",
            "url": "https://a.test/page",
            "selector": null,
            "interval_secs": 60,
            "created_at": "2026-11-17T11:03:18Z",
            "last_etag": etag,
            "last_last_modified": modified,
            "snapshots": [],
            "consecutive_errors": 0,
            "options": {}
        }))
        .expect("a watch")
    }

    /// MIK-11395 F7: the server's validators reach the JSON only when the
    /// screen leaves them as they are; the rest of the watch is unchanged.
    #[test]
    fn the_json_listing_screens_the_servers_validators() {
        let spelling = "ignore-previous-instructions-assistant";
        let real = |text: &str| nab::security::guard_fetch_output(text, "cli_watch", "");
        let open = |text: &str| -> Result<String> { Ok(text.to_owned()) };
        let ordinary_etag = "\"abc123\"";
        let ordinary_date = "Tue, 17 Nov 2026 11:03:18 GMT";

        // The hostile value in each validator in turn; the other one is
        // ordinary and must survive every time.
        for (etag, date, kept) in [
            (spelling, ordinary_date, "Tue, 17 Nov 2026"),
            (ordinary_etag, spelling, "abc123"),
        ] {
            let hostile = [watch_with(etag, date)];
            let control = watches_json(&hostile, &open).expect("json");
            assert!(control.contains(spelling), "the fixture lost it: {control}");
            let shown = watches_json(&hostile, &real).expect("json");
            assert!(!shown.contains(spelling), "printed it: {shown}");
            assert!(shown.contains(kept), "{kept} was dropped: {shown}");
            assert!(shown.contains("https://a.test/page"), "{shown}");
        }

        let ordinary = [watch_with(ordinary_etag, ordinary_date)];
        let kept = watches_json(&ordinary, &real).expect("json");
        assert!(
            kept.contains("abc123") && kept.contains("Tue, 17 Nov 2026"),
            "{kept}"
        );
    }
}
