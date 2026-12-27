// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-10487 SCHEMA.4 (nab half): what the tool list costs a client on every
//! turn, and a budget that keeps it from growing back unseen.
//!
//! The list is `tools/list` as the server builds it. Sizes are bytes of compact
//! JSON (not characters, not tokens): no tokenizer is needed, and a client's own
//! count moves with the list. Per tool the table splits the cost into the
//! tool's own description, the text of the parameter descriptions, and the
//! output schema.
//!
//! The server serves two lists from one builder, `prepared_tools(execution)`:
//! the 2025 list passes `true` and adds an `execution` entry to two tools, the
//! 2026 list passes `false`. The larger one is measured, so the budget covers
//! every list a client can receive.

use serde_json::Value;

/// The most bytes the whole tool list may take. Raise it only with a reason
/// written next to the change.
/// 20,124 + 250 for `pages` of `fetch`: only the caller can say that it wants
/// the rest of a list, since each page is one more request to the site.
/// Then 230 more for `pictures` of `fetch`: a page's pictures cost seconds
/// each, so only the caller can say that it wants them.
const BUDGET_BYTES: usize = 20_604;

fn bytes(value: &Value) -> usize {
    value.to_string().len()
}

/// The length of every `description` string under `value`, added up.
fn description_text(value: &Value) -> usize {
    match value {
        Value::Object(map) => map
            .iter()
            .map(|(key, inner)| match (key.as_str(), inner) {
                ("description", Value::String(text)) => text.len(),
                _ => description_text(inner),
            })
            .sum(),
        Value::Array(items) => items.iter().map(description_text).sum(),
        _ => 0,
    }
}

/// One entry per tool, largest first: `name total (d tool description, p
/// parameter text, o output schema)`, bytes each.
fn table(tools: &[Value]) -> Vec<String> {
    let mut rows: Vec<(usize, String)> = tools
        .iter()
        .map(|tool| {
            let name = tool["name"].as_str().unwrap_or("?");
            let own = tool["description"].as_str().map_or(0, str::len);
            let params = description_text(&tool["inputSchema"]);
            let output = bytes(&tool["outputSchema"]);
            let all = bytes(tool);
            (all, format!("{name} {all} (d{own} p{params} o{output})"))
        })
        .collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.0));
    let mut lines: Vec<String> = rows.into_iter().map(|(_, line)| line).collect();
    lines.push(format!("{} tools", tools.len()));
    lines
}

fn listed(execution: bool) -> Vec<Value> {
    let value = serde_json::to_value(crate::prepared_tools(execution)).expect("tools serialize");
    value.as_array().expect("a list of tools").clone()
}

/// The bytes of the whole list as the server sends it: every tool plus the
/// brackets and commas of the array.
fn whole(tools: &[Value]) -> usize {
    bytes(&Value::Array(tools.to_vec()))
}

/// The tool list stays under its budget. The failure text is the per-tool
/// table, so a CI log shows where the bytes are.
#[test]
fn the_tool_list_stays_under_its_budget() {
    let with_execution = listed(true);
    let total = whole(&with_execution);
    let without = whole(&listed(false));
    assert!(
        without <= total,
        "the list without `execution` ({without}) is larger than the list with it ({total})"
    );
    assert!(
        total <= BUDGET_BYTES,
        "the tool list is {total} bytes, over the budget of {BUDGET_BYTES}: {}",
        table(&with_execution).join("; ")
    );
}
