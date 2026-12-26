// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Revision `2026-07-28` for one process.
//!
//! One classifier reads the selecting field. One dispatcher writes the
//! JSON-RPC bytes. The SDK hook only carries the answer to the wire.
//! Design event, recorded here because the ratified design file stays frozen:
//! a typed `ServerMessage` drops `resultType` and `cacheScope`, so every 2026
//! result is raw JSON. A malformed params object of a served method is
//! `-32600`. An unknown tool name stays a tool error.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use rust_mcp_sdk::mcp_http::{Answer, Ingress, IngressHook, install_ingress};
use rust_mcp_sdk::schema::schema_utils::SdkError;
use rust_mcp_sdk::schema::{
    CallToolRequestParams, CallToolResult, CompleteRequestParams, GetPromptRequestParams,
    ListPromptsResult, ListResourcesResult, ListToolsResult, ProtocolVersion,
    ReadResourceRequestParams, RpcError,
};
use serde_json::{Value, json};

use nab::watch::WatchManager;

use crate::ask::{self, Ask};
use crate::completion;
use crate::skills;
use crate::tools::fetch::ArticleAccess;

const PROTO: &str = "io.modelcontextprotocol/protocolVersion";
const CAPS: &str = "io.modelcontextprotocol/clientCapabilities";
const V2026: &str = "2026-07-28";
const V2025: &str = "2025-11-25";
const HEADER: &str = "mcp-protocol-version";

pub(crate) fn install(watch: Arc<WatchManager>) {
    install_ingress(Arc::new(NabHook { watch }));
}

struct NabHook {
    watch: Arc<WatchManager>,
}

impl IngressHook for NabHook {
    fn on_ingress<'a>(
        &'a self,
        ingress: Ingress<'a>,
    ) -> Pin<Box<dyn Future<Output = Answer> + Send + 'a>> {
        Box::pin(self.answer(ingress))
    }
}

impl NabHook {
    async fn answer(&self, ingress: Ingress<'_>) -> Answer {
        // Nab's SDK dependency always enables `hyper-server`, so `Ingress::Http`
        // is present in this crate. The variant is cfg-gated inside the SDK.
        match ingress {
            Ingress::Http {
                method,
                headers,
                body,
            } => self.http(method, headers, body).await,
            Ingress::Stdio {
                message,
                initialized,
            } => {
                let Ok(value) = serde_json::to_value(message) else {
                    return Answer::Continue;
                };
                self.stdio(&value, initialized).await
            }
        }
    }

    async fn http(&self, method: &http::Method, headers: &http::HeaderMap, body: &str) -> Answer {
        if *method == http::Method::GET || *method == http::Method::DELETE {
            return if header_text(headers) == Some(V2026) {
                http_400()
            } else {
                Answer::Continue
            };
        }
        if *method != http::Method::POST {
            return Answer::Continue;
        }
        let message = serde_json::from_str(body).unwrap_or(Value::Null);
        let header = header_text(headers);
        let name = method_name(&message);
        let field = selecting_field(&message);
        let init_open = initialize_open(name, header);

        if let (Some(field_text), Some(header_text)) = (field.as_deref(), header)
            && field_text != header_text
            && !init_open
        {
            return http_400();
        }
        if let Some(field_text) = field.as_deref()
            && field_text != V2026
            && field_text != V2025
            && header_accepted(header)
            && !init_open
        {
            return http_400();
        }
        if name == Some("initialize") {
            return Answer::Continue;
        }
        if field.as_deref() == Some(V2026) && header == Some(V2026) {
            return if request_id(&message).is_some() {
                Answer::JsonRpc(self.dispatch(&message, ArticleAccess::Remote).await)
            } else {
                Answer::Http {
                    status: 202,
                    body: Vec::new(),
                }
            };
        }
        if field.as_deref() == Some(V2026) && header.is_none() {
            return http_400();
        }
        if field.is_none() && header == Some(V2026) {
            return http_400();
        }
        Answer::Continue
    }

    async fn stdio(&self, message: &Value, initialized: bool) -> Answer {
        let name = method_name(message);
        if name == Some("initialize") || name.is_none() {
            // A response or an error has no method. Those stay on the 0.9 path.
            return Answer::Continue;
        }
        match selecting_field(message).as_deref() {
            Some(V2026) => {
                if request_id(message).is_some() {
                    Answer::JsonRpc(self.dispatch(message, ArticleAccess::LocalStdio).await)
                } else {
                    Answer::Silent
                }
            }
            None | Some(V2025) => Answer::Continue,
            Some(_) => match request_id(message) {
                Some(id) if initialized => Answer::JsonRpc(error_bytes(&id)),
                _ => Answer::Silent,
            },
        }
    }

    /// `access` says who is asking: the local stdio client, or an HTTP caller.
    async fn dispatch(&self, message: &Value, access: ArticleAccess) -> Vec<u8> {
        let id = request_id(message).unwrap_or(Value::Null);
        let Some(name) = method_name(message) else {
            return error_bytes(&id);
        };
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        match name {
            "server/discover" => ok_bytes(&id, &stamp(discover(), Some("public"))),
            "tools/list" => ok_bytes(&id, &stamp(Self::tools(), Some("public"))),
            "prompts/list" => ok_bytes(&id, &stamp(Self::prompts(), Some("public"))),
            "resources/list" => ok_bytes(&id, &stamp(self.resources().await, Some("private"))),
            "skills/list" => ok_bytes(&id, &stamp(skills::list_result(), Some("public"))),
            "skills/get" => Self::skill(&id, &params),
            "tools/call" => Box::pin(self.call(&id, &params, message, access)).await,
            "prompts/get" => Self::prompt(&id, &params),
            "resources/read" => self.read(&id, &params).await,
            "completion/complete" => Self::complete(&id, &params),
            // logging/setLevel, subscribe, unsubscribe, ping, tasks/*, and
            // every other method, including resources/templates/list.
            _ => error_bytes(&id),
        }
    }

    fn tools() -> Value {
        let listed = ListToolsResult {
            meta: None,
            next_cursor: None,
            tools: crate::prepared_tools(false),
        };
        json_value(&listed)
    }

    fn prompts() -> Value {
        let listed = ListPromptsResult {
            meta: None,
            next_cursor: None,
            prompts: crate::all_prompts(),
        };
        json_value(&listed)
    }

    async fn resources(&self) -> Value {
        let listed = ListResourcesResult {
            meta: None,
            next_cursor: None,
            resources: crate::all_resources(&self.watch).await,
        };
        json_value(&listed)
    }

    async fn call(
        &self,
        id: &Value,
        params: &Value,
        message: &Value,
        access: ArticleAccess,
    ) -> Vec<u8> {
        let Ok(parsed) = serde_json::from_value::<CallToolRequestParams>(params.clone()) else {
            return error_bytes(id);
        };
        let sampling = sampling_advertised(message);
        let outcome = ask::scope(
            Ask::Refuse { sampling },
            crate::run_named_tool(parsed, None, access),
        )
        .await;
        match outcome {
            Ok(result) => ok_bytes(id, &stamp(json_value(&result), None)),
            Err(crate::ToolCallFailure::Unknown(error) | crate::ToolCallFailure::Tool(error)) => {
                let result = CallToolResult::from(error);
                ok_bytes(id, &stamp(json_value(&result), None))
            }
            Err(crate::ToolCallFailure::Wait(_) | crate::ToolCallFailure::Malformed(_)) => {
                error_bytes(id)
            }
        }
    }

    fn prompt(id: &Value, params: &Value) -> Vec<u8> {
        let Ok(parsed) = serde_json::from_value::<GetPromptRequestParams>(params.clone()) else {
            return error_bytes(id);
        };
        let name = parsed.name.clone();
        let args = parsed.arguments.unwrap_or_default();
        match crate::build_prompt_result(&name, &args) {
            Some(result) => ok_bytes(id, &stamp(json_value(&result), None)),
            None => named_error(id, format!("Unknown prompt: '{name}'")),
        }
    }

    /// `skills/get`: the entry for a skill nab serves, `-32602` for any other URI
    /// (and for params without one), as the Skills extension requires.
    fn skill(id: &Value, params: &Value) -> Vec<u8> {
        let uri = params
            .get("uri")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match skills::get_result(uri) {
            Some(result) => ok_bytes(id, &stamp(result, None)),
            None => invalid_params(id, format!("Unknown skill: '{uri}'")),
        }
    }

    async fn read(&self, id: &Value, params: &Value) -> Vec<u8> {
        let Ok(parsed) = serde_json::from_value::<ReadResourceRequestParams>(params.clone()) else {
            return error_bytes(id);
        };
        if let Some(result) = skills::read_result(&parsed.uri) {
            return ok_bytes(id, &stamp(result, Some("public")));
        }
        // The Skills extension answers an unknown skill with -32602, the code
        // it names for an unknown resource; other schemes keep their answer.
        if skills::is_skill_uri(&parsed.uri) {
            return invalid_params(id, format!("Unknown skill resource: '{}'", parsed.uri));
        }
        let scope = if parsed.uri.starts_with("nab://watch/") {
            "private"
        } else {
            "public"
        };
        match crate::read_resource_result(&self.watch, &parsed.uri).await {
            Ok(result) => ok_bytes(id, &stamp(json_value(&result), Some(scope))),
            Err(error) => named_error(id, error.message),
        }
    }

    fn complete(id: &Value, params: &Value) -> Vec<u8> {
        let Ok(parsed) = serde_json::from_value::<CompleteRequestParams>(params.clone()) else {
            return error_bytes(id);
        };
        let result = completion::handle_complete(&parsed);
        ok_bytes(id, &stamp(json_value(&result), None))
    }
}

fn discover() -> Value {
    json!({
        "supportedVersions": [V2026, V2025],
        "serverInfo": json_value(&crate::implementation()),
        "capabilities": {
            "tools": {},
            "prompts": {},
            "resources": {},
            "completions": {},
            "extensions": { (skills::EXTENSION): {} }
        }
    })
}

/// `resultType` on every success. Cache fields only where the schema requires them.
fn stamp(mut value: Value, cache: Option<&str>) -> Value {
    if let Some(object) = value.as_object_mut() {
        object.insert("resultType".into(), json!("complete"));
        if let Some(scope) = cache {
            object.insert("cacheScope".into(), json!(scope));
            object.insert("ttlMs".into(), json!(0));
        }
        object.retain(|_, item| !item.is_null());
    }
    value
}

fn json_value(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn ok_bytes(id: &Value, result: &Value) -> Vec<u8> {
    encode(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn error_bytes(id: &Value) -> Vec<u8> {
    let error = RpcError::invalid_request();
    encode(&json!({"jsonrpc": "2.0", "id": id, "error": error}))
}

fn named_error(id: &Value, message: String) -> Vec<u8> {
    let error = RpcError::method_not_found().with_message(message);
    encode(&json!({"jsonrpc": "2.0", "id": id, "error": error}))
}

fn invalid_params(id: &Value, message: String) -> Vec<u8> {
    let error = RpcError::invalid_params().with_message(message);
    encode(&json!({"jsonrpc": "2.0", "id": id, "error": error}))
}

fn encode(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_else(|_| {
        br#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"Internal error"}}"#
            .to_vec()
    })
}

fn http_400() -> Answer {
    let error = SdkError::bad_request();
    Answer::Http {
        status: 400,
        body: serde_json::to_vec(&error).unwrap_or_default(),
    }
}

fn header_text(headers: &http::HeaderMap) -> Option<&str> {
    let text = headers.get(HEADER)?.to_str().ok()?;
    if text.is_empty() { None } else { Some(text) }
}

fn header_accepted(header: Option<&str>) -> bool {
    match header {
        None => true,
        Some(text) => ProtocolVersion::try_from(text).is_ok(),
    }
}

fn initialize_open(method: Option<&str>, header: Option<&str>) -> bool {
    method == Some("initialize") && matches!(header, None | Some(V2025 | V2026))
}

fn method_name(message: &Value) -> Option<&str> {
    message.get("method").and_then(Value::as_str)
}

fn request_id(message: &Value) -> Option<Value> {
    match message.get("id") {
        None | Some(Value::Null) => None,
        Some(id) => Some(id.clone()),
    }
}

/// The key contains a slash, so this is a map lookup, not a JSON pointer.
fn selecting_field(message: &Value) -> Option<String> {
    let raw = message.get("params")?.get("_meta")?.get(PROTO)?;
    Some(match raw {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    })
}

fn sampling_advertised(message: &Value) -> bool {
    message
        .get("params")
        .and_then(|params| params.get("_meta"))
        .and_then(|meta| meta.get(CAPS))
        .and_then(|caps| caps.get("sampling"))
        .is_some()
}

#[cfg(test)]
mod ingress_tests {
    use super::*;

    /// The 2026 `tools/call` for a fetch of an X Article with `tor: true`.
    /// The tor refusal comes right after the access check and before any
    /// render, so the call never starts a browser: access decides which
    /// refusal comes back.
    fn article_call() -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "fetch",
                "arguments": { "url": "https://x.com/i/article/1234567890", "tor": true },
                "_meta": { PROTO: V2026 },
            },
        })
    }

    fn text_of(answer: Answer) -> String {
        match answer {
            Answer::JsonRpc(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            _ => String::new(),
        }
    }

    fn hook(dir: &tempfile::TempDir) -> NabHook {
        let watch = WatchManager::with_storage_dir(dir.path().to_path_buf()).unwrap();
        NabHook {
            watch: Arc::new(watch),
        }
    }

    #[tokio::test]
    async fn the_stdio_ingress_is_the_local_operator() {
        let dir = tempfile::tempdir().unwrap();
        let out = text_of(hook(&dir).stdio(&article_call(), true).await);
        assert!(out.contains("cannot go through tor"), "{out}");
        assert!(!out.contains("local-only"), "{out}");
    }

    #[tokio::test]
    async fn the_http_ingress_is_refused_as_local_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut headers = http::HeaderMap::new();
        headers.insert(HEADER, http::HeaderValue::from_static(V2026));
        let body = article_call().to_string();
        let answer = hook(&dir).http(&http::Method::POST, &headers, &body).await;
        let out = text_of(answer);
        assert!(out.contains("local-only"), "{out}");
        assert!(!out.contains("cannot go through tor"), "{out}");
    }
}

#[cfg(test)]
mod skill_tests {
    use super::*;
    use crate::skills::{EXTENSION, SKILL_MD, SKILL_URI};

    /// A dispatcher over a throwaway watch store, so nothing touches the home dir.
    fn hook() -> (NabHook, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("temp dir");
        let watch = WatchManager::with_storage_dir(dir.path().to_path_buf()).expect("watch store");
        (
            NabHook {
                watch: Arc::new(watch),
            },
            dir,
        )
    }

    async fn ask(method: &str, params: Value) -> Value {
        let (hook, _dir) = hook();
        let message = json!({
            "jsonrpc": "2.0", "id": 7, "method": method,
            "params": merge(params)
        });
        let bytes = hook.dispatch(&message, ArticleAccess::Remote).await;
        serde_json::from_slice(&bytes).expect("a JSON-RPC answer")
    }

    fn merge(mut params: Value) -> Value {
        params["_meta"] = json!({ PROTO: V2026 });
        params
    }

    #[tokio::test]
    async fn discover_declares_the_skills_extension_and_resources() {
        let answer = ask("server/discover", json!({})).await;
        let caps = &answer["result"]["capabilities"];
        assert_eq!(caps["extensions"][EXTENSION], json!({}), "{answer}");
        assert!(
            caps.get("resources").is_some(),
            "the spec requires resources"
        );
    }

    #[tokio::test]
    async fn discover_names_the_server_the_way_initialize_does() {
        let answer = ask("server/discover", json!({})).await;
        let info = &answer["result"]["serverInfo"];
        assert_eq!(info["name"], "nab", "{answer}");
        assert_eq!(info["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(
            *info,
            serde_json::to_value(crate::implementation()).unwrap(),
            "one source for both revisions"
        );
        assert_eq!(info["websiteUrl"], "https://github.com/MikkoParkkola/nab");
        let about = info["description"].as_str().unwrap();
        assert!(about.ends_with(
            "nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. AGPL-3.0-only."
        ));
    }

    #[tokio::test]
    async fn skills_list_is_stamped_like_the_other_lists() {
        let answer = ask("skills/list", json!({})).await;
        let result = &answer["result"];
        assert_eq!(result["resultType"], "complete", "{answer}");
        assert_eq!(result["cacheScope"], "public");
        assert_eq!(result["ttlMs"], 0);
        assert_eq!(result["skills"], json!([crate::skills::entry()]));
        assert_eq!(result["skills"][0]["uri"], SKILL_URI);
    }

    #[tokio::test]
    async fn skills_get_answers_for_the_skill_and_refuses_anything_else() {
        let answer = ask("skills/get", json!({ "uri": SKILL_URI })).await;
        assert_eq!(answer["result"]["resultType"], "complete", "{answer}");
        assert_eq!(answer["result"]["skill"], crate::skills::entry());
        for uri in [
            "skill://nab/other.md",
            "skill://nope/SKILL.md",
            "nab://status",
        ] {
            let refused = ask("skills/get", json!({ "uri": uri })).await;
            assert_eq!(refused["error"]["code"], -32602, "{uri}: {refused}");
        }
        let missing = ask("skills/get", json!({})).await;
        assert_eq!(missing["error"]["code"], -32602, "{missing}");
    }

    #[tokio::test]
    async fn an_unknown_skill_uri_reads_as_invalid_params() {
        for uri in ["skill://nab/other.md", "skill://nope/SKILL.md", "skill://"] {
            let answer = ask("resources/read", json!({ "uri": uri })).await;
            assert_eq!(answer["error"]["code"], -32602, "{uri}: {answer}");
        }
        // Another scheme keeps the answer it always had.
        let other = ask("resources/read", json!({ "uri": "nab://nope" })).await;
        assert_eq!(other["error"]["code"], -32601, "{other}");
    }

    #[tokio::test]
    async fn resources_read_returns_the_exact_skill_bytes() {
        let answer = ask("resources/read", json!({ "uri": SKILL_URI })).await;
        let item = &answer["result"]["contents"][0];
        assert_eq!(item["uri"], SKILL_URI, "{answer}");
        assert_eq!(item["mimeType"], "text/markdown");
        assert_eq!(item["text"], SKILL_MD);
        assert_eq!(answer["result"]["cacheScope"], "public");
    }
}
