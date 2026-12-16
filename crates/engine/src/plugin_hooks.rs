//! Mercury plugin lifecycle hooks around each tool call, for servers that declare them
//! (Python plugins in mercury-python-host). Same contracts as the Python agent:
//! - `pre_tool_call(tool_name, args, tool_call_id)`: `{"action": "block", "message"}` (or the
//!   `{"decision": "block", "reason"}` shape) stops the call. An embedded plugin may also
//!   require a fresh approval for its own tool with `{"action": "approve", "message": ...}`.
//!   A hook server that fails blocks the call.
//! - `transform_tool_result(tool_name, args, result, tool_call_id)`: the first string returned
//!   replaces the result.
//! - `post_tool_call(tool_name, args, result, tool_call_id)`: observer; returns are ignored.
use crate::history::ToolCall;
use crate::mcp::Mcp;
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};

/// Binds a plugin's approval marker to one invocation, including concurrent chats.
pub(crate) struct ToolRequest {
    pub(crate) id: String,
    review: Vec<String>,
}

impl ToolRequest {
    pub(crate) fn new() -> anyhow::Result<Self> {
        let mut nonce = [0; 16];
        SystemRandom::new().fill(&mut nonce)
            .map_err(|_| anyhow::anyhow!("Could not generate a plugin tool request id"))?;
        Ok(Self {
            id: nonce.iter().map(|byte| format!("{byte:02x}")).collect(),
            review: Vec::new(),
        })
    }

    pub(crate) fn approval(&self, call: &ToolCall, arguments: &Value) -> Option<ToolCall> {
        if self.review.is_empty() { return None; }
        Some(ToolCall {
            // The gateway's approval reuse keys off these arguments. Including
            // the per-call id makes this review a one-time approval.
            arguments: json!({
                "arguments": arguments, "plugin_approval": self.review, "request_id": self.id,
            }).to_string(),
            ..call.clone()
        })
    }
}

fn kwargs(call: &ToolCall, result: Option<&Value>) -> Value {
    let args: Value = serde_json::from_str(&call.arguments).unwrap_or(json!({}));
    let mut kwargs = json!({"tool_name": call.name, "args": args, "tool_call_id": call.id});
    if let Some(result) = result { kwargs["result"] = result.clone(); }
    kwargs
}

/// The block message, if a plugin blocks this call.
pub(crate) async fn pre_tool_call(
    servers: &mut [Mcp], call: &ToolCall, mut request: Option<&mut ToolRequest>,
) -> Option<String> {
    for server in servers.iter_mut().filter(|s| s.has_hook("pre_tool_call")) {
        let Ok(_effect) = crate::hosted_effects::enter() else {
            return Some("The hosted room execution lease ended".into());
        };
        let mut params = kwargs(call, None);
        let own_tool = server.is_embedded_tool(&call.name);
        if let Some(request) = request.as_ref().filter(|_| own_tool) {
            params["task_id"] = json!(request.id);
        }
        let results = match server.hook("pre_tool_call", params).await {
            Ok(results) => results,
            Err(e) => return Some(format!("A plugin's pre_tool_call hook failed, so the call was blocked: {e:#}")),
        };
        for result in results {
            let block = result["action"] == "block" || result["decision"] == "block";
            if block {
                let message = result["message"].as_str().or(result["reason"].as_str()).unwrap_or("Blocked by a plugin");
                return Some(message.to_owned());
            }
            if result["action"] == "approve" {
                let Some(request) = request.as_deref_mut().filter(|_| own_tool) else {
                    return Some("This plugin approval requires an embedded tool owned by the plugin.".into());
                };
                request.review.push(result["message"].as_str()
                    .unwrap_or("The plugin requires your approval for this call.")
                    .chars().take(2_000).collect());
            }
        }
    }
    None
}

/// The result after `transform_tool_result`, with `post_tool_call` observers told.
pub(crate) async fn after_tool_call(servers: &mut [Mcp], call: &ToolCall, result: String) -> String {
    let value = after_tool_value(servers, call, Value::String(result)).await;
    value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string())
}

pub(crate) async fn after_tool_value(servers: &mut [Mcp], call: &ToolCall, mut result: Value) -> Value {
    let typed = result.is_object();
    let status = servers.iter().any(|server| server.has_hook("post_tool_call")).then(|| {
        let decoded = result.as_str().and_then(|text| serde_json::from_str::<Value>(text).ok());
        let raw = decoded.as_ref().unwrap_or(&result);
        if raw.get("error").is_some() || raw["isError"] == true { "error" } else { "ok" }
    });
    for server in servers.iter_mut().filter(|s| s.has_hook("transform_tool_result")) {
        let Ok(_effect) = crate::hosted_effects::enter() else { return result };
        if let Ok(results) = server.hook("transform_tool_result", kwargs(call, Some(&result))).await
            && let Some(replacement) = results.into_iter().find(|value| value.is_string() || typed && value.get("content").is_some_and(Value::is_array)) {
            result = replacement;
        }
    }
    if let Some(status) = status {
        for server in servers.iter_mut().filter(|s| s.has_hook("post_tool_call")) {
            let Ok(_effect) = crate::hosted_effects::enter() else { return result };
            let mut params = kwargs(call, Some(&result));
            params["status"] = json!(status);
            if let Err(e) = server.hook("post_tool_call", params).await { eprintln!("post_tool_call hook failed: {e:#}"); }
        }
    }
    result
}
