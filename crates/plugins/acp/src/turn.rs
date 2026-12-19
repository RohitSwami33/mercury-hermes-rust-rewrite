use crate::{
    mcp::Tools,
    updates,
    wire::{error, field, reply},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub struct Turn {
    pub session: String,
    pub request: Value,
    pub submission: String,
    pub admission: String,
    pub tools: Option<Tools>,
    pub decisions: BTreeMap<String, u64>,
    pub streamed: bool,
}

impl Turn {
    pub fn cancel(&mut self) {
        self.decisions.clear();
        self.tools.take();
    }

    pub fn progress(&mut self, kind: &str, payload: &Value) -> Result<Vec<Value>> {
        if self.tools.is_none() {
            return Ok(Vec::new());
        }
        let session = &self.session;
        let update = match kind {
            "message.delta" => {
                let text = field(payload, "text")?;
                self.streamed = true;
                updates::text(session, false, text)
            }
            "tool.start" => updates::started(
                session,
                field(payload, "tool_id")?,
                field(payload, "name")?,
                payload["args"].clone(),
            ),
            "tool.complete" => updates::finished(
                session,
                field(payload, "tool_id")?,
                payload["result"].clone(),
                payload["approved"] == true,
            ),
            "approval.request" => {
                ensure!(
                    payload["choices"] == json!(["once", "deny"]),
                    "Unsupported permission"
                );
                let id = field(payload, "prompt_id")?;
                let generation = payload["execution_generation"]
                    .as_u64()
                    .context("Missing permission generation")?;
                if self.decisions.insert(id.to_owned(), generation).is_some() {
                    return Ok(Vec::new());
                }
                updates::permission(session, payload)?
            }
            "approval.settled" => {
                self.decisions.remove(field(payload, "request_id")?);
                return Ok(Vec::new());
            }
            "approval.cancelled" => {
                self.decisions.clear();
                return Ok(Vec::new());
            }
            _ => return Ok(Vec::new()),
        };
        Ok(vec![update])
    }

    pub fn complete(self, payload: &Value) -> Vec<Value> {
        let mut out = Vec::new();
        let response = match payload["status"].as_str() {
            _ if self.tools.is_none() => reply(&self.request, json!({"stopReason":"cancelled"})),
            Some("interrupted" | "cancelled") => {
                reply(&self.request, json!({"stopReason":"cancelled"}))
            }
            Some("complete") => {
                if !self.streamed
                    && let Some(text) = payload["text"].as_str().filter(|s| !s.is_empty())
                {
                    out.push(updates::text(&self.session, false, text));
                }
                reply(&self.request, json!({"stopReason":"end_turn"}))
            }
            _ => error(
                &self.request,
                -32603,
                "The gateway could not finish the turn",
            ),
        };
        out.push(response);
        out
    }
}
