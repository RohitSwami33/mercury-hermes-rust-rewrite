use super::*;

/// `browser.manage`: inspect, attach to, or drop the CDP browser the
/// tools use. Mercury has no browser/CDP substrate — no browser tool,
/// no DevTools session to inspect, attach, or drop — so `status`
/// truthfully reports `connected: false` (always: nothing can be
/// connected) and `connect`/`disconnect` are typed errors rather than
/// fake successes. `url` and `session_id` are accepted for contract
/// shape and never echoed, stored, or dialed. Classified
/// Profile/manage_browser and kept off `member_profile_read` like the
/// connector reads, so scoped members neither discover nor call it;
/// no credential exists here for a non-local peer to reach.
impl Shared {
    pub(super) async fn browser_manage(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        let _ = (self, peer);
        if !params.is_null() {
            let object = params
                .as_object()
                .ok_or_else(|| RpcError::invalid("browser.manage params must be an object"))?;
            if object.keys().any(|key| !matches!(key.as_str(), "action" | "url" | "session_id" | "profile")) {
                return Err(RpcError::invalid(
                    "browser.manage accepts only action, url, session_id, profile",
                ));
            }
        }
        let _profile = optional_string(params, "profile")?;
        let _url = optional_string(params, "url")?;
        let _session_id = optional_string(params, "session_id")?;
        let action = match params.get("action").filter(|value| !value.is_null()) {
            None => "status",
            Some(value) => value
                .as_str()
                .ok_or_else(|| RpcError::invalid("action must be a string"))?,
        };
        match action {
            "status" => Ok(json!({"connected": false, "url": Value::Null, "messages": Value::Null})),
            "connect" => Err(RpcError::unsupported(
                "Mercury has no CDP browser to connect to",
            )),
            "disconnect" => Err(RpcError::unsupported(
                "Mercury has no CDP browser to disconnect",
            )),
            _ => Err(RpcError::invalid("action must be status, connect, or disconnect")),
        }
    }
}
