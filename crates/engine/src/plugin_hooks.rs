//! Mercury plugin lifecycle hooks around each tool call, for servers that declare them
//! (Python plugins in mercury-python-host). Same contracts as the Python agent:
//! - `pre_tool_call(tool_name, args, tool_call_id)`: `{"action": "block", "message"}` (or the
//!   `{"decision": "block", "reason"}` shape) stops the call; anything else lets it run. A hook
//!   server that fails blocks the call (the Python agent fails this policy hook closed).
//! - `transform_tool_result(tool_name, args, result, tool_call_id)`: the first string returned
//!   replaces the result.
//! - `post_tool_call(tool_name, args, result, tool_call_id)`: observer; returns are ignored.
use crate::history::ToolCall;
use crate::mcp::Mcp;
use serde_json::{Value, json};

fn kwargs(call: &ToolCall, result: Option<&Value>) -> Value {
    let args: Value = serde_json::from_str(&call.arguments).unwrap_or(json!({}));
    let mut kwargs = json!({"tool_name": call.name, "args": args, "tool_call_id": call.id});
    if let Some(result) = result { kwargs["result"] = result.clone(); }
    kwargs
}

/// The block message, if a plugin blocks this call.
pub(crate) async fn pre_tool_call(servers: &mut [Mcp], call: &ToolCall) -> Option<String> {
    for server in servers.iter_mut().filter(|s| s.has_hook("pre_tool_call")) {
        let Ok(_effect) = crate::hosted_effects::enter() else {
            return Some("The hosted room execution lease ended".into());
        };
        let results = match server.hook("pre_tool_call", kwargs(call, None)).await {
            Ok(results) => results,
            Err(e) => return Some(format!("A plugin's pre_tool_call hook failed, so the call was blocked: {e:#}")),
        };
        for result in results {
            let block = result["action"] == "block" || result["decision"] == "block";
            if block {
                let message = result["message"].as_str().or(result["reason"].as_str()).unwrap_or("Blocked by a plugin");
                return Some(message.to_owned());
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
    for server in servers.iter_mut().filter(|s| s.has_hook("transform_tool_result")) {
        let Ok(_effect) = crate::hosted_effects::enter() else { return result };
        if let Ok(results) = server.hook("transform_tool_result", kwargs(call, Some(&result))).await
            && let Some(replacement) = results.into_iter().find(|value| value.is_string() || typed && value.get("content").is_some_and(Value::is_array)) {
            result = replacement;
        }
    }
    for server in servers.iter_mut().filter(|s| s.has_hook("post_tool_call")) {
        let Ok(_effect) = crate::hosted_effects::enter() else { return result };
        if let Err(e) = server.hook("post_tool_call", kwargs(call, Some(&result))).await { eprintln!("post_tool_call hook failed: {e:#}"); }
    }
    result
}
