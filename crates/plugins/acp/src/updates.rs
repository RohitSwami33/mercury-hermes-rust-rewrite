//! Project the same recorded calls for a live stream and for session/load.
use crate::wire::field;
use anyhow::{Context, Result};
use serde_json::{Value, json};

pub fn update(session: &str, body: Value) -> Value {
    json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":session,"update":body}})
}

pub fn text(session: &str, user: bool, text: &str) -> Value {
    update(
        session,
        json!({"sessionUpdate":if user {"user_message_chunk"} else {"agent_message_chunk"},
        "content":{"type":"text","text":text}}),
    )
}

pub fn started(session: &str, id: &str, name: &str, args: Value) -> Value {
    let kind = match name {
        "write_file" | "patch" | "apply_patch" => "edit",
        "read_file" | "list_directory" | "list_files" => "read",
        "search_files" => "search",
        "terminal" => "execute",
        _ => "other",
    };
    update(
        session,
        json!({"sessionUpdate":"tool_call","toolCallId":id,"title":name,
        "kind":kind,"status":"in_progress","rawInput":args}),
    )
}

pub fn finished(session: &str, id: &str, result: Value, approved: bool) -> Value {
    let failed = !approved || result.get("error").is_some() || result["isError"] == true;
    update(
        session,
        json!({"sessionUpdate":"tool_call_update","toolCallId":id,"rawOutput":result,
        "status":if failed {"failed"} else {"completed"}}),
    )
}

pub fn replay(session: &str, snapshot: &Value) -> Result<Vec<Value>> {
    let mut messages = Vec::new();
    for row in snapshot["messages"]
        .as_array()
        .context("Missing transcript")?
    {
        let content = row["text"].as_str().unwrap_or_default();
        match row["role"].as_str() {
            Some("user") => messages.push(text(session, true, content)),
            Some("assistant") => {
                if !content.is_empty() {
                    messages.push(text(session, false, content));
                }
                for call in row["tool_calls"].as_array().into_iter().flatten() {
                    let function = &call["function"];
                    let args =
                        serde_json::from_str(field(function, "arguments")?).unwrap_or(Value::Null);
                    messages.push(started(
                        session,
                        field(call, "id")?,
                        field(function, "name")?,
                        args,
                    ));
                }
            }
            Some("tool") => messages.push(finished(
                session,
                field(row, "tool_call_id")?,
                serde_json::from_str(content).unwrap_or(json!(content)),
                row["approved"] == true,
            )),
            _ => {}
        }
    }
    Ok(messages)
}

pub fn permission(session: &str, payload: &Value) -> Result<Value> {
    Ok(json!({
        "jsonrpc":"2.0", "id":field(payload,"prompt_id")?, "method":"session/request_permission",
        "params":{"sessionId":session,
            "toolCall":{"toolCallId":field(payload,"tool_id")?,"title":field(payload,"command")?},
            "options":[
                {"optionId":"once","name":"Allow once","kind":"allow_once"},
                {"optionId":"deny","name":"Deny once","kind":"reject_once"}
            ]}
    }))
}
