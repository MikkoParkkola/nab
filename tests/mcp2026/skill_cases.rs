// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! The nab skill over the Skills extension (SEP-2640, MIK-11110), offline:
//! the built `nab-mcp` is launched over stdio and asked `server/discover`,
//! `skills/list`, `skills/get` and `resources/read` for revision 2026-07-28.
//! A 2025-11-25 session gets no extension field.

use serde_json::{Value, json};

use crate::check::{self, Check};
use crate::harness::{Answer, Exchange, StdioChild};
use crate::wire::{self, Caps, Field};

const SKILL_URI: &str = "skill://nab/SKILL.md";
const EXTENSION: &str = "io.modelcontextprotocol/skills";

fn skill_file() -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin/skills/nab/SKILL.md");
    std::fs::read(path).expect("plugin/skills/nab/SKILL.md")
}

fn exch(pipe: &mut StdioChild, message: &Value) -> Exchange {
    pipe.exchange(message, wire::TWO, Answer::Record)
}

fn result_of(exchange: &Exchange) -> Result<&Value, String> {
    Ok(&check::stdio_success(exchange)?["result"])
}

fn request(method: &str, params: &Value) -> Value {
    wire::call(
        method,
        params,
        Some(wire::id_num()),
        Field::Value(wire::V2026),
        Caps::Empty,
    )
}

#[test]
fn skill_over_stdio_2026() {
    check::ok(skill_over_stdio());
}

fn skill_over_stdio() -> Check {
    let mut child = StdioChild::start();

    let discover = exch(
        &mut child,
        &wire::discover(wire::id_num(), Field::Value(wire::V2026), Caps::Empty),
    );
    let found = result_of(&discover)?;
    // Claude Code 2.1.349 stays on the 2025 path (no skills/list) when the
    // answer carries no serverInfo, so the answer must name the server.
    if found["serverInfo"]["name"] != "nab" || !found["serverInfo"]["version"].is_string() {
        return Err(format!(
            "discover lacks serverInfo: {}",
            check::short(found)
        ));
    }
    if found["capabilities"]["extensions"][EXTENSION] != json!({}) {
        return Err(format!(
            "discover lacks the extension: {}",
            check::short(found)
        ));
    }
    if found["capabilities"].get("resources").is_none() {
        return Err("the extension needs the resources capability".into());
    }

    let list = exch(&mut child, &request("skills/list", &json!({})));
    let listed = result_of(&list)?;
    check::list_meta_2026(listed, "public")?;
    let entries = listed["skills"].as_array().ok_or("no skills array")?;
    let [entry] = entries.as_slice() else {
        return Err(format!("wanted one skill, got {}", entries.len()));
    };
    check_entry(entry)?;

    let get = exch(
        &mut child,
        &request("skills/get", &json!({ "uri": SKILL_URI })),
    );
    let got = result_of(&get)?;
    check::want_complete(got)?;
    if &got["skill"] != entry {
        return Err("skills/get differs from the listing entry".into());
    }
    let unknown = exch(
        &mut child,
        &request("skills/get", &json!({ "uri": "skill://nab/other.md" })),
    );
    let refused = unknown
        .response
        .as_ref()
        .ok_or("no answer for an unknown skill")?;
    check::jsonrpc_error(refused, &wire::id_num(), -32602)?;
    let unread = exch(
        &mut child,
        &request("resources/read", &json!({ "uri": "skill://nab/other.md" })),
    );
    let refused = unread
        .response
        .as_ref()
        .ok_or("no answer for an unknown skill read")?;
    check::jsonrpc_error(refused, &wire::id_num(), -32602)?;

    let read = exch(
        &mut child,
        &request("resources/read", &json!({ "uri": SKILL_URI })),
    );
    let body = result_of(&read)?;
    let item = &body["contents"][0];
    let bytes = skill_file();
    if item["text"].as_str().map(str::as_bytes) != Some(bytes.as_slice()) {
        return Err("resources/read text is not the SKILL.md bytes".into());
    }
    if item["mimeType"] != "text/markdown" {
        return Err(format!("mimeType {}", item["mimeType"]));
    }
    // The listing's digest and size describe exactly what was read.
    let resource = &entry["resources"][0];
    let digest = format!(
        "sha256:{}",
        check::hex_sha256(item["text"].as_str().unwrap().as_bytes())
    );
    if resource["digest"] != digest || resource["size"] != bytes.len() {
        return Err(format!("digest/size do not match the read: {resource}"));
    }
    installed_copy_has_the_advertised_digest(resource)
}

/// `nab mcp install --client claude-code` into a throwaway home writes a file
/// whose sha256 is the digest `skills/list` advertises: the served copy and the
/// installed copy are one file. Unix only: the Windows home lookup ignores the
/// environment override, so there the command could touch the real home.
#[cfg(not(unix))]
fn installed_copy_has_the_advertised_digest(_resource: &Value) -> Check {
    Ok(())
}

#[cfg(unix)]
fn installed_copy_has_the_advertised_digest(resource: &Value) -> Check {
    let home = tempfile::tempdir().map_err(|error| error.to_string())?;
    let run = std::process::Command::new(env!("CARGO_BIN_EXE_nab"))
        .args(["mcp", "install", "--client", "claude-code"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .output()
        .map_err(|error| error.to_string())?;
    if !run.status.success() {
        return Err(format!(
            "nab mcp install failed: {}",
            String::from_utf8_lossy(&run.stderr)
        ));
    }
    let installed = std::fs::read(home.path().join(".claude/skills/nab/SKILL.md"))
        .map_err(|error| format!("no installed file: {error}"))?;
    let digest = format!("sha256:{}", check::hex_sha256(&installed));
    if resource["digest"] != digest {
        return Err(format!(
            "installed {digest}, advertised {}",
            resource["digest"]
        ));
    }
    Ok(())
}

/// One skill entry, checked against the spec's shapes. The URI, the final
/// segment of the skill path and `frontmatter.name` are separate assertions:
/// the URI's own last segment is `SKILL.md`, not the name.
fn check_entry(entry: &Value) -> Check {
    if entry["uri"] != SKILL_URI {
        return Err(format!("entry uri {}", entry["uri"]));
    }
    let path = SKILL_URI
        .strip_prefix("skill://")
        .and_then(|rest| rest.strip_suffix("/SKILL.md"))
        .ok_or("not skill://<skill-path>/SKILL.md")?;
    if path.rsplit('/').next() != entry["frontmatter"]["name"].as_str() {
        return Err("the skill path's final segment is not frontmatter.name".into());
    }
    for key in ["name", "description"] {
        if !entry["frontmatter"][key].is_string() {
            return Err(format!("frontmatter lacks {key}"));
        }
    }
    let resources = entry["resources"]
        .as_array()
        .ok_or("resources is not an array")?;
    let [file] = resources.as_slice() else {
        return Err(format!("wanted one file, got {}", resources.len()));
    };
    let digest = file["digest"].as_str().ok_or("no digest")?;
    let hex = digest
        .strip_prefix("sha256:")
        .ok_or("digest lacks sha256:")?;
    if hex.len() != 64 || !hex.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')) {
        return Err(format!("digest {digest}"));
    }
    if file["uri"] != SKILL_URI || file["size"].as_u64().is_none() {
        return Err(format!("resource entry {file}"));
    }
    Ok(())
}

#[test]
fn a_2025_session_gets_no_extension_field() {
    check::ok(no_extension_in_2025());
}

fn no_extension_in_2025() -> Check {
    let mut child = StdioChild::start();
    let init = exch(
        &mut child,
        &wire::initialize(wire::V2025, Field::Absent, json!({})),
    );
    let body = check::stdio_success(&init)?;
    check::protocol_version(body, wire::V2025)?;
    if body["result"]["capabilities"].get("extensions").is_some() {
        return Err(format!(
            "2025 capabilities: {}",
            check::short(&body["result"])
        ));
    }
    // The skill is a 2026 feature: the same requests on a 2025 session find
    // nothing (no list method, no such resource).
    let list = exch(
        &mut child,
        &wire::call(
            "skills/list",
            &json!({}),
            Some(wire::id_num()),
            Field::Absent,
            Caps::Absent,
        ),
    );
    let answer = list.response.as_ref().ok_or("no answer to skills/list")?;
    check::jsonrpc_error(answer, &wire::id_num(), -32601)?;
    let read = exch(
        &mut child,
        &wire::resource(
            "resources/read",
            SKILL_URI,
            wire::id_num(),
            Field::Absent,
            Caps::Absent,
        ),
    );
    let answer = read.response.as_ref().ok_or("no answer to the read")?;
    if answer.get("error").is_none() || answer.get("result").is_some() {
        return Err(format!(
            "a 2025 read served the skill: {}",
            check::short(answer)
        ));
    }
    Ok(())
}
