//! `terminal.resize` (contract summary: "Record the client's column
//! width for server-side rendering."): record-only, exactly as stated.
//! The params name a chat session and carry no rows, so no host PTY is
//! resized; the width lands in the session settings the server renders
//! from, and the recorded (or still-default) width comes back.
use super::*;

/// The width a client that never named one renders at, mirroring the
/// host-terminal attach default.
const DEFAULT_COLS: u16 = 80;
/// The host-terminal frame clamp for columns.
const MAX_COLS: u64 = 2000;

impl Shared {
    /// `terminal.resize`: validate the exact contract keys, open the
    /// named session (typed `not_found` when it does not exist, like the
    /// other session verbs), and record `cols` when one is named. An
    /// absent or null `cols` records nothing and answers the width
    /// already on record, defaulting to 80. A named width clamps to the
    /// host-terminal frame bounds (1 to 2000 columns); a non-integer
    /// width refuses.
    pub(super) async fn terminal_resize(self: &Arc<Self>, params: &Value) -> RpcResult {
        let object = params
            .as_object()
            .ok_or_else(|| RpcError::invalid("params must be an object"))?;
        if object.keys().any(|key| !matches!(key.as_str(), "session_id" | "profile" | "cols"))
            || !object.contains_key("session_id")
        {
            return Err(RpcError::invalid(
                "params carry missing or unexpected keys",
            ));
        }
        optional_string(params, "profile")?;
        let session_id = required_string(params, "session_id")?.trim();
        if session_id.is_empty() {
            return Err(RpcError::invalid("session_id is required"));
        }
        let cols = match params.get("cols") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .ok_or_else(|| RpcError::invalid("cols must be an integer"))?
                    .clamp(1, MAX_COLS) as u16,
            ),
        };
        let session = self.session(session_id).await?;
        let mut settings = lock(&session.settings);
        let recorded = match cols {
            Some(cols) => {
                let previous = settings.cols;
                settings.cols = Some(cols);
                if let Err(error) = settings.save(&session.dir) {
                    settings.cols = previous;
                    return Err(RpcError::internal(error));
                }
                cols
            }
            None => settings.cols.unwrap_or(DEFAULT_COLS),
        };
        Ok(json!({"cols": recorded}))
    }
}
