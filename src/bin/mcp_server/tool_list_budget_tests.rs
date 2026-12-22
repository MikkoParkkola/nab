//! MIK-10487 SCHEMA.4 (nab half): what the tool list costs a client on every
//! turn, and a budget that keeps it from growing back unseen.
//!
//! The list is `tools/list` as the server builds it. Sizes are characters of
//! compact JSON, not tokens: no tokenizer is needed, and a client's own count
//! moves with the list. Per tool the table splits the cost into the tool's own
//! description, the text of the parameter descriptions, and the output schema.

use serde_json::Value;

/// The most characters the whole tool list may take. Raise it only with a
/// reason written next to the change; lower it whenever the list shrinks.
const BUDGET_CHARS: usize = 0;

fn chars(value: &Value) -> usize {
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

/// One line per tool, largest first, and the total on the last line.
fn table(tools: &[Value]) -> Vec<String> {
    let mut rows: Vec<(usize, String)> = tools
        .iter()
        .map(|tool| {
            let name = tool["name"].as_str().unwrap_or("?");
            let own = tool["description"].as_str().map_or(0, str::len);
            let params = description_text(&tool["inputSchema"]);
            let output = chars(&tool["outputSchema"]);
            let all = chars(tool);
            (
                all,
                format!(
                    "{name}: {all} chars (tool description {own}, parameter text {params}, output schema {output})"
                ),
            )
        })
        .collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.0));
    let mut lines: Vec<String> = rows.into_iter().map(|(_, line)| line).collect();
    let total: usize = tools.iter().map(chars).sum();
    lines.push(format!("total: {total} chars, {} tools", tools.len()));
    lines
}

/// The tool list stays under its budget. The failure text is the per-tool
/// table, so a CI log shows where the characters are.
#[test]
fn the_tool_list_stays_under_its_budget() {
    let listed = serde_json::to_value(crate::prepared_tools(false)).expect("tools serialize");
    let tools = listed.as_array().expect("a list of tools");
    let total: usize = tools.iter().map(chars).sum();
    assert!(
        total <= BUDGET_CHARS,
        "the tool list is {total} chars, over the budget of {BUDGET_CHARS}:\n{}",
        table(tools).join("\n")
    );
}
