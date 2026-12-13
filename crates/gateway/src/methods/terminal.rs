//! `terminal.resize` (contract summary: "Record the client's column
//! width for server-side rendering."): record-only, exactly as stated.
//! The params name a chat session and carry no rows, so no host PTY is
//! resized; the width is recorded on the session settings and the
//! recorded (or still-default) width comes back. No server-side
//! renderer consumes the recorded width at this revision — the record
//! is the contract, not a render input — so this verb must not be read
//! as resizing anything live.
use super::*;

/// The width a client that never named one renders at, mirroring the
/// host-terminal attach default.
const DEFAULT_COLS: u16 = 80;
/// The host-terminal frame clamp for columns.
const MAX_COLS: u64 = 2000;

/// Record `cols` on a live session's settings, compare-first: an
/// unchanged width answers without opening, rewriting, or syncing the
/// settings file again. A failed save rolls the in-memory value back.
fn terminal_record(session: &LiveSession, cols: Option<u16>) -> RpcResult {
    let mut settings = lock(&session.settings);
    match cols {
        Some(cols) => {
            if settings.cols == Some(cols) {
                return Ok(json!({"cols": cols}));
            }
            let previous = settings.cols;
            settings.cols = Some(cols);
            if let Err(error) = settings.save(&session.dir) {
                settings.cols = previous;
                return Err(RpcError::internal(error));
            }
            Ok(json!({"cols": cols}))
        }
        None => Ok(json!({"cols": settings.cols.unwrap_or(DEFAULT_COLS)})),
    }
}

impl Shared {
    /// `terminal.resize`: validate the exact contract keys, resolve the
    /// named session (typed `not_found` when it does not exist, like the
    /// other session verbs), and record `cols` when one is named. An
    /// absent or null `cols` records nothing and answers the width
    /// already on record, defaulting to 80. A named width clamps to the
    /// host-terminal frame bounds (1 to 2000 columns); a non-integer
    /// width refuses. Compare-first: a stored session whose recorded
    /// width already matches (or that only asks for the record) answers
    /// from disk without opening the session or rewriting its settings.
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
        // Stored-session compare-first: resolve the directory exactly as
        // opening would (same typed errors), read the recorded width,
        // and answer without opening the session when nothing changes.
        // A live session is left to the record path below, which carries
        // the usual open guards and its own compare-first save.
        let live = self.sessions.lock().await.contains_key(session_id);
        if !live {
            self.library.session(session_id).map_err(|error| {
                RpcError::new(4004, "not_found", format!("Cannot open session: {error:#}"))
            })?;
            let dir = self.library.session_dir(session_id).map_err(|error| {
                if error.downcast_ref::<std::io::Error>().is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) {
                    RpcError::new(4004, "not_found", "The conversation directory is missing")
                } else {
                    RpcError::internal(error)
                }
            })?;
            let recorded = Settings::read(&dir).map_err(RpcError::internal)?.cols;
            match cols {
                None => return Ok(json!({"cols": recorded.unwrap_or(DEFAULT_COLS)})),
                Some(wanted) if recorded == Some(wanted) => {
                    return Ok(json!({"cols": wanted}));
                }
                Some(_) => {}
            }
        }
        let session = self.session(session_id).await?;
        terminal_record(&session, cols)
    }
}
